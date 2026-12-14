// Writes crates/seal/tests/vectors.json: data sealed by this TypeScript code
// that the Rust crate must open. Run after changing either side:
//   node packages/pi-rc/scripts/seal-vectors.ts
import { writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { aad, b64, clientMac, codeKey, hostMac, normalizeCode, publicKeyFromSeed, sealJson, wrapKey } from "../src/seal.ts";

const seed = new Uint8Array(32).map((_, i) => i + 1);
const key = new Uint8Array(32).map((_, i) => 255 - i);
const pk = publicKeyFromSeed(seed);
const code = normalizeCode("K7P2-9XQM-4TWD-HC3A")!;
const ck = codeKey(code);
const vectors = {
  seed: b64(seed),
  public_key: b64(pk),
  key: b64(key),
  wrap: { kid: "hk_test", device_id: "c_test", ...wrapKey(pk, "hk_test", "c_test", key) },
  sealed_event: { session_id: "s1", seq: 42, kind: "delta", value: { hello: "wörld" } },
  sealed_event_payload: sealJson(key, "sk_s1", { hello: "wörld" }, aad.event("s1", 42, "delta")),
  pairing: {
    code,
    code_key: b64(ck),
    client_mac: clientMac(ck, "c_test", pk),
    host_mac: hostMac(ck, "h_test", "c_test", pk),
  },
};
const out = fileURLToPath(new URL("../../../crates/seal/tests/vectors.json", import.meta.url));
writeFileSync(out, JSON.stringify(vectors, null, 2) + "\n");
console.log(`wrote ${out}`);
