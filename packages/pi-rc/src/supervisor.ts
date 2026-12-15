import { spawn as spawnProcess } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, type FSWatcher, mkdirSync, readFileSync, rmSync, statSync, watch, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { PiChild, type PiCommand, type PiRecord } from "./child.ts";
import {
  git,
  baseBranchName,
  branchDiff,
  commitAll,
  createWorktree,
  fetchPullRequest,
  listPullRequests,
  mergeInto,
  pushBranch,
  lockedWorktrees,
  lockWorktree,
  removeWorktree,
  resolveBase,
  unlockWorktree,
  worktreeWork,
} from "./git.ts";
import { loadPiInternals, type PiInternals } from "./pi-internals.ts";
import { type Project, scanProjects, WORKTREES_DIR } from "./scan.ts";
import {
  type HostIdentity,
  KeyStore,
  loadIdentity,
  loadRootConfig,
  type RootConfig,
  stateDir,
  type SessionRecord,
  SessionIndex,
  TrustStore,
} from "./state.ts";
import {
  type AppRequest,
  type AppResult,
  type CommandInfo,
  type Event,
  type HostStatus,
  type HostUpdate,
  kindOf,
  plain,
  type ProjectInfo,
  type SessionState,
  type SessionSummary,
} from "./wire.ts";

/** A past pi session found on disk, as pi's `SessionManager.list()` reports it. */
export interface PastSession {
  id: string;
  cwd: string;
  name?: string;
  modified: Date;
  firstMessage: string;
}

export interface SupervisorOptions {
  root: string;
  /** 1 or 2 levels of subfolders become projects. */
  depth?: 1 | 2;
  /** Most pi processes running at once. */
  capacity?: number;
  /** How to start pi. */
  pi: PiCommand;
  /** Default `provider/model` for new sessions. */
  model?: string;
  /** Past sessions pi stored for a folder. */
  history?: (cwd: string) => Promise<PastSession[]>;
  log?: (msg: string) => void;
  /** Stop pi processes idle this many minutes (0 keeps them). Defaults to the root config, then 30. */
  idleMinutes?: number;
  /**
   * pi's package folder. With it, sessions run pi's own interactive mode, so
   * everything pi and its extensions draw around the prompt reaches the app.
   * Without it they run in RPC mode, which has none of that.
   */
  piPackageDir?: string;
}

/** Runs pi's interactive mode without a terminal; see the file's header. */
const MIRROR = fileURLToPath(new URL("../child/pi-child.mjs", import.meta.url));
/** What it exits with when it doesn't know this pi version. */
const MIRROR_UNSUPPORTED = 78;
/** How long a device's interest in a session's interface lasts. */
const WATCH_MS = 150_000;

/** Where session events and host updates go: the relay link. */
export interface Sink {
  event(ev: Event): void;
  hostUpdate(u: HostUpdate): void;
}

interface Live {
  rec: SessionRecord;
  child?: PiChild;
  state: SessionState;
  stopping?: boolean;
  /** Pending unlock after pi exits, so callers can wait for it. */
  unlocking?: Promise<void>;
  /** Recent events, resent after a reconnect if the relay missed them. */
  recent: Event[];
  /** What pi asks and waits for, like a picker's title. */
  waiting?: string;
  /** The last `rc_watch` from a device, replayed when pi restarts. */
  watch?: { command: PiRecord; until: number };
}

const RECENT_PER_SESSION = 2000;

const LOCK_PREFIX = "pi-rc session ";

export class Supervisor {
  readonly root: string;
  readonly identity: HostIdentity;
  readonly keys: KeyStore;
  readonly capacity: number;
  private depth: 1 | 2;
  private opts: SupervisorOptions;
  private index: SessionIndex;
  private live = new Map<string, Live>();
  private projectList: Project[] = [];
  private sink: Sink | undefined;
  private listeners = new Set<() => void>();
  private watcher: FSWatcher | undefined;
  private rescanTimer: NodeJS.Timeout | undefined;
  private reaper: NodeJS.Timeout | undefined;
  private trust: TrustStore;
  private config: RootConfig;
  private pi: PiInternals | undefined;
  private mirror = false;
  /** Short activity log for the status screen. */
  readonly activity: string[] = [];

  constructor(opts: SupervisorOptions) {
    this.opts = opts;
    this.root = opts.root;
    this.depth = opts.depth ?? 1;
    this.capacity = opts.capacity ?? 8;
    this.identity = loadIdentity(opts.root);
    this.keys = new KeyStore(opts.root);
    this.index = new SessionIndex(opts.root);
    this.trust = new TrustStore(opts.root);
    this.config = loadRootConfig(opts.root);
  }

  async init(): Promise<void> {
    this.pi = await loadPiInternals(this.opts.piPackageDir);
    this.mirror = this.pi !== undefined;
    this.rescan();
    for (const rec of this.index.all()) {
      this.live.set(rec.id, { rec, state: "stopped", recent: [] });
    }
    await this.releaseStaleLocks();
    const idle = this.opts.idleMinutes ?? this.config.idleMinutes ?? 30;
    if (idle > 0) {
      this.reaper = setInterval(() => void this.reapIdle(idle * 60_000), 60_000);
      this.reaper.unref?.();
    }
    try {
      this.watcher = watch(this.root, () => {
        clearTimeout(this.rescanTimer);
        this.rescanTimer = setTimeout(() => this.rescan(true), 300);
      });
    } catch {
      // Watching is a convenience; list_projects rescans anyway.
    }
  }

  setSink(sink: Sink | undefined): void {
    this.sink = sink;
  }

  /** Subscribe to any change, for the status screen. */
  onChange(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private changed() {
    for (const fn of this.listeners) fn();
  }

  note(msg: string): void {
    const t = new Date().toTimeString().slice(0, 8);
    this.activity.push(`${t} ${msg}`);
    if (this.activity.length > 50) this.activity.shift();
    this.opts.log?.(msg);
    this.changed();
  }

  get projects(): Project[] {
    return this.projectList;
  }

  get running(): number {
    let n = 0;
    for (const l of this.live.values()) if (l.child && !l.child.exited) n++;
    return n;
  }

  sessions(): SessionSummary[] {
    return [...this.live.values()].map((l) => this.summary(l));
  }

  status(): HostStatus {
    return {
      host_id: this.identity.hostId,
      name: this.identity.name,
      root: this.root,
      capacity: this.capacity,
      running: this.running,
      projects: this.projectList.length,
    };
  }

  private rescan(announce = false) {
    const before = JSON.stringify(this.projectList.map((p) => p.id));
    this.projectList = scanProjects(this.root, this.depth);
    if (announce && JSON.stringify(this.projectList.map((p) => p.id)) !== before) {
      this.sink?.hostUpdate({ kind: "projects", projects: this.projectInfos() });
      this.changed();
    }
  }

  private projectInfos(): ProjectInfo[] {
    return this.projectList.map((p) => ({
      id: p.id,
      name: p.name,
      git: p.git,
      running: [...this.live.values()].filter(
        (l) => l.rec.projectId === p.id && l.child && !l.child.exited,
      ).length,
    }));
  }

  private project(id: string): Project {
    const p = this.projectList.find((p) => p.id === id);
    if (!p) throw new Error(`no project ${id}`);
    return p;
  }

  private summary(l: Live): SessionSummary {
    return {
      id: l.rec.id,
      project_id: l.rec.projectId,
      name: l.rec.name,
      state: l.state,
      branch: l.rec.worktree?.branch,
      base: l.rec.worktree?.base,
      modified: l.rec.modified,
      first_message: l.rec.firstMessage,
      head_seq: l.rec.seq,
      waiting: l.waiting,
    };
  }

  /** Locks are taken by running sessions; none run when the supervisor starts. */
  private async releaseStaleLocks() {
    for (const p of this.projectList.filter((p) => p.git)) {
      for (const wt of await lockedWorktrees(p.dir)) {
        if (wt.reason.startsWith(LOCK_PREFIX)) {
          await unlockWorktree(p.dir, wt.path);
          this.note(`released stale lock on ${wt.path}`);
        }
      }
    }
  }

  // ---- session log ------------------------------------------------------

  private emit(l: Live, record: PiRecord | Record<string, unknown>) {
    l.rec.seq += 1;
    l.rec.modified = Date.now();
    const ev: Event = {
      session_id: l.rec.id,
      seq: l.rec.seq,
      kind: kindOf(record),
      ts: l.rec.modified,
      body: plain(record),
    };
    l.recent.push(ev);
    if (l.recent.length > RECENT_PER_SESSION) l.recent.shift();
    this.index.saveSoon();
    this.sink?.event(ev);
  }

  private setState(l: Live, state: SessionState, detail?: string) {
    if (l.state === state && !detail) return;
    l.state = state;
    this.emit(l, { type: "rc_session_state", state, ...(detail ? { detail } : {}) });
    this.sink?.hostUpdate({ kind: "session", session: this.summary(l) });
    this.changed();
  }

  /**
   * The relay's view after (re)connecting: continue numbering past its heads
   * and return the events it is missing.
   */
  reconcile(heads: Record<string, number>): Event[] {
    const missing: Event[] = [];
    for (const l of this.live.values()) {
      const head = heads[l.rec.id] ?? 0;
      if (head > l.rec.seq) l.rec.seq = head;
      for (const ev of l.recent) if (ev.seq > head) missing.push(ev);
    }
    return missing;
  }

  // ---- processes --------------------------------------------------------

  private spawn(l: Live, model?: string): PiChild {
    if (l.child && !l.child.exited) return l.child;
    if (this.running >= this.capacity) {
      throw new Error(`at capacity: ${this.capacity} sessions are running`);
    }
    // After a fork pi keeps the session in a file of its own choosing.
    const args = l.rec.piSession ? ["--session", l.rec.piSession] : ["--session-id", l.rec.id];
    if (!l.rec.piSession && l.rec.forkFrom) args.unshift("--fork", l.rec.forkFrom);
    if (l.rec.name) args.push("--name", l.rec.name);
    // Only at first: pi keeps the model picked since then with the session.
    const m = model ?? (l.rec.started ? undefined : this.opts.model);
    if (m) args.push("--model", m);
    const project = this.project(l.rec.projectId);
    // pi would ask before it draws anything; the app asked instead. `/trust`
    // saves in pi's own list, which wins.
    if (this.pi?.trusted(project.dir) === undefined) {
      args.push(this.trust.get(project.id) ? "--approve" : "--no-approve");
    }
    l.stopping = false;
    const mirror = this.mirror;
    const child = new PiChild({
      pi: mirror ? { cmd: process.execPath, args: [MIRROR, this.opts.piPackageDir!] } : this.opts.pi,
      cwd: l.rec.cwd,
      args: mirror ? args : ["--mode", "rpc", ...args],
      env: {
        ...process.env,
        PI_RC_PROJECT_DIR: project.dir,
        PI_RC_PROJECT_WORKTREES: l.rec.worktree ? dirname(l.rec.worktree.path) : "",
        // A copy or an older session brings messages this log doesn't have.
        PI_RC_HISTORY: l.rec.forkFrom || l.rec.seq === 0 ? "1" : "",
      },
      onRecord: (rec) => this.onRecord(l, rec),
      onExit: (code, signal, stderr) => {
        if (l.child !== child) return;
        l.child = undefined;
        if (l.rec.worktree) l.unlocking = unlockWorktree(this.repoOf(l), l.rec.worktree.path);
        l.waiting = undefined;
        if (mirror && code === MIRROR_UNSUPPORTED) {
          if (this.mirror) this.note(`this pi version's interface isn't supported, so pickers and widgets are off. ${stderr.trim()}`);
          this.mirror = false;
        } else if (l.stopping || code === 0) {
          this.setState(l, "stopped");
        } else {
          const why = `pi exited (${signal ?? code})${stderr ? ": " + stderr.trim().split("\n").slice(-3).join(" | ") : ""}`;
          this.note(`${this.label(l)} crashed: ${why}`);
          this.setState(l, "crashed", why);
        }
      },
    });
    l.child = child;
    if (l.rec.worktree) {
      void lockWorktree(this.repoOf(l), l.rec.worktree.path, LOCK_PREFIX + l.rec.id);
    }
    this.setState(l, "starting");
    return child;
  }

  /** Start pi for a session and wait until it answers. */
  private async ensureRunning(l: Live, model?: string): Promise<PiChild> {
    const existing = l.child && !l.child.exited ? l.child : undefined;
    let child = existing ?? this.spawn(l, model);
    if (!existing) {
      const mirrored = this.mirror;
      try {
        await child.request({ type: "get_state" }, 60_000);
      } catch (e) {
        if (!mirrored || this.mirror) throw e;
        await l.unlocking;
        child = this.spawn(l, model);
        await child.request({ type: "get_state" }, 60_000);
      }
      if (!l.rec.started) {
        l.rec.started = true;
        this.index.put(l.rec);
      }
      if (l.rec.forkFrom) {
        // Forked from another session; maybe from one of its earlier messages.
        l.rec.forkFrom = undefined;
        if (l.rec.forkEntry) {
          const entryId = l.rec.forkEntry;
          l.rec.forkEntry = undefined;
          const copy = (await child.request({ type: "get_state" })).data as { sessionFile?: string } | undefined;
          const r = await child.request({ type: "fork", entryId });
          if (r.success === false) throw new Error(String(r.error ?? "pi couldn't fork from that message"));
          // Like pi: the message you forked from is back in the prompt.
          const text = (r.data as { text?: string } | undefined)?.text;
          if (text && this.mirror) await child.request({ type: "rc_editor", text });
          const state = await child.request({ type: "get_state" });
          const file = (state.data as { sessionFile?: string } | undefined)?.sessionFile;
          if (file) {
            l.rec.piSession = file;
            // The whole copy was only a step on the way here.
            if (copy?.sessionFile && copy.sessionFile !== file) rmSync(copy.sessionFile, { force: true });
          }
        }
        this.index.put(l.rec);
      }
      this.setState(l, "idle");
      if (this.mirror && l.watch && l.watch.until > Date.now()) child.write(l.watch.command);
    }
    return child;
  }

  private onRecord(l: Live, rec: PiRecord) {
    switch (rec.type) {
      // What's on screen now, for whoever is looking; not part of the log.
      case "rc_ui":
        this.sendUi(l, { ui: rec.ui });
        return;
      case "rc_clipboard":
        this.sendUi(l, { clipboard: rec.text });
        return;
      case "rc_waiting":
        l.waiting = typeof rec.waiting === "string" ? rec.waiting : undefined;
        this.announce(l);
        return;
      case "rc_session":
        if (typeof rec.sessionFile === "string") {
          l.rec.piSession = rec.sessionFile;
          this.index.put(l.rec);
        }
        return;
      case "rc_request":
        void this.onChildRequest(l, rec);
        return;
      case "session_info_changed":
        l.rec.name = typeof rec.name === "string" && rec.name ? rec.name : undefined;
        this.index.put(l.rec);
        this.announce(l);
        break;
    }
    if (rec.type === "agent_start") this.setState(l, "running");
    if (
      !l.rec.firstMessage &&
      rec.type === "message_start" &&
      (rec.message as { role?: string } | undefined)?.role === "user"
    ) {
      const content = (rec.message as { content?: unknown }).content;
      const text =
        typeof content === "string"
          ? content
          : Array.isArray(content)
            ? content.map((c: { text?: string }) => c.text ?? "").join(" ")
            : "";
      l.rec.firstMessage = text.slice(0, 200);
    }
    this.emit(l, rec);
    if (rec.type === "agent_settled") this.setState(l, "idle");
  }

  private sendUi(l: Live, update: Record<string, unknown>) {
    this.sink?.hostUpdate({ kind: "ui", session_id: l.rec.id, update });
  }

  private announce(l: Live) {
    this.sink?.hostUpdate({ kind: "session", session: this.summary(l) });
    this.changed();
  }

  private repoOf(l: Live): string {
    return this.project(l.rec.projectId).dir;
  }

  private label(l: Live): string {
    const p = this.projectList.find((p) => p.id === l.rec.projectId);
    return `${p?.name ?? "?"}/${l.rec.name ?? l.rec.id.slice(0, 8)}`;
  }

  private session(id: string): Live {
    const l = this.live.get(id);
    if (!l) throw new Error(`no session ${id}`);
    return l;
  }

  // ---- requests ---------------------------------------------------------

  async handle(req: AppRequest): Promise<AppResult> {
    try {
      return { ok: true, data: (await this.dispatch(req)) as AppResult["data"] };
    } catch (e) {
      return { ok: false, error: e instanceof Error ? e.message : String(e) };
    }
  }

  private async dispatch(req: AppRequest): Promise<unknown> {
    switch (req.op) {
      case "status":
        return this.status();
      case "list_projects":
        this.rescan();
        return this.projectInfos();
      case "list_sessions":
        return this.listSessions(req.project_id);
      case "start_session":
        return this.startSession(req);
      case "resume_session": {
        const l = this.session(req.session_id);
        await this.ensureRunning(l);
        return this.summary(l);
      }
      case "rpc": {
        const l = this.session(req.session_id);
        const child = await this.ensureRunning(l);
        const command = req.command as PiRecord;
        if (command.type === "prompt" && typeof command.message === "string") {
          const routed = await this.routeInput(l, command.message);
          if (routed) return routed;
        }
        const long = command.type === "compact" || command.type === "bash";
        const res = await child.request(command, long ? 30 * 60_000 : 120_000);
        if (res.success === false) throw new Error(String(res.error ?? "pi refused the command"));
        return res.data ?? null;
      }
      case "ui_command":
        return this.uiCommand(this.session(req.session_id), req.command as PiRecord);
      case "ui_response": {
        const l = this.session(req.session_id);
        if (!l.child || l.child.exited) throw new Error("session is not running");
        l.child.write({ ...(req.response as object), type: "extension_ui_response" });
        return null;
      }
      case "stop_session":
        await this.stopSession(this.session(req.session_id));
        return this.summary(this.session(req.session_id));
      case "list_commands":
        return this.listCommands(req.project_id);
      case "list_pull_requests":
        return listPullRequests(this.project(req.project_id).dir);
      case "get_diff":
        return this.getDiff(this.session(req.session_id));
      case "finish_session":
        return this.finishSession(this.session(req.session_id), req.action, req.message);
      case "close_session":
        return this.closeSession(req.session_id, req.action ?? "keep");
    }
  }

  private async listSessions(projectId: string): Promise<SessionSummary[]> {
    const project = this.project(projectId);
    const out = new Map<string, SessionSummary>();
    for (const l of this.live.values()) {
      if (l.rec.projectId === projectId) out.set(l.rec.id, this.summary(l));
    }
    // Sessions pi saved in the project folder itself, such as ones you ran
    // by hand before using pi --rc.
    if (this.opts.history) {
      try {
        for (const s of await this.opts.history(project.dir)) {
          if (out.has(s.id)) continue;
          out.set(s.id, {
            id: s.id,
            project_id: projectId,
            name: s.name,
            state: "stopped",
            modified: s.modified.getTime(),
            first_message: s.firstMessage.slice(0, 200),
            head_seq: 0,
          });
          // Adopt it so it can be resumed in place.
          if (!this.live.has(s.id)) {
            const rec: SessionRecord = {
              id: s.id,
              projectId,
              name: s.name,
              cwd: project.dir,
              created: s.modified.getTime(),
              modified: s.modified.getTime(),
              firstMessage: s.firstMessage.slice(0, 200),
              seq: 0,
            };
            this.live.set(s.id, { rec, state: "stopped", recent: [] });
          }
        }
      } catch (e) {
        this.note(`could not list past sessions of ${project.name}: ${String(e)}`);
      }
    }
    return [...out.values()].sort((a, b) => b.modified - a.modified);
  }

  private async startSession(req: Extract<AppRequest, { op: "start_session" }>): Promise<SessionSummary> {
    const project = this.project(req.project_id);
    if (this.running >= this.capacity) {
      throw new Error(`at capacity: ${this.capacity} sessions are running`);
    }
    if (this.needsTrust(project)) {
      if (req.trust !== undefined) this.trust.set(project.id, req.trust);
      else if (this.trust.get(project.id) === undefined) {
        throw new Error(
          `needs_trust: ${project.name} has its own .pi settings (extensions, prompts, skills). Load them for sessions in this project?`,
        );
      }
    }
    const id = randomUUID();
    const now = Date.now();
    const rec: SessionRecord = {
      id,
      projectId: project.id,
      name: req.name,
      cwd: project.dir,
      created: now,
      modified: now,
      seq: 0,
    };
    if (req.pull_request && !project.git) throw new Error(`${project.name} isn't a git repository`);
    if (project.git) {
      const base = await resolveBase(project.dir, req.base ?? "default");
      let start: string | undefined;
      let diffBase = base;
      if (req.pull_request) {
        const pr = await fetchPullRequest(project.dir, req.pull_request, base);
        start = pr.head;
        diffBase = pr.mergeBase;
      }
      const wtName =
        req.name ??
        (req.pull_request
          ? `pr ${req.pull_request}`
          : req.prompt && !/^[/!]/.test(req.prompt.trim())
            ? req.prompt.split(/\s+/).slice(0, 5).join(" ")
            : `session ${id.slice(0, 8)}`);
      const wt = await createWorktree({
        repo: project.dir,
        worktreesRoot: join(this.root, WORKTREES_DIR),
        project: project.name,
        name: wtName,
        base: diffBase,
        lockReason: LOCK_PREFIX + id,
        start,
      });
      // Diffs compare against the merge base; merges and pushes target the base branch.
      wt.base = base;
      if (req.pull_request) rec.pullRequest = req.pull_request;
      rec.cwd = wt.path;
      rec.worktree = wt;
      this.note(`${project.name}: worktree ${wt.branch} from ${base}`);
    }
    this.index.put(rec);
    const l: Live = { rec, state: "stopped", recent: [] };
    this.live.set(id, l);
    try {
      const setup = this.config.setup?.[project.name];
      if (setup && rec.worktree) await this.runSetup(l, setup);
      const child = await this.ensureRunning(l, req.model);
      this.note(`${this.label(l)} started`);
      if (req.prompt && !(await this.routeInput(l, req.prompt))) {
        const res = await child.request({ type: "prompt", message: req.prompt });
        if (res.success === false) throw new Error(String(res.error ?? "prompt refused"));
      }
    } catch (e) {
      this.note(`${this.label(l)} failed to start: ${String(e)}`);
      throw e;
    }
    return this.summary(l);
  }

  /** The project has settings that pi only loads when trusted, and pi's own list doesn't say. */
  private needsTrust(project: Project): boolean {
    if (!this.pi) return existsSync(join(project.dir, ".pi"));
    return this.pi.trusted(project.dir) === undefined && this.pi.needsTrust(project.dir);
  }

  private async stopSession(l: Live) {
    if (!l.child || l.child.exited) {
      if (l.state !== "stopped") this.setState(l, "stopped");
      return;
    }
    l.stopping = true;
    await l.child.stop();
    await l.unlocking;
    this.note(`${this.label(l)} stopped`);
  }

  private async closeSession(id: string, action: "keep" | "remove_if_clean" | "discard") {
    const l = this.session(id);
    await this.stopSession(l);
    const wt = l.rec.worktree;
    if (!wt || action === "keep") return { removed: false };
    const repo = this.repoOf(l);
    if (action === "remove_if_clean") {
      const work = await worktreeWork(wt.path, wt.baseSha);
      if (work.dirty || work.commits > 0) {
        throw new Error(
          `worktree has work (${work.dirty ? "uncommitted changes" : ""}${work.dirty && work.commits ? ", " : ""}${work.commits ? `${work.commits} commits` : ""}); keep it or discard it`,
        );
      }
    }
    await removeWorktree(repo, wt.path, wt.branch);
    this.index.delete(id);
    this.live.delete(id);
    this.note(`${this.label(l)} closed, worktree removed`);
    this.changed();
    return { removed: true };
  }

  /** Run a project's setup command in a fresh worktree, logging its output. */
  private runSetup(l: Live, command: string): Promise<void> {
    this.emit(l, { type: "rc_setup", status: "start", command });
    this.note(`${this.label(l)}: running setup: ${command}`);
    return new Promise((resolve, reject) => {
      const child = spawnProcess(command, { cwd: l.rec.cwd, shell: true, stdio: ["ignore", "pipe", "pipe"] });
      let buf = "";
      const flush = (all: boolean) => {
        const lines = buf.split("\n");
        buf = all ? "" : lines.pop()!;
        for (const line of lines) if (line) this.emit(l, { type: "rc_setup", status: "output", line: line.slice(0, 2000) });
      };
      const onData = (d: Buffer) => {
        buf += d.toString("utf8");
        flush(false);
      };
      child.stdout.on("data", onData);
      child.stderr.on("data", onData);
      child.on("error", (e) => reject(e));
      child.on("close", (code) => {
        flush(true);
        this.emit(l, { type: "rc_setup", status: code === 0 ? "done" : "failed", code });
        if (code === 0) resolve();
        else reject(new Error(`setup command exited with ${code}: ${command}`));
      });
    });
  }

  private async reapIdle(idleMs: number) {
    const now = Date.now();
    for (const l of this.live.values()) {
      if (l.child && !l.child.exited && l.state === "idle" && !l.waiting && now - l.rec.modified > idleMs) {
        await this.stopSession(l);
        this.note(`${this.label(l)} stopped after ${Math.round(idleMs / 60000)} idle minutes`);
      }
    }
  }

  private async getDiff(l: Live) {
    const wt = l.rec.worktree;
    if (!wt) throw new Error("this project isn't a git repository, so its sessions have no branch to compare");
    const d = await branchDiff(wt.path, wt.baseSha);
    return { ...d, branch: wt.branch, base: wt.base };
  }

  private title(l: Live): string {
    return (l.rec.name ?? l.rec.firstMessage ?? `session ${l.rec.id.slice(0, 8)}`).replace(/\s+/g, " ").slice(0, 72);
  }

  private async finishSession(l: Live, action: "merge" | "push" | "discard", message?: string) {
    const wt = l.rec.worktree;
    if (!wt) throw new Error("this project isn't a git repository, so there is no branch to finish");
    if (action === "discard") {
      await this.closeSession(l.rec.id, "discard");
      return { summary: `Discarded ${wt.branch} and its worktree.` };
    }
    if (l.state === "running") throw new Error("pi is still working; stop it or wait until it's done");
    const committed = await commitAll(wt.path, message?.trim() || `pi: ${this.title(l)}`);
    if (action === "push") {
      const url = await pushBranch(wt.path, wt.branch, wt.base);
      this.note(`${this.label(l)}: pushed ${wt.branch}`);
      return {
        summary: `${committed ? "Committed the remaining changes and pushed" : "Pushed"} ${wt.branch}.`,
        ...(url ? { url } : {}),
      };
    }
    const into = baseBranchName(wt.base);
    const repo = this.repoOf(l);
    await this.stopSession(l);
    const merged = await mergeInto(repo, wt.branch, into);
    await this.closeSession(l.rec.id, "discard");
    return {
      summary: `Merged ${wt.branch} into ${merged} in the project's checkout and removed the worktree. Nothing was pushed.`,
    };
  }

  // ---- the prompt ------------------------------------------------------

  private commandCache = new Map<string, CommandInfo[]>();

  /** Commands of a project, for a prompt that has no session yet. */
  private async listCommands(projectId: string): Promise<{ commands: CommandInfo[] }> {
    const builtins = (this.pi?.commands ?? []).map((c) => ({ ...c, source: "builtin" }));
    // Only pi knows a project's extension, template and skill commands.
    const l = [...this.live.values()].find((l) => l.rec.projectId === projectId && l.child && !l.child.exited);
    if (l) {
      const list = (await this.rpc(l, { type: "get_commands" })).commands as CommandInfo[] | undefined;
      this.commandCache.set(projectId, (list ?? []).map((c) => ({ name: c.name, description: c.description, source: c.source })));
    }
    return { commands: [...builtins, ...(this.commandCache.get(projectId) ?? [])] };
  }

  /** Input that pi's RPC `prompt` doesn't treat like its terminal prompt does. */
  private async routeInput(l: Live, text: string): Promise<Record<string, unknown> | undefined> {
    const t = text.trim();
    if (t.startsWith("!")) return this.runBash(l, t);
    if (!t.startsWith("/")) return undefined;
    const child = await this.ensureRunning(l);
    if (!this.mirror) {
      const name = /^\/([\w-]+)/.exec(t)?.[1];
      if (this.pi?.commands.some((c) => c.name === name)) {
        throw new Error(`/${name} needs pi's own interface, which Pi Desktop can't show for this pi version. Update pi and pi-rc on the host.`);
      }
      return undefined;
    }
    if (t === "/export") return this.exportHtml(l);
    try {
      await child.request({ type: "rc_submit", text: t });
    } catch (e) {
      if (!child.exited || l.state === "crashed") throw e; // /quit ends pi
    }
    return { disposition: "handled" };
  }

  /** `/export`, plus a copy for the device that asked. */
  private async exportHtml(l: Live): Promise<Record<string, unknown>> {
    // Not into the worktree, where it would show up as a change.
    const outputPath = join(stateDir(this.root), "exports", `${l.rec.id}-${Date.now()}.html`);
    mkdirSync(dirname(outputPath), { recursive: true });
    const r = await this.rpc(l, { type: "export_html", outputPath });
    // pi answers relative to its working folder.
    const path = isAbsolute(String(r.path)) ? String(r.path) : join(l.rec.cwd, String(r.path));
    const small = statSync(path).size <= 10 * 1024 * 1024;
    this.emit(l, { type: "rc_notice", level: "info", text: `Session exported to: ${path}` });
    return {
      disposition: "handled",
      ...(small ? { download: { name: path.split("/").pop(), base64: readFileSync(path).toString("base64") } } : {}),
    };
  }

  private async runBash(l: Live, t: string): Promise<Record<string, unknown> | undefined> {
    const exclude = t.startsWith("!!");
    const command = t.slice(exclude ? 2 : 1).trim();
    if (!command) return undefined;
    const child = await this.ensureRunning(l);
    this.emit(l, { type: "rc_bash", status: "start", command, exclude });
    const r = await child.request({ type: "bash", command, excludeFromContext: exclude }, 30 * 60_000);
    const d = (r.data ?? {}) as { output?: string; exitCode?: number; cancelled?: boolean; truncated?: boolean };
    this.emit(l, {
      type: "rc_bash",
      status: r.success === false ? "failed" : "done",
      exitCode: d.exitCode ?? null,
      cancelled: d.cancelled ?? false,
      error: r.success === false ? String(r.error ?? "") : undefined,
    });
    return { disposition: "handled", exitCode: d.exitCode ?? null };
  }

  private async rpc(l: Live, command: PiRecord, timeoutMs?: number): Promise<Record<string, unknown>> {
    const child = await this.ensureRunning(l);
    const r = await child.request(command, timeoutMs);
    if (r.success === false) throw new Error(String(r.error ?? `pi refused ${command.type}`));
    return (r.data ?? {}) as Record<string, unknown>;
  }

  // ---- pi's interface ---------------------------------------------------

  /** Keys, clicks, completions: straight to the session's interactive mode. */
  private async uiCommand(l: Live, command: PiRecord): Promise<unknown> {
    if (typeof command.type !== "string" || !command.type.startsWith("rc_")) throw new Error("not an interface command");
    if (!this.mirror) return null;
    if (command.type === "rc_watch") {
      const { renew, ...full } = command;
      const running = l.child && !l.child.exited && l.state !== "starting";
      l.watch = {
        command: renew && l.watch ? l.watch.command : full,
        until: Date.now() + (command.on === false ? 0 : WATCH_MS),
      };
      // Looking at a session doesn't start it.
      return running ? this.rpc(l, command) : null;
    }
    // Neither does typing.
    if (command.type === "rc_editor" && (!l.child || l.child.exited)) return null;
    return this.rpc(l, command);
  }

  /** Session commands a person ran in pi: here each session gets its own worktree. */
  private async onChildRequest(l: Live, req: PiRecord) {
    const project = this.project(l.rec.projectId);
    const path = typeof req.path === "string" ? resolve(l.rec.cwd, req.path) : "";
    try {
      let s: SessionSummary;
      switch (req.action) {
        case "new":
          s = await this.startSession({ op: "start_session", project_id: project.id, base: "default" });
          break;
        case "fork":
          s = await this.deriveSession(project, { from: l, forkFrom: await this.sessionFile(l), forkEntry: String(req.entryId) });
          break;
        case "clone":
          s = await this.deriveSession(project, { from: l, forkFrom: await this.sessionFile(l) });
          break;
        case "import":
          if (!existsSync(path)) throw new Error(`no file ${path} on the host`);
          s = await this.deriveSession(project, { forkFrom: path });
          break;
        case "resume":
          s = await this.openSessionFile(project, path);
          break;
        default:
          throw new Error(`unknown request ${req.action}`);
      }
      this.sendUi(l, { switch_to: s.id });
    } catch (e) {
      this.emit(l, { type: "rc_notice", level: "error", text: `/${req.action} failed: ${e instanceof Error ? e.message : String(e)}` });
    }
  }

  /** The session pi keeps in `file`: one of ours, or a copy of it in a new worktree. */
  private async openSessionFile(project: Project, file: string): Promise<SessionSummary> {
    const header = JSON.parse(readFileSync(file, "utf8").split("\n", 1)[0]!) as { id?: string; cwd?: string };
    const home = this.projectList.find((p) => p.dir === header.cwd);
    if (home) await this.listSessions(home.id); // adopts sessions pi has for the folder
    const l =
      [...this.live.values()].find((l) => l.rec.piSession === file) ??
      [...this.live.values()].find((l) => l.rec.id === header.id && !l.rec.piSession);
    if (!l) return this.deriveSession(home ?? project, { forkFrom: file });
    await this.ensureRunning(l);
    return this.summary(l);
  }

  /** The file pi keeps this session in. */
  private async sessionFile(l: Live): Promise<string> {
    const state = await this.rpc(l, { type: "get_state" });
    const file = state.sessionFile as string | undefined;
    if (!file) throw new Error("pi didn't say where this session is stored");
    return file;
  }

  /**
   * A new session that starts as a copy of a pi session file (fork, clone,
   * import), in its own worktree. Forked from a running session, the worktree
   * starts at that session's commit with its uncommitted changes applied.
   */
  private async deriveSession(project: Project, opts: { from?: Live; forkFrom: string; forkEntry?: string }): Promise<SessionSummary> {
    if (this.running >= this.capacity) throw new Error(`at capacity: ${this.capacity} sessions are running`);
    const id = randomUUID();
    const now = Date.now();
    const src = opts.from?.rec;
    const rec: SessionRecord = {
      id,
      projectId: project.id,
      cwd: project.dir,
      created: now,
      modified: now,
      seq: 0,
      forkFrom: opts.forkFrom,
      forkEntry: opts.forkEntry,
      firstMessage: src?.firstMessage,
    };
    if (project.git) {
      const from = src?.worktree;
      let base: string;
      let diffBase: string;
      let start: string | undefined;
      if (from) {
        start = await git(from.path, ["rev-parse", "HEAD"]);
        diffBase = from.baseSha;
        base = from.base;
      } else {
        base = await resolveBase(project.dir, "default");
        diffBase = base;
      }
      const stem = from ? `${from.branch.replace(/^pi\//, "")} ${opts.forkEntry ? "fork" : "clone"}` : "import";
      const wt = await createWorktree({
        repo: project.dir,
        worktreesRoot: join(this.root, WORKTREES_DIR),
        project: project.name,
        name: stem,
        base: diffBase,
        lockReason: LOCK_PREFIX + id,
        start,
      });
      wt.base = base;
      if (from) {
        // Carry the source's uncommitted edits, like pi's fork sharing a folder.
        const patch = await git(from.path, ["diff", "--binary", "HEAD"]);
        if (patch) {
          const file = join(tmpdir(), `pi-rc-${id}.patch`);
          writeFileSync(file, patch + "\n");
          try {
            await git(wt.path, ["apply", "--whitespace=nowarn", file]);
          } finally {
            rmSync(file, { force: true });
          }
        }
      }
      rec.cwd = wt.path;
      rec.worktree = wt;
    }
    this.index.put(rec);
    const l: Live = { rec, state: "stopped", recent: [] };
    this.live.set(id, l);
    await this.ensureRunning(l);
    this.note(`${this.label(l)} started from ${opts.forkEntry ? "a fork" : src ? "a clone" : "an import"}`);
    this.announce(l);
    return this.summary(l);
  }

  async stopAll(): Promise<void> {
    clearInterval(this.reaper);
    this.watcher?.close();
    clearTimeout(this.rescanTimer);
    await Promise.all(
      [...this.live.values()].map(async (l) => {
        if (l.child && !l.child.exited) {
          l.stopping = true;
          await l.child.stop(3000);
        }
      }),
    );
    this.index.flush();
  }
}
