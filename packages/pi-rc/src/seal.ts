// End-to-end sealing, host side. Mirrors crates/seal (Rust); the formats must
// stay identical. AES-GCM, HKDF, HMAC and scrypt come from node:crypto;
// X-Wing (X25519 + ML-KEM-768) from @noble/post-quantum.

import {
  createCipheriv,
  createDecipheriv,
  createHmac,
  hkdfSync,
  randomBytes,
  scryptSync,
  timingSafeEqual,
} from "node:crypto";
import { ml_kem768_x25519 as XWing } from "@noble/post-quantum/hybrid.js";
import type { Payload } from "./protocol/Payload.ts";

export const ALG = "a256gcm-v1";
const NONCE_LEN = 12;
const TAG_LEN = 16;

export const b64 = (b: Uint8Array): string => Buffer.from(b).toString("base64");
export const unb64 = (s: string): Buffer => Buffer.from(s, "base64");

export const aad = {
  event: (sessionId: string, seq: number, kind: string) => `pi-seal/v1/event\0${sessionId}\0${seq}\0${kind}`,
  request: (hostId: string, reqId: string) => `pi-seal/v1/request\0${hostId}\0${reqId}`,
  response: (hostId: string, reqId: string) => `pi-seal/v1/response\0${hostId}\0${reqId}`,
  hostEvent: (hostId: string) => `pi-seal/v1/host_event\0${hostId}`,
  wrap: (kid: string, deviceId: string) => `pi-seal/v1/wrap\0${kid}\0${deviceId}`,
};

export function newKey(): Buffer {
  return randomBytes(32);
}

/** AES-256-GCM; returns nonce || ciphertext || tag. */
export function sealBytes(key: Uint8Array, plaintext: Uint8Array, aadText: string): Buffer {
  const nonce = randomBytes(NONCE_LEN);
  const c = createCipheriv("aes-256-gcm", key, nonce);
  c.setAAD(Buffer.from(aadText));
  const ct = Buffer.concat([c.update(plaintext), c.final()]);
  return Buffer.concat([nonce, ct, c.getAuthTag()]);
}

export function openBytes(key: Uint8Array, data: Uint8Array, aadText: string): Buffer {
  if (data.length < NONCE_LEN + TAG_LEN) throw new Error("sealed payload is malformed");
  const buf = Buffer.from(data);
  const d = createDecipheriv("aes-256-gcm", key, buf.subarray(0, NONCE_LEN));
  d.setAAD(Buffer.from(aadText));
  d.setAuthTag(buf.subarray(buf.length - TAG_LEN));
  return Buffer.concat([d.update(buf.subarray(NONCE_LEN, buf.length - TAG_LEN)), d.final()]);
}

export function sealJson(key: Uint8Array, kid: string, value: unknown, aadText: string): Payload {
  const data = sealBytes(key, Buffer.from(JSON.stringify(value)), aadText);
  return { alg: ALG, kid, data: b64(data) };
}

export function openJson(
  payload: Payload,
  aadText: string,
  keyFor: (kid: string) => Uint8Array | undefined,
): unknown {
  if (payload.alg !== ALG) throw new Error(`payload algorithm ${payload.alg} is not supported`);
  if (!payload.kid || typeof payload.data !== "string") throw new Error("sealed payload is malformed");
  const key = keyFor(payload.kid);
  if (!key) throw new Error(`no key ${payload.kid}`);
  return JSON.parse(openBytes(key, unb64(payload.data), aadText).toString("utf8"));
}

function wrapKeyFromSecret(ss: Uint8Array): Buffer {
  return Buffer.from(hkdfSync("sha256", ss, Buffer.alloc(0), "pi-seal/v1/wrap", 32));
}

export interface WrappedKey {
  enc: string;
  wrapped: string;
}

/** Wrap a 32-byte key for a device's X-Wing public key. */
export function wrapKey(publicKey: Uint8Array, kid: string, deviceId: string, key: Uint8Array): WrappedKey {
  const { cipherText, sharedSecret } = XWing.encapsulate(publicKey);
  const wrapped = sealBytes(wrapKeyFromSecret(sharedSecret), key, aad.wrap(kid, deviceId));
  return { enc: b64(cipherText), wrapped: b64(wrapped) };
}

/** Device side of wrapKey (used in tests; clients are Rust). */
export function unwrapKey(seed: Uint8Array, kid: string, deviceId: string, w: WrappedKey): Buffer {
  const { secretKey } = XWing.keygen(seed);
  const ss = XWing.decapsulate(unb64(w.enc), secretKey);
  return openBytes(wrapKeyFromSecret(ss), unb64(w.wrapped), aad.wrap(kid, deviceId));
}

export function publicKeyFromSeed(seed: Uint8Array): Uint8Array {
  return XWing.keygen(seed).publicKey;
}

// ---- pairing ----------------------------------------------------------------

export const ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
export const CODE_LEN = 16;
export const ID_LEN = 6;

export function generateCode(): string {
  return [...randomBytes(CODE_LEN)].map((b) => ALPHABET[b & 31]).join("");
}

export function normalizeCode(code: string): string | undefined {
  let out = "";
  for (const ch of code.toUpperCase()) {
    if (ch === "-" || ch === " ") continue;
    const c = ch === "O" ? "0" : ch === "I" || ch === "L" ? "1" : ch;
    if (!ALPHABET.includes(c)) return undefined;
    out += c;
  }
  return out.length === CODE_LEN ? out : undefined;
}

export function formatCode(code: string): string {
  return code.match(/.{1,4}/g)!.join("-");
}

export function pairingId(code: string): string {
  return code.slice(0, ID_LEN);
}

export function codeKey(code: string): Buffer {
  return scryptSync(code, `pi-pair/v1\0${pairingId(code)}`, 32, {
    N: 1 << 15,
    r: 8,
    p: 1,
    maxmem: 64 * 1024 * 1024,
  });
}

const mac = (key: Uint8Array, msg: string) => createHmac("sha256", key).update(msg).digest();

export function clientMac(key: Uint8Array, clientId: string, publicKey: Uint8Array): string {
  return b64(mac(key, `pi-pair/v1/client\0${clientId}\0${b64(publicKey)}`));
}

export function verifyClientMac(key: Uint8Array, clientId: string, publicKey: Uint8Array, given: string): boolean {
  const want = mac(key, `pi-pair/v1/client\0${clientId}\0${b64(publicKey)}`);
  const got = unb64(given);
  return got.length === want.length && timingSafeEqual(got, want);
}

export function hostMac(key: Uint8Array, hostId: string, clientId: string, publicKey: Uint8Array): string {
  return b64(mac(key, `pi-pair/v1/host\0${hostId}\0${clientId}\0${b64(publicKey)}`));
}
