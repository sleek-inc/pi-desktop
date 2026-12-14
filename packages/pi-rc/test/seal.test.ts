import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { describe, it } from "node:test";
import * as seal from "../src/seal.ts";

describe("seal", () => {
  it("round-trips JSON and binds the associated data", () => {
    const key = seal.newKey();
    const p = seal.sealJson(key, "sk_1", { a: [1, "ü"] }, seal.aad.event("s", 1, "delta"));
    assert.equal(p.alg, "a256gcm-v1");
    assert.deepEqual(seal.openJson(p, seal.aad.event("s", 1, "delta"), () => key), { a: [1, "ü"] });
    assert.throws(() => seal.openJson(p, seal.aad.event("s", 2, "delta"), () => key));
    assert.throws(() => seal.openJson(p, seal.aad.event("s", 1, "delta"), () => undefined), /no key/);
  });

  it("wraps keys for a device", () => {
    const seed = randomBytes(32);
    const key = seal.newKey();
    const w = seal.wrapKey(seal.publicKeyFromSeed(seed), "hk_1", "c1", key);
    assert.deepEqual(seal.unwrapKey(seed, "hk_1", "c1", w), key);
    assert.throws(() => seal.unwrapKey(seed, "hk_1", "c2", w));
  });

  it("normalizes and checks pairing codes", () => {
    const code = seal.generateCode();
    assert.equal(seal.normalizeCode(seal.formatCode(code).toLowerCase()), code);
    assert.equal(seal.normalizeCode("ilo0-0000-0000-0000"), "1100000000000000");
    assert.equal(seal.normalizeCode("nope"), undefined);
    const ck = seal.codeKey(code);
    const pk = randomBytes(1216);
    assert.ok(seal.verifyClientMac(ck, "c1", pk, seal.clientMac(ck, "c1", pk)));
    assert.ok(!seal.verifyClientMac(ck, "c1", randomBytes(1216), seal.clientMac(ck, "c1", pk)));
  });
});
