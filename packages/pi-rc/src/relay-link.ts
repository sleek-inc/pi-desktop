import { hostname } from "node:os";
import * as seal from "./seal.ts";
import type { KeyStore } from "./state.ts";
import type { Supervisor } from "./supervisor.ts";
import type { KeyEnvelope } from "./protocol/KeyEnvelope.ts";
import type { PairRequest } from "./protocol/PairRequest.ts";
import { type AppRequest, type AppResult, type Event, type Frame, type HostUpdate, plain, PROTOCOL_VERSION } from "./wire.ts";

export type LinkState = "connecting" | "connected" | "offline";

export interface RelayLinkOptions {
  url: string;
  token?: string;
  supervisor: Supervisor;
}

export interface Pairing {
  /** Normalized 16-character code. */
  code: string;
  /** Set once the relay has opened the pairing. */
  expiresAt?: number;
  /** Wrong codes so far; the code is burned after three. */
  failures: number;
}

/**
 * The host's outbound WebSocket to the relay. Seals everything it sends,
 * runs pairing, and hands out keys to paired devices. Reconnects with
 * backoff; after each reconnect it resends the events the relay is missing.
 */
export class RelayLink {
  state: LinkState = "offline";
  lastError: string | undefined;
  pairing: Pairing | undefined;
  private ws: WebSocket | undefined;
  private opts: RelayLinkOptions;
  private keys: KeyStore;
  private closed = false;
  private backoff = 500;
  private retryTimer: NodeJS.Timeout | undefined;
  private listeners = new Set<() => void>();

  constructor(opts: RelayLinkOptions) {
    this.opts = opts;
    this.keys = opts.supervisor.keys;
  }

  get hostId(): string {
    return this.opts.supervisor.identity.hostId;
  }

  onChange(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private changed() {
    for (const fn of this.listeners) fn();
  }

  private set(state: LinkState, err?: string) {
    this.state = state;
    if (err !== undefined) this.lastError = err;
    this.changed();
  }

  start(): void {
    this.closed = false;
    this.connect();
    this.opts.supervisor.setSink({
      event: (ev) => this.sendEvent(ev),
      hostUpdate: (u: HostUpdate) =>
        this.send({
          type: "host_event",
          body: seal.sealJson(this.keys.hostKey, this.keys.hostKid, u, seal.aad.hostEvent(this.hostId)),
        }),
    });
  }

  stop(): void {
    this.closed = true;
    clearTimeout(this.retryTimer);
    this.opts.supervisor.setSink(undefined);
    this.ws?.close(1000, "host stopping");
    this.set("offline");
  }

  /** Show a new pairing code and open it on the relay. */
  startPairing(): void {
    this.pairing = { code: seal.generateCode(), failures: 0 };
    this.changed();
    this.offerPairing();
  }

  private offerPairing() {
    if (this.pairing && this.state === "connected") {
      this.send({ type: "pair_offer", pairing_id: seal.pairingId(this.pairing.code) });
    }
  }

  /** What a client needs to pair: relay URL and code, as a link for QR codes. */
  pairingUrl(): string | undefined {
    if (!this.pairing) return undefined;
    const q = new URLSearchParams({ relay: this.opts.url, code: seal.formatCode(this.pairing.code) });
    return `pidesktop://pair?${q}`;
  }

  private send(frame: Frame): boolean {
    if (this.state !== "connected" || !this.ws || this.ws.readyState !== WebSocket.OPEN) return false;
    this.ws.send(JSON.stringify(frame));
    return true;
  }

  private sendEvent(ev: Event) {
    if (this.state !== "connected") return; // resent after reconnect
    const { key, created } = this.keys.sessionKey(ev.session_id);
    const kid = this.keys.sessionKid(ev.session_id);
    if (created) this.putEnvelopes(this.keys.devices.map((d) => [d, kid, key] as const));
    this.send({
      type: "event",
      ...ev,
      body: seal.sealJson(key, kid, ev.body.data, seal.aad.event(ev.session_id, ev.seq, ev.kind)),
    });
  }

  private putEnvelopes(items: readonly (readonly [{ id: string; publicKey: string }, string, Buffer])[]) {
    const envelopes: KeyEnvelope[] = items.map(([device, kid, key]) => ({
      kid,
      device_id: device.id,
      ...seal.wrapKey(seal.unb64(device.publicKey), kid, device.id, key),
    }));
    // Keep frames well under the relay's limit (each envelope is ~1.6 KB).
    for (let i = 0; i < envelopes.length; i += 500) {
      this.send({ type: "put_envelopes", envelopes: envelopes.slice(i, i + 500) });
    }
  }

  /** Every key for every trusted device (after a reconnect or for a new device). */
  private shareKeys(devices = this.keys.devices) {
    const all = this.keys.allKeys();
    this.putEnvelopes(devices.flatMap((d) => all.map(([kid, key]) => [d, kid, key] as const)));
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
          // The relay sees only the machine name; the full name is sealed.
          name: hostname(),
          protocol: PROTOCOL_VERSION,
          device_secret: sup.identity.deviceSecret,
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
      void this.onFrame(frame).catch((e) => sup.note(`relay frame failed: ${String(e)}`));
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
    if (this.pairing) this.pairing.expiresAt = undefined;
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
        this.shareKeys();
        const missing: Event[] = sup.reconcile(frame.session_heads);
        for (const ev of missing) this.sendEvent(ev);
        sup.note(`relay connected${missing.length ? `, resent ${missing.length} events` : ""}`);
        if (this.keys.devices.length === 0 && !this.pairing) this.startPairing();
        else this.offerPairing();
        return;
      }
      case "request": {
        if (!frame.from) return;
        let result: AppResult;
        try {
          const req = seal.openJson(frame.body, seal.aad.request(this.hostId, frame.req_id), (kid) =>
            this.keys.keyFor(kid),
          ) as AppRequest;
          result = await sup.handle(req);
        } catch (e) {
          // Can't be read by the sender anyway if its keys are wrong, so plain.
          this.send({
            type: "response",
            to: frame.from,
            req_id: frame.req_id,
            body: plain({ ok: false, error: `could not open request: ${e instanceof Error ? e.message : e}` }),
          });
          return;
        }
        this.send({
          type: "response",
          to: frame.from,
          req_id: frame.req_id,
          body: seal.sealJson(this.keys.hostKey, this.keys.hostKid, result, seal.aad.response(this.hostId, frame.req_id)),
        });
        return;
      }
      case "pair_open":
        if (this.pairing && seal.pairingId(this.pairing.code) === frame.pairing_id) {
          this.pairing.expiresAt = Date.now() + frame.expires_in_secs * 1000;
          this.changed();
        }
        return;
      case "pair_request":
        this.onPairRequest(frame);
        return;
      case "error":
        this.lastError = frame.message;
        sup.note(`relay error: ${frame.message}`);
        if (/pairing id is in use/.test(frame.message) && this.pairing) this.startPairing();
        this.changed();
        return;
      default:
        return;
    }
  }

  private onPairRequest(p: PairRequest & { type: "pair_request" }) {
    const sup = this.opts.supervisor;
    const client = p.from;
    if (!client) return;
    const reject = (error: string) => {
      sup.note(`pairing refused for ${p.name}: ${error}`);
      this.send({ type: "pair_result", to: client, accepted: false, error });
    };
    if (!this.pairing || seal.pairingId(this.pairing.code) !== p.pairing_id) return reject("no such pairing");
    if (this.pairing.expiresAt && Date.now() > this.pairing.expiresAt) return reject("the code expired");
    const ck = seal.codeKey(this.pairing.code);
    const pk = seal.unb64(p.public_key);
    if (pk.length !== 1216 || !seal.verifyClientMac(ck, client, pk, p.mac)) {
      // A typo, or a relay swapping keys. Three strikes burn the code.
      this.pairing.failures += 1;
      if (this.pairing.failures >= 3) this.pairing = undefined;
      this.changed();
      return reject("the code didn't match");
    }
    const device = { id: client, name: p.name.slice(0, 80), publicKey: p.public_key, pairedAt: Date.now() };
    this.keys.addDevice(device);
    this.pairing = undefined;
    this.send({ type: "pair_result", to: client, accepted: true, mac: seal.hostMac(ck, this.hostId, client, pk) });
    this.shareKeys([device]);
    sup.note(`paired with ${device.name}`);
    this.changed();
  }

  /** Forget a paired device: no new keys, and the relay drops its link. */
  unpair(deviceId: string): void {
    this.keys.removeDevice(deviceId);
    this.send({ type: "unlink", device_id: deviceId });
    this.changed();
  }
}
