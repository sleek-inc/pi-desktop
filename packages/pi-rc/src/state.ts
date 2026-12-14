import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { hostname } from "node:os";
import { basename, dirname, join } from "node:path";
import { WORKTREES_DIR } from "./scan.ts";

export interface SessionRecord {
  id: string;
  projectId: string;
  name?: string;
  /** Where pi runs: the worktree, or the project folder for non-git projects. */
  cwd: string;
  worktree?: {
    path: string;
    branch: string;
    base: string;
    baseSha: string;
  };
  created: number;
  modified: number;
  firstMessage?: string;
  /** Last seq this host assigned in the session's log. */
  seq: number;
}

export interface HostIdentity {
  hostId: string;
  name: string;
}

/** `<root>/.pi-worktrees/.pi-rc`, where the supervisor keeps its own files. */
export function stateDir(root: string): string {
  return join(root, WORKTREES_DIR, ".pi-rc");
}

function writeJsonAtomic(path: string, value: unknown) {
  mkdirSync(dirname(path), { recursive: true });
  const tmp = `${path}.${process.pid}.tmp`;
  writeFileSync(tmp, JSON.stringify(value, null, 2) + "\n", { mode: 0o600 });
  renameSync(tmp, path);
}

function readJson<T>(path: string): T | undefined {
  try {
    return JSON.parse(readFileSync(path, "utf8")) as T;
  } catch {
    return undefined;
  }
}

/**
 * The host's identity is per root folder: `pi --rc` in `~/codebases` and in
 * `~/src` are two hosts in the app.
 */
export function loadIdentity(root: string): HostIdentity {
  const path = join(stateDir(root), "host.json");
  const existing = readJson<HostIdentity>(path);
  if (existing?.hostId) return existing;
  const home = process.env.HOME ?? "";
  const shown = home && root.startsWith(home) ? "~" + root.slice(home.length) : root;
  const id: HostIdentity = {
    hostId: "h_" + randomBytes(12).toString("base64url"),
    name: `${hostname()} · ${shown || basename(root)}`,
  };
  writeJsonAtomic(path, id);
  return id;
}

/** Local index of sessions this supervisor started: session, project, worktree, seq. */
export class SessionIndex {
  private path: string;
  private records = new Map<string, SessionRecord>();
  private timer: NodeJS.Timeout | undefined;

  constructor(root: string) {
    this.path = join(stateDir(root), "sessions.json");
    const data = readJson<{ sessions: SessionRecord[] }>(this.path);
    for (const r of data?.sessions ?? []) this.records.set(r.id, r);
  }

  get(id: string): SessionRecord | undefined {
    return this.records.get(id);
  }

  all(): SessionRecord[] {
    return [...this.records.values()];
  }

  put(rec: SessionRecord): void {
    this.records.set(rec.id, rec);
    this.saveSoon();
  }

  delete(id: string): void {
    this.records.delete(id);
    this.saveSoon();
  }

  /** Coalesce frequent updates (every event bumps a seq) into one write. */
  saveSoon(): void {
    if (this.timer) return;
    this.timer = setTimeout(() => {
      this.timer = undefined;
      this.flush();
    }, 1000);
    this.timer.unref?.();
  }

  flush(): void {
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = undefined;
    }
    writeJsonAtomic(this.path, { version: 1, sessions: this.all() });
  }

  exists(): boolean {
    return existsSync(this.path);
  }
}
