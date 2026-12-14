import { randomUUID } from "node:crypto";
import { type FSWatcher, watch } from "node:fs";
import { join } from "node:path";
import { PiChild, type PiCommand, type PiRecord } from "./child.ts";
import {
  createWorktree,
  lockedWorktrees,
  lockWorktree,
  removeWorktree,
  resolveBase,
  unlockWorktree,
  worktreeWork,
} from "./git.ts";
import { type Project, scanProjects, WORKTREES_DIR } from "./scan.ts";
import { type HostIdentity, KeyStore, loadIdentity, type SessionRecord, SessionIndex } from "./state.ts";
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
  }

  async init(): Promise<void> {
    this.rescan();
    for (const rec of this.index.all()) {
      this.live.set(rec.id, { rec, state: "stopped", recent: [] });
    }
    await this.releaseStaleLocks();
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
    const args = ["--session-id", l.rec.id];
    if (l.rec.name) args.push("--name", l.rec.name);
    const m = model ?? this.opts.model;
    if (m) args.push("--model", m);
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
    if (project.git) {
      const base = await resolveBase(project.dir, req.base ?? "default");
      const wtName = req.name ?? (req.prompt ? req.prompt.split(/\s+/).slice(0, 5).join(" ") : `session ${id.slice(0, 8)}`);
      const wt = await createWorktree({
        repo: project.dir,
        worktreesRoot: join(this.root, WORKTREES_DIR),
        project: project.name,
        name: wtName,
        base,
        lockReason: LOCK_PREFIX + id,
      });
      rec.cwd = wt.path;
      rec.worktree = wt;
      this.note(`${project.name}: worktree ${wt.branch} from ${base}`);
    }
    this.index.put(rec);
    const l: Live = { rec, state: "stopped", recent: [] };
    this.live.set(id, l);
    try {
      const child = await this.ensureRunning(l, req.model);
      this.note(`${this.label(l)} started`);
      if (req.prompt) {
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

  async stopAll(): Promise<void> {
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
