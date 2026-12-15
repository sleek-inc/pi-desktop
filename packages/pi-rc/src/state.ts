import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { hostname } from "node:os";
import { basename, dirname, join } from "node:path";
import { WORKTREES_DIR } from "./scan.ts";

export interface SessionRecord {
  id: string;
  projectId: string;
  /** The project's coordinator. Every other session is a thread. */
  coordinator?: boolean;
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
  /** The start of the latest reply. */
  preview?: string;
  /** The coordinator gave this thread its current task, and gets the result. */
  report?: boolean;
  /** For a coordinator: what happened in threads without it, told on its next turn. */
  notes?: string[];
  /** Where pi keeps the conversation. */
  sessionFile?: string;
  /** GitHub pull request the worktree started from. */
  pullRequest?: number;
  /** pi's own session file, once pi moved the session to a new file (a fork). */
  piSession?: string;
  /** One-shot: fork this pi session file on the first start. */
  forkFrom?: string;
  /** One-shot: then fork again from this entry (an earlier user message). */
  forkEntry?: string;
  /** pi has run for it, so pi knows its model. */
  started?: boolean;
  /** Last seq this host assigned in the session's log. */
  seq: number;
}

export interface HostIdentity {
  hostId: string;
  /** Full name, shown only to paired devices: `laptop · ~/codebases`. */
  name: string;
  /** Base64 secret the relay checks on every connection. */
  deviceSecret: string;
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
  if (existing?.hostId) {
    if (!existing.deviceSecret) {
      existing.deviceSecret = randomBytes(32).toString("base64");
      writeJsonAtomic(path, existing);
    }
    return existing;
  }
  const home = process.env.HOME ?? "";
  const shown = home && root.startsWith(home) ? "~" + root.slice(home.length) : root;
  const id: HostIdentity = {
    hostId: "h_" + randomBytes(12).toString("base64url"),
    name: `${hostname()} · ${shown || basename(root)}`,
    deviceSecret: randomBytes(32).toString("base64"),
  };
  writeJsonAtomic(path, id);
  return id;
}

export interface TrustedDevice {
  id: string;
  name: string;
  /** Base64 X-Wing public key. */
  publicKey: string;
  pairedAt: number;
}

interface KeyFile {
  version: 1;
  hostKey: { kid: string; key: string };
  sessionKeys: Record<string, string>;
  devices: TrustedDevice[];
}

/**
 * Keys only this host and its paired devices hold: the host key, one key per
 * session, and the devices allowed to receive them. Kept in a 0600 file.
 */
export class KeyStore {
  private path: string;
  private data: KeyFile;

  constructor(root: string) {
    this.path = join(stateDir(root), "keys.json");
    const existing = readJson<KeyFile>(this.path);
    this.data = existing ?? {
      version: 1,
      hostKey: { kid: "hk_" + randomBytes(6).toString("base64url"), key: randomBytes(32).toString("base64") },
      sessionKeys: {},
      devices: [],
    };
    if (!existing) this.save();
  }

  private save() {
    writeJsonAtomic(this.path, this.data);
  }

  get hostKid(): string {
    return this.data.hostKey.kid;
  }

  get hostKey(): Buffer {
    return Buffer.from(this.data.hostKey.key, "base64");
  }

  sessionKid(sessionId: string): string {
    return `sk_${sessionId}`;
  }

  /** The key for a session, and whether it was just created. */
  sessionKey(sessionId: string): { key: Buffer; created: boolean } {
    const existing = this.data.sessionKeys[sessionId];
    if (existing) return { key: Buffer.from(existing, "base64"), created: false };
    const key = randomBytes(32);
    this.data.sessionKeys[sessionId] = key.toString("base64");
    this.save();
    return { key, created: true };
  }

  keyFor(kid: string): Buffer | undefined {
    if (kid === this.data.hostKey.kid) return this.hostKey;
    if (kid.startsWith("sk_")) {
      const k = this.data.sessionKeys[kid.slice(3)];
      return k ? Buffer.from(k, "base64") : undefined;
    }
    return undefined;
  }

  /** Every key, as (kid, key), for wrapping to a new device. */
  allKeys(): [string, Buffer][] {
    return [
      [this.hostKid, this.hostKey],
      ...Object.entries(this.data.sessionKeys).map(([sid, k]) => [this.sessionKid(sid), Buffer.from(k, "base64")] as [string, Buffer]),
    ];
  }

  get devices(): TrustedDevice[] {
    return this.data.devices;
  }

  addDevice(d: TrustedDevice): void {
    this.data.devices = this.data.devices.filter((x) => x.id !== d.id);
    this.data.devices.push(d);
    this.save();
  }

  removeDevice(id: string): void {
    this.data.devices = this.data.devices.filter((x) => x.id !== id);
    this.save();
  }
}

/** Per-project answers to "load this project's own .pi settings?". */
export class TrustStore {
  private path: string;
  private data: Record<string, boolean>;

  constructor(root: string) {
    this.path = join(stateDir(root), "trust.json");
    this.data = readJson<Record<string, boolean>>(this.path) ?? {};
  }

  get(projectId: string): boolean | undefined {
    return this.data[projectId];
  }

  set(projectId: string, trusted: boolean): void {
    this.data[projectId] = trusted;
    writeJsonAtomic(this.path, this.data);
  }
}

/** Optional `<root>/.pi-rc.json`, written by the user. */
export interface RootConfig {
  /** Shell command run in each new worktree of a project before pi starts, by project name. */
  setup?: Record<string, string>;
  /** Stop pi processes idle this long; 0 keeps them. Default 30. */
  idleMinutes?: number;
}

export function loadRootConfig(root: string): RootConfig {
  return readJson<RootConfig>(join(root, ".pi-rc.json")) ?? {};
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
