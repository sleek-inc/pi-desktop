//! End-to-end sealing of relay payloads.
//!
//! * Every client device holds an X-Wing (X25519 + ML-KEM-768) key pair.
//! * A host makes AES-256-GCM keys: one host key for requests, responses and
//!   host-wide updates, and one key per session for its event log. It wraps
//!   each key for every trusted device ([`wrap_key`]); the relay stores the
//!   envelopes but can't open them.
//! * Every sealed payload binds its routing data as associated data
//!   ([`aad`]), so the relay can't move a frame to another session, seq or
//!   request.
//! * Pairing ([`pairing`]) proves both ends saw the same code, so a relay
//!   that swaps keys is caught.
//!
//! The TypeScript side (`packages/pi-rc/src/seal.ts`) implements the same
//! formats; `tests/vectors.rs` checks them against each other.

use aes_gcm::aead::{Aead, KeyInit, Payload as AeadPayload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hkdf::Hkdf;
use pi_protocol::{Payload, alg};
use sha2::{Digest, Sha256};
use x_wing::{Decapsulate, DecapsulationKey, EncapsulationKey, KeyExport};

pub mod pairing;

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const PUBLIC_KEY_LEN: usize = x_wing::ENCAPSULATION_KEY_SIZE;
pub const KEM_CIPHERTEXT_LEN: usize = x_wing::CIPHERTEXT_SIZE;

pub type Key = [u8; KEY_LEN];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SealError {
    #[error("payload algorithm {0} is not supported")]
    Algorithm(String),
    #[error("no key {0}")]
    MissingKey(String),
    #[error("payload is malformed")]
    Malformed,
    #[error("payload failed authentication")]
    Auth,
    #[error("random number generator failed")]
    Rng,
}

pub fn random<const N: usize>() -> Result<[u8; N], SealError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| SealError::Rng)?;
    Ok(b)
}

pub fn b64(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

pub fn unb64(s: &str) -> Result<Vec<u8>, SealError> {
    B64.decode(s).map_err(|_| SealError::Malformed)
}

/// Short, human-comparable fingerprint of a public key.
pub fn fingerprint(public_key: &[u8]) -> String {
    let h = Sha256::digest(public_key);
    h[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Associated data for each kind of sealed payload. Must match seal.ts.
pub mod aad {
    pub fn event(session_id: &str, seq: u64, kind: &str) -> Vec<u8> {
        format!("pi-seal/v1/event\0{session_id}\0{seq}\0{kind}").into_bytes()
    }
    pub fn request(host_id: &str, req_id: &str) -> Vec<u8> {
        format!("pi-seal/v1/request\0{host_id}\0{req_id}").into_bytes()
    }
    pub fn response(host_id: &str, req_id: &str) -> Vec<u8> {
        format!("pi-seal/v1/response\0{host_id}\0{req_id}").into_bytes()
    }
    pub fn host_event(host_id: &str) -> Vec<u8> {
        format!("pi-seal/v1/host_event\0{host_id}").into_bytes()
    }
    pub fn wrap(kid: &str, device_id: &str) -> Vec<u8> {
        format!("pi-seal/v1/wrap\0{kid}\0{device_id}").into_bytes()
    }
}

/// AES-256-GCM. Returns `nonce || ciphertext`.
pub fn seal_bytes(key: &Key, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, SealError> {
    let cipher = Aes256Gcm::new(key.into());
    let nonce: [u8; NONCE_LEN] = random()?;
    let ct = cipher
        .encrypt(
            &Nonce::from(nonce),
            AeadPayload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| SealError::Auth)?;
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn open_bytes(key: &Key, data: &[u8], aad: &[u8]) -> Result<Vec<u8>, SealError> {
    if data.len() < NONCE_LEN + 16 {
        return Err(SealError::Malformed);
    }
    let (nonce, ct) = data.split_at(NONCE_LEN);
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| SealError::Malformed)?;
    Aes256Gcm::new(key.into())
        .decrypt(&Nonce::from(nonce), AeadPayload { msg: ct, aad })
        .map_err(|_| SealError::Auth)
}

/// Seal JSON into a [`Payload`] under key `kid`.
pub fn seal_json(
    key: &Key,
    kid: &str,
    value: &serde_json::Value,
    aad: &[u8],
) -> Result<Payload, SealError> {
    let bytes = serde_json::to_vec(value).map_err(|_| SealError::Malformed)?;
    Ok(Payload {
        alg: alg::AES256GCM_V1.into(),
        kid: Some(kid.into()),
        data: serde_json::Value::String(b64(&seal_bytes(key, &bytes, aad)?)),
    })
}

/// Open a [`Payload`]. `key_for` looks up a key by id.
pub fn open_json(
    payload: &Payload,
    aad: &[u8],
    key_for: impl FnOnce(&str) -> Option<Key>,
) -> Result<serde_json::Value, SealError> {
    if payload.alg != alg::AES256GCM_V1 {
        return Err(SealError::Algorithm(payload.alg.clone()));
    }
    let kid = payload.kid.as_deref().ok_or(SealError::Malformed)?;
    let key = key_for(kid).ok_or_else(|| SealError::MissingKey(kid.into()))?;
    let data = payload.data.as_str().ok_or(SealError::Malformed)?;
    let bytes = open_bytes(&key, &unb64(data)?, aad)?;
    serde_json::from_slice(&bytes).map_err(|_| SealError::Malformed)
}

/// A client device's X-Wing key pair, kept as its 32-byte seed.
pub struct DeviceKey {
    seed: [u8; 32],
    dk: DecapsulationKey,
}

impl DeviceKey {
    pub fn generate() -> Result<Self, SealError> {
        Ok(Self::from_seed(random()?))
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            seed,
            dk: DecapsulationKey::from(seed),
        }
    }

    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn public_key(&self) -> Vec<u8> {
        use x_wing::Decapsulator;
        self.dk.encapsulation_key().to_bytes().to_vec()
    }

    /// Open a key envelope addressed to this device.
    pub fn unwrap_key(
        &self,
        kid: &str,
        device_id: &str,
        enc: &[u8],
        wrapped: &[u8],
    ) -> Result<Key, SealError> {
        let ct = x_wing::Ciphertext::try_from(enc).map_err(|_| SealError::Malformed)?;
        let ss = self.dk.decapsulate(&ct);
        let wk = wrap_key_from_secret(ss.as_slice());
        let key = open_bytes(&wk, wrapped, &aad::wrap(kid, device_id))?;
        key.try_into().map_err(|_| SealError::Malformed)
    }
}

fn wrap_key_from_secret(ss: &[u8]) -> Key {
    let mut out = [0u8; KEY_LEN];
    Hkdf::<Sha256>::new(None, ss)
        .expand(b"pi-seal/v1/wrap", &mut out)
        .expect("32 bytes is a valid HKDF output");
    out
}

/// Wrap `key` for the device with `public_key`. Returns `(enc, wrapped)`.
pub fn wrap_key(
    public_key: &[u8],
    kid: &str,
    device_id: &str,
    key: &Key,
) -> Result<(Vec<u8>, Vec<u8>), SealError> {
    let ek = EncapsulationKey::try_from(public_key).map_err(|_| SealError::Malformed)?;
    let randomness: [u8; 64] = random()?;
    let (ct, ss) = ek.encapsulate_deterministic(&randomness.into());
    let wk = wrap_key_from_secret(ss.as_slice());
    let wrapped = seal_bytes(&wk, key, &aad::wrap(kid, device_id))?;
    Ok((ct.to_vec(), wrapped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn seal_open_round_trip() {
        let key: Key = random().unwrap();
        let aad = aad::event("s1", 7, "delta");
        let p = seal_json(&key, "sk_1", &json!({"a": 1}), &aad).unwrap();
        assert_eq!(p.alg, alg::AES256GCM_V1);
        let v = open_json(&p, &aad, |k| (k == "sk_1").then_some(key)).unwrap();
        assert_eq!(v, json!({"a": 1}));
        // Moving the frame to another seq fails.
        let err = open_json(&p, &aad::event("s1", 8, "delta"), |_| Some(key)).unwrap_err();
        assert_eq!(err, SealError::Auth);
        assert!(matches!(
            open_json(&p, &aad, |_| None),
            Err(SealError::MissingKey(_))
        ));
    }

    #[test]
    fn wrap_unwrap() {
        let dev = DeviceKey::generate().unwrap();
        let key: Key = random().unwrap();
        let (enc, wrapped) = wrap_key(&dev.public_key(), "hk_1", "c1", &key).unwrap();
        assert_eq!(enc.len(), KEM_CIPHERTEXT_LEN);
        assert_eq!(dev.unwrap_key("hk_1", "c1", &enc, &wrapped).unwrap(), key);
        // Bound to the device id.
        assert!(dev.unwrap_key("hk_1", "c2", &enc, &wrapped).is_err());
        let other = DeviceKey::generate().unwrap();
        assert!(other.unwrap_key("hk_1", "c1", &enc, &wrapped).is_err());
        assert_eq!(
            DeviceKey::from_seed(*dev.seed()).public_key(),
            dev.public_key()
        );
    }
}
