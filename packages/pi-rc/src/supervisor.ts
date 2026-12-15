import { spawn as spawnProcess } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, type FSWatcher, mkdirSync, readFileSync, rmSync, statSync, watch, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, isAbsolute, join } from "node:path";
import { PiChild, type PiCommand, type PiRecord } from "./child.ts";
import { BUILTIN_NAMES, BUILTINS, HOTKEYS, hostOnly, parseSlash } from "./commands.ts";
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
  /** pi's package folder, for `/changelog`. */
  piPackageDir?: string;
}

/** What a built-in command returns to the device that ran it. */
interface CommandOutcome {
  /** Markdown shown in the session for everyone. */
  text: string;
  ok?: boolean;
  /** Ask the device to open this session. */
  switch_to?: string;
  /** Text for the device to put on its clipboard. */
  copy?: string;
  /** A file for the device to save. */
  download?: { name: string; base64: string };
}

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
}

const RECENT_PER_SESSION = 2000;

/** A project with its own `.pi` folder: settings pi only loads when trusted. */
function hasPiSettings(dir: string): boolean {
  return existsSync(join(dir, ".pi"));
}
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
    const m = model ?? this.opts.model;
    if (m) args.push("--model", m);
    const project = this.project(l.rec.projectId);
    if (hasPiSettings(project.dir)) {
      // RPC children can't show pi's trust prompt; the app asked instead.
      args.push(this.trust.get(project.id) ? "--approve" : "--no-approve");
    }
    l.stopping = false;
    const child = new PiChild({
      pi: this.opts.pi,
      cwd: l.rec.cwd,
      args,
      onRecord: (rec) => this.onRecord(l, rec),
      onExit: (code, signal, stderr) => {
        if (l.child !== child) return;
        l.child = undefined;
        if (l.rec.worktree) l.unlocking = unlockWorktree(this.repoOf(l), l.rec.worktree.path);
        if (l.stopping) {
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
    const child = existing ?? this.spawn(l, model);
    if (!existing) {
      await child.request({ type: "get_state" }, 60_000);
      if (l.rec.forkFrom) {
        // Forked from another session; maybe from one of its earlier messages.
        l.rec.forkFrom = undefined;
        if (l.rec.forkEntry) {
          const entryId = l.rec.forkEntry;
          l.rec.forkEntry = undefined;
          const r = await child.request({ type: "fork", entryId });
          if (r.success === false) throw new Error(String(r.error ?? "pi couldn't fork from that message"));
          const state = await child.request({ type: "get_state" });
          const file = (state.data as { sessionFile?: string } | undefined)?.sessionFile;
          if (file) l.rec.piSession = file;
        }
        this.index.put(l.rec);
      }
      this.setState(l, "idle");
    }
    return child;
  }

  private onRecord(l: Live, rec: PiRecord) {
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
        return this.listCommands(req.project_id, req.session_id);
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
    if (hasPiSettings(project.dir)) {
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
          : req.prompt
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
      if (l.child && !l.child.exited && l.state === "idle" && now - l.rec.modified > idleMs) {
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

  // ---- slash commands and shell shortcuts ------------------------------

  private commandCache = new Map<string, { name: string; description?: string; source: string }[]>();

  /** Built-ins plus the session's own extension, prompt-template and skill commands. */
  private async listCommands(projectId: string, sessionId?: string) {
    const builtins = BUILTINS.map((b) => ({ ...b, source: "builtin" }));
    let commands = this.commandCache.get(projectId);
    const l = sessionId ? this.live.get(sessionId) : undefined;
    // Only pi knows a project's extension, template and skill commands: ask the
    // session's pi, starting it if this project's list isn't known yet.
    if (l && ((l.child && !l.child.exited) || !commands)) {
      const child = await this.ensureRunning(l);
      const r = await child.request({ type: "get_commands" });
      const list = ((r.data as { commands?: { name: string; description?: string; source: string }[] })?.commands ?? []).map(
        (c) => ({ name: c.name, description: c.description, source: c.source }),
      );
      commands = list;
      this.commandCache.set(projectId, list);
    }
    return { builtins, commands: commands ?? [] };
  }

  /**
   * `/built-in` and `!shell` input, which pi's RPC mode doesn't handle itself.
   * Returns undefined for everything else, which goes to pi as a prompt (pi
   * runs extension commands, prompt templates and skills from there).
   */
  private async routeInput(l: Live, text: string): Promise<Record<string, unknown> | undefined> {
    const t = text.trim();
    if (t.startsWith("!")) return this.runBash(l, t);
    const slash = parseSlash(t);
    if (!slash || !BUILTIN_NAMES.has(slash.name)) return undefined;
    let out: CommandOutcome;
    try {
      out = await this.runBuiltin(l, slash.name, slash.args);
    } catch (e) {
      out = { text: `\`/${slash.name}\` failed: ${e instanceof Error ? e.message : String(e)}`, ok: false };
    }
    this.emit(l, {
      type: "rc_command",
      input: t,
      ok: out.ok !== false,
      text: out.text,
      ...(out.switch_to ? { switch_to: out.switch_to } : {}),
    });
    const { text: _text, ok: _ok, ...rest } = out;
    return { disposition: "handled", ...rest };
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

  private async runBuiltin(l: Live, name: string, args: string): Promise<CommandOutcome> {
    const project = this.project(l.rec.projectId);
    switch (name) {
      case "model": {
        const models = ((await this.rpc(l, { type: "get_available_models" })).models ?? []) as {
          provider: string;
          id: string;
        }[];
        const state = await this.rpc(l, { type: "get_state" });
        const cur = state.model as { provider?: string; id?: string } | undefined;
        const current = cur?.provider ? `${cur.provider}/${cur.id}` : "none";
        if (!args) {
          const list = models.slice(0, 60).map((m) => `- \`${m.provider}/${m.id}\``).join("\n");
          return { text: `Model: \`${current}\`\n\nSwitch with \`/model provider/id\`:\n\n${list}${models.length > 60 ? `\n- … ${models.length - 60} more` : ""}` };
        }
        const want = args.toLowerCase();
        const exact = models.filter((m) => `${m.provider}/${m.id}`.toLowerCase() === want || m.id.toLowerCase() === want);
        const fuzzy = exact.length ? exact : models.filter((m) => `${m.provider}/${m.id}`.toLowerCase().includes(want));
        if (fuzzy.length !== 1) {
          const shown = fuzzy.slice(0, 15).map((m) => `- \`${m.provider}/${m.id}\``).join("\n");
          return { ok: false, text: fuzzy.length ? `\`${args}\` matches ${fuzzy.length} models:\n\n${shown}` : `No model matches \`${args}\`.` };
        }
        const m = fuzzy[0]!;
        await this.rpc(l, { type: "set_model", provider: m.provider, modelId: m.id });
        return { text: `Model: \`${m.provider}/${m.id}\`` };
      }
      case "thinking": {
        const levels = ((await this.rpc(l, { type: "get_available_thinking_levels" })).levels ?? []) as string[];
        if (!args) {
          const state = await this.rpc(l, { type: "get_state" });
          return { text: `Thinking: \`${state.thinkingLevel ?? "default"}\`. Levels for this model: ${levels.map((x) => `\`${x}\``).join(", ")}` };
        }
        if (levels.length && !levels.includes(args)) {
          return { ok: false, text: `This model's levels are ${levels.map((x) => `\`${x}\``).join(", ")}.` };
        }
        await this.rpc(l, { type: "set_thinking_level", level: args });
        return { text: `Thinking: \`${args}\`` };
      }
      case "scoped-models": {
        const models = ((await this.rpc(l, { type: "get_available_models" })).models ?? []) as { provider: string; id: string }[];
        return {
          text: `Pi Desktop switches models per session with \`/model\` or the model menu, so there's no cycling list to scope. ${models.length} models are available; \`/model\` lists them.`,
        };
      }
      case "settings": {
        const dir = process.env.PI_CODING_AGENT_DIR ?? join(homedir(), ".pi", "agent");
        let body = "{}";
        try {
          body = readFileSync(join(dir, "settings.json"), "utf8").trim();
        } catch {
          // no settings file yet
        }
        return {
          text: `pi's settings on the host (\`${join(dir, "settings.json")}\`), read-only here. Model and thinking change per session with \`/model\` and \`/thinking\`.\n\n\`\`\`json\n${body}\n\`\`\``,
        };
      }
      case "new": {
        const s = await this.startSession({ op: "start_session", project_id: project.id, base: "default" });
        return { text: `Started a new session${s.branch ? ` on \`${s.branch}\`` : ""}.`, switch_to: s.id };
      }
      case "resume": {
        const list = (await this.listSessions(project.id)).filter((s) => s.id !== l.rec.id);
        if (args) {
          const found = list.filter((s) => s.id.startsWith(args) || s.name === args);
          if (found.length !== 1) return { ok: false, text: found.length ? `\`${args}\` matches ${found.length} sessions.` : `No session \`${args}\`.` };
          return { text: `Opening ${found[0]!.name ?? found[0]!.id.slice(0, 8)}.`, switch_to: found[0]!.id };
        }
        const lines = list
          .slice(0, 30)
          .map((s) => `- \`${s.id.slice(0, 8)}\` ${s.state} · ${(s.name ?? s.first_message ?? "untitled").replace(/\s+/g, " ").slice(0, 70)}`);
        return { text: lines.length ? `Sessions in ${project.name} (\`/resume <id>\` opens one):\n\n${lines.join("\n")}` : `No other sessions in ${project.name}.` };
      }
      case "name": {
        if (!args) return { text: l.rec.name ? `Name: ${l.rec.name}` : "This session has no name. Set one with `/name <name>`." };
        await this.rpc(l, { type: "set_session_name", name: args });
        l.rec.name = args;
        this.index.put(l.rec);
        this.sink?.hostUpdate({ kind: "session", session: this.summary(l) });
        this.changed();
        return { text: `Name: ${args}` };
      }
      case "session": {
        const st = await this.rpc(l, { type: "get_session_stats" });
        const state = await this.rpc(l, { type: "get_state" });
        const tok = (st.tokens ?? {}) as Record<string, number>;
        const ctx = st.contextUsage as { tokens?: number | null; contextWindow?: number; percent?: number | null } | undefined;
        const m = state.model as { provider?: string; id?: string } | undefined;
        return {
          text: [
            `| | |`,
            `|---|---|`,
            `| Session | \`${l.rec.id}\` |`,
            `| Name | ${l.rec.name ?? "—"} |`,
            `| Worktree | ${l.rec.worktree ? `\`${l.rec.worktree.branch}\` from \`${l.rec.worktree.base}\`` : "project folder"} |`,
            `| Model | ${m?.provider ? `\`${m.provider}/${m.id}\`` : "—"} · thinking ${state.thinkingLevel ?? "—"} |`,
            `| Messages | ${st.userMessages ?? 0} yours, ${st.assistantMessages ?? 0} replies, ${st.toolCalls ?? 0} tool calls |`,
            `| Tokens | ${tok.total ?? 0} total (${tok.input ?? 0} in, ${tok.output ?? 0} out, ${tok.cacheRead ?? 0} cached) |`,
            `| Cost | $${Number(st.cost ?? 0).toFixed(4)} |`,
            `| Context | ${ctx?.tokens != null ? `${ctx.tokens} of ${ctx.contextWindow} (${Number(ctx.percent ?? 0).toFixed(1)}%)` : "—"} |`,
            `| File | \`${st.sessionFile ?? "—"}\` |`,
          ].join("\n"),
        };
      }
      case "tree": {
        const t = await this.rpc(l, { type: "get_tree" });
        const lines: string[] = [];
        const leaf = t.leafId as string | undefined;
        type Node = { entry: { id: string; type: string; message?: { role?: string; content?: unknown } }; children: Node[]; label?: string };
        const walk = (nodes: Node[], depth: number) => {
          for (const n of nodes) {
            if (lines.length > 300) return;
            const e = n.entry;
            let what = e.type;
            if (e.type === "message" && e.message) {
              const c = e.message.content;
              const text = typeof c === "string" ? c : Array.isArray(c) ? c.map((p: { text?: string }) => p.text ?? "").join(" ") : "";
              what = `${e.message.role}: ${text.replace(/\s+/g, " ").slice(0, 70)}`;
            }
            lines.push(`${"  ".repeat(depth)}${e.id === leaf ? "▶" : "·"} ${what}${n.label ? ` [${n.label}]` : ""}  \`${e.id.slice(0, 8)}\``);
            walk(n.children, depth + 1);
          }
        };
        walk((t.tree ?? []) as Node[], 0);
        return { text: `Session tree (▶ is where you are). \`/fork\` starts a new session from an earlier message.\n\n\`\`\`\n${lines.join("\n")}\n\`\`\`` };
      }
      case "fork": {
        const msgs = ((await this.rpc(l, { type: "get_fork_messages" })).messages ?? []) as { entryId: string; text: string }[];
        if (!args) {
          if (!msgs.length) return { ok: false, text: "There are no earlier messages to fork from yet." };
          const lines = msgs.map((m, i) => `${i + 1}. ${m.text.replace(/\s+/g, " ").slice(0, 90)}`);
          return { text: `Fork from which message? Send \`/fork <number>\`:\n\n${lines.join("\n")}` };
        }
        const n = Number(args);
        const pick = Number.isInteger(n) && n >= 1 ? msgs[n - 1] : msgs.find((m) => m.entryId.startsWith(args));
        if (!pick) return { ok: false, text: `No message ${args}. \`/fork\` lists them.` };
        const file = await this.sessionFile(l);
        const s = await this.deriveSession(project, { from: l, forkFrom: file, forkEntry: pick.entryId });
        return {
          text: `Forked from “${pick.text.replace(/\s+/g, " ").slice(0, 60)}” into a new session${s.branch ? ` on \`${s.branch}\`` : ""}, with a copy of this worktree's files.`,
          switch_to: s.id,
        };
      }
      case "clone": {
        const file = await this.sessionFile(l);
        const s = await this.deriveSession(project, { from: l, forkFrom: file });
        return { text: `Cloned into a new session${s.branch ? ` on \`${s.branch}\`` : ""}, with a copy of this worktree's files.`, switch_to: s.id };
      }
      case "import": {
        if (!args) return { ok: false, text: "Give the path of a `.jsonl` session file on the host: `/import <path>`." };
        if (!existsSync(args)) return { ok: false, text: `No file \`${args}\` on the host.` };
        const s = await this.deriveSession(project, { forkFrom: args });
        return { text: `Imported \`${args}\` as a new session${s.branch ? ` on \`${s.branch}\`` : ""}.`, switch_to: s.id };
      }
      case "compact": {
        await this.rpc(l, { type: "compact", ...(args ? { customInstructions: args } : {}) }, 30 * 60_000);
        return { text: "Compacted the context." };
      }
      case "copy": {
        const text = (await this.rpc(l, { type: "get_last_assistant_text" })).text as string | null;
        if (!text) return { ok: false, text: "There's no reply to copy yet." };
        return { text: "Copied the last reply.", copy: text };
      }
      case "export": {
        // Not into the worktree, where it would show up as a change.
        const outputPath = args || join(stateDir(this.root), "exports", `${l.rec.id}-${Date.now()}.html`);
        mkdirSync(dirname(outputPath), { recursive: true });
        const r = await this.rpc(l, { type: "export_html", outputPath });
        // pi answers relative to its working folder.
        const path = isAbsolute(String(r.path)) ? String(r.path) : join(l.rec.cwd, String(r.path));
        const size = statSync(path).size;
        const name = path.split("/").pop() ?? "session.html";
        return {
          text: `Exported to \`${path}\` on the host${size <= 10 * 1024 * 1024 ? ", and sent a copy to this device" : ""}.`,
          ...(size <= 10 * 1024 * 1024 ? { download: { name, base64: readFileSync(path).toString("base64") } } : {}),
        };
      }
      case "trust": {
        if (!hasPiSettings(project.dir)) return { text: `${project.name} has no \`.pi\` folder, so there is nothing to trust.` };
        if (!args) {
          const t = this.trust.get(project.id);
          return { text: `${project.name}'s \`.pi\` settings ${t === undefined ? "haven't been decided yet" : t ? "load" : "are ignored"}. Change with \`/trust yes\` or \`/trust no\`.` };
        }
        const yes = /^(y|yes|true|on|trust)$/i.test(args);
        const no = /^(n|no|false|off|ignore)$/i.test(args);
        if (!yes && !no) return { ok: false, text: "Use `/trust yes` or `/trust no`." };
        this.trust.set(project.id, yes);
        await this.restart(l);
        return { text: `${project.name}'s \`.pi\` settings ${yes ? "now load" : "are now ignored"}; pi restarted.` };
      }
      case "reload": {
        await this.restart(l);
        return { text: "Restarted pi: extensions, skills, prompt templates, themes and context files are reloaded." };
      }
      case "hotkeys":
        return { text: HOTKEYS };
      case "changelog": {
        const dir = this.opts.piPackageDir;
        let text = "pi's changelog isn't available on this host.";
        if (dir && existsSync(join(dir, "CHANGELOG.md"))) {
          const all = readFileSync(join(dir, "CHANGELOG.md"), "utf8");
          const heads = [...all.matchAll(/^## /gm)].map((m) => m.index ?? 0);
          text = all.slice(heads[0] ?? 0, heads[3] ?? Math.min(all.length, 6000)).trim().slice(0, 6000);
        }
        return { text };
      }
      case "quit":
        await this.stopSession(l);
        return { text: "Stopped this session's pi process. It starts again when you send a message." };
      default:
        return { ok: false, text: hostOnly(name, l.rec.cwd) };
    }
  }

  /** The file pi keeps this session in. */
  private async sessionFile(l: Live): Promise<string> {
    const state = await this.rpc(l, { type: "get_state" });
    const file = state.sessionFile as string | undefined;
    if (!file) throw new Error("pi didn't say where this session is stored");
    return file;
  }

  /** Stop and start pi again, so it loads everything afresh. */
  private async restart(l: Live) {
    await this.stopSession(l);
    await this.ensureRunning(l);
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
    this.sink?.hostUpdate({ kind: "session", session: this.summary(l) });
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
