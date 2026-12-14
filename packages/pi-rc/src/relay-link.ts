import type { Supervisor } from "./supervisor.ts";
import { type AppRequest, type Event, type Frame, type HostUpdate, plain, PROTOCOL_VERSION } from "./wire.ts";

export type LinkState = "connecting" | "connected" | "offline";

export interface RelayLinkOptions {
  url: string;
  token?: string;
  supervisor: Supervisor;
}

/**
 * The host's outbound WebSocket to the relay. Reconnects with backoff; after
 * each reconnect it resends the events the relay's log is missing.
 */
export class RelayLink {
  state: LinkState = "offline";
  lastError: string | undefined;
  private ws: WebSocket | undefined;
  private opts: RelayLinkOptions;
  private closed = false;
  private backoff = 500;
  private retryTimer: NodeJS.Timeout | undefined;
  private listeners = new Set<() => void>();

  constructor(opts: RelayLinkOptions) {
    this.opts = opts;
  }

  onChange(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private set(state: LinkState, err?: string) {
    this.state = state;
    if (err !== undefined) this.lastError = err;
    for (const fn of this.listeners) fn();
  }

  start(): void {
    this.closed = false;
    this.connect();
    this.opts.supervisor.setSink({
      event: (ev) => this.send({ type: "event", ...ev }),
      hostUpdate: (u: HostUpdate) => this.send({ type: "host_event", body: plain(u) }),
    });
  }

  stop(): void {
    this.closed = true;
    clearTimeout(this.retryTimer);
    this.opts.supervisor.setSink(undefined);
    this.ws?.close(1000, "host stopping");
    this.set("offline");
  }

  private send(frame: Frame): boolean {
    if (this.state !== "connected" || !this.ws || this.ws.readyState !== WebSocket.OPEN) return false;
    this.ws.send(JSON.stringify(frame));
    return true;
  }

  private connect() {
    if (this.closed) return;
    this.set("connecting");
    let ws: WebSocket;
    try {
      ws = new WebSocket(this.opts.url);
    } catch (e) {
      this.scheduleRetry(String(e));
      return;
    }
    this.ws = ws;
    const sup = this.opts.supervisor;
    ws.onopen = () => {
      ws.send(
        JSON.stringify({
          type: "hello",
          role: "host",
          device_id: sup.identity.hostId,
          name: sup.identity.name,
          protocol: PROTOCOL_VERSION,
          ...(this.opts.token ? { token: this.opts.token } : {}),
        } satisfies Frame),
      );
    };
    ws.onmessage = (msg) => {
      let frame: Frame;
      try {
        frame = JSON.parse(String(msg.data)) as Frame;
      } catch {
        return;
      }
      void this.onFrame(frame);
    };
    ws.onerror = () => {};
    ws.onclose = (ev) => {
      if (this.ws !== ws) return;
      this.ws = undefined;
      if (this.closed) return;
      this.scheduleRetry(this.lastError ?? `closed (${ev.code}${ev.reason ? " " + ev.reason : ""})`);
    };
  }

  private scheduleRetry(err: string) {
    this.set("offline", err);
    clearTimeout(this.retryTimer);
    this.retryTimer = setTimeout(() => this.connect(), this.backoff);
    this.backoff = Math.min(this.backoff * 2, 15_000);
  }

  private async onFrame(frame: Frame) {
    const sup = this.opts.supervisor;
    switch (frame.type) {
      case "welcome": {
        this.backoff = 500;
        this.lastError = undefined;
        this.set("connected");
        const missing: Event[] = sup.reconcile(frame.session_heads);
        for (const ev of missing) this.send({ type: "event", ...ev });
        sup.note(`relay connected${missing.length ? `, resent ${missing.length} events` : ""}`);
        return;
      }
      case "request": {
        if (!frame.from) return;
        let result;
        if (frame.body.alg !== "plain") {
          result = { ok: false, error: `payload algorithm ${frame.body.alg} is not supported yet` };
        } else {
          result = await sup.handle(frame.body.data as unknown as AppRequest);
        }
        this.send({ type: "response", to: frame.from, req_id: frame.req_id, body: plain(result) });
        return;
      }
      case "error":
        this.lastError = frame.message;
        sup.note(`relay error: ${frame.message}`);
        this.set(this.state);
        return;
      default:
        return;
    }
  }
}
