import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";

export type PiRecord = { type?: string; id?: string; [k: string]: unknown };

/** How to start pi: the executable and the arguments before pi's own. */
export interface PiCommand {
  cmd: string;
  args: string[];
}

export interface PiChildOptions {
  pi: PiCommand;
  cwd: string;
  args: string[];
  env?: NodeJS.ProcessEnv;
  onRecord: (record: PiRecord) => void;
  /** A message from the extension the supervisor loads into pi (`child/threads.ts`). */
  onMessage?: (message: PiRecord) => void;
  onExit: (code: number | null, signal: NodeJS.Signals | null, stderrTail: string) => void;
}

/**
 * One pi process that speaks JSON lines. Splits stdout strictly on LF (not on U+2028 or
 * U+2029, which Node's readline would) and correlates responses by id.
 */
export class PiChild {
  readonly proc: ChildProcessWithoutNullStreams;
  private buf = "";
  private stderrTail = "";
  private nextId = 1;
  private pending = new Map<string, { resolve: (r: PiRecord) => void; reject: (e: Error) => void }>();
  private opts: PiChildOptions;
  exited = false;

  constructor(opts: PiChildOptions) {
    this.opts = opts;
    this.proc = spawn(opts.pi.cmd, [...opts.pi.args, ...opts.args], {
      cwd: opts.cwd,
      env: opts.env ?? process.env,
      // The fourth is Node's IPC channel, for `child/threads.ts`.
      stdio: ["pipe", "pipe", "pipe", "ipc"],
    }) as ChildProcessWithoutNullStreams;
    this.proc.on("message", (m) => opts.onMessage?.(m as PiRecord));
    this.proc.stdout.setEncoding("utf8").on("data", (chunk: string) => this.onData(chunk));
    this.proc.stderr.setEncoding("utf8").on("data", (chunk: string) => {
      this.stderrTail = (this.stderrTail + chunk).slice(-4000);
    });
    this.proc.stdin.on("error", () => {});
    this.proc.on("error", (err) => {
      this.stderrTail += `\n${String(err)}`;
    });
    this.proc.on("close", (code, signal) => {
      this.exited = true;
      for (const p of this.pending.values()) p.reject(new Error("pi exited"));
      this.pending.clear();
      opts.onExit(code, signal, this.stderrTail);
    });
  }

  get pid(): number | undefined {
    return this.proc.pid;
  }

  private onData(chunk: string) {
    this.buf += chunk;
    let nl: number;
    while ((nl = this.buf.indexOf("\n")) >= 0) {
      let line = this.buf.slice(0, nl);
      this.buf = this.buf.slice(nl + 1);
      if (line.endsWith("\r")) line = line.slice(0, -1);
      if (!line.trim()) continue;
      let rec: PiRecord;
      try {
        rec = JSON.parse(line);
      } catch {
        continue; // pi reserves stdout for records; ignore anything else
      }
      if (rec.type === "response" && typeof rec.id === "string" && this.pending.has(rec.id)) {
        const p = this.pending.get(rec.id)!;
        this.pending.delete(rec.id);
        p.resolve(rec);
        continue;
      }
      this.opts.onRecord(rec);
    }
  }

  /** Write a record without waiting for an answer. */
  write(record: object): void {
    if (this.exited) throw new Error("pi is not running");
    this.proc.stdin.write(JSON.stringify(record) + "\n");
  }

  /** Send a message to the extension in pi. */
  send(message: object): void {
    if (this.exited || !this.proc.connected) throw new Error("pi is not running");
    this.proc.send(message, () => {}); // a child that just went away reports through onExit
  }

  /** Send a command and wait for its `response` record. */
  request(command: PiRecord, timeoutMs = 120_000): Promise<PiRecord> {
    const id = `rc-${this.nextId++}`;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`pi did not answer ${command.type} in time`));
      }, timeoutMs);
      this.pending.set(id, {
        resolve: (r) => {
          clearTimeout(timer);
          resolve(r);
        },
        reject: (e) => {
          clearTimeout(timer);
          reject(e);
        },
      });
      try {
        this.write({ ...command, id });
      } catch (e) {
        clearTimeout(timer);
        this.pending.delete(id);
        reject(e as Error);
      }
    });
  }

  /** Close stdin for an orderly shutdown; SIGTERM, then SIGKILL, if pi lingers. */
  stop(graceMs = 5000): Promise<void> {
    if (this.exited) return Promise.resolve();
    return new Promise((resolve) => {
      this.proc.once("close", () => resolve());
      this.proc.stdin.end();
      const t1 = setTimeout(() => this.proc.kill("SIGTERM"), graceMs);
      const t2 = setTimeout(() => this.proc.kill("SIGKILL"), graceMs * 2);
      this.proc.once("close", () => {
        clearTimeout(t1);
        clearTimeout(t2);
      });
    });
  }
}
