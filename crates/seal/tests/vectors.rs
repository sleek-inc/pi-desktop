//! Data sealed by the TypeScript host (packages/pi-rc/src/seal.ts) must open here.
use pi_seal::{DeviceKey, aad, open_json, pairing, unb64};
use serde_json::Value;

fn vectors() -> Value {
    serde_json::from_str(include_str!("vectors.json")).unwrap()
}

fn bytes(v: &Value) -> Vec<u8> {
    unb64(v.as_str().unwrap()).unwrap()
}

#[test]
fn typescript_interop() {
    let v = vectors();
    let seed: [u8; 32] = bytes(&v["seed"]).try_into().unwrap();
    let dev = DeviceKey::from_seed(seed);
    assert_eq!(
        dev.public_key(),
        bytes(&v["public_key"]),
        "X-Wing public keys differ"
    );

    let w = &v["wrap"];
    let key = dev
        .unwrap_key(
            w["kid"].as_str().unwrap(),
            w["device_id"].as_str().unwrap(),
            &bytes(&w["enc"]),
            &bytes(&w["wrapped"]),
        )
        .unwrap();
    assert_eq!(key.to_vec(), bytes(&v["key"]));

    let ev = &v["sealed_event"];
    let payload: pi_protocol::Payload =
        serde_json::from_value(v["sealed_event_payload"].clone()).unwrap();
    let opened = open_json(
        &payload,
        &aad::event(
            ev["session_id"].as_str().unwrap(),
            ev["seq"].as_u64().unwrap(),
            ev["kind"].as_str().unwrap(),
        ),
        |kid| (kid == "sk_s1").then_some(key),
    )
    .unwrap();
    assert_eq!(opened, ev["value"]);

    let p = &v["pairing"];
    let code = p["code"].as_str().unwrap();
    let ck = pairing::code_key(code);
    assert_eq!(ck.to_vec(), bytes(&p["code_key"]));
    let pk = dev.public_key();
    assert_eq!(
        pairing::client_mac(&ck, "c_test", &pk),
        p["client_mac"].as_str().unwrap()
    );
    assert!(pairing::verify_host_mac(
        &ck,
        "h_test",
        "c_test",
        &pk,
        p["host_mac"].as_str().unwrap()
    ));
}
