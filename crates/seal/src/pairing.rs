//! Pairing a client with a host, with key commitment.
//!
//! The host shows a 16-character code such as `K7P2-9XQM-4TWD-HC3A`. Its first
//! six characters are the pairing id the relay routes by; the whole code is a
//! secret the relay never sees. Both ends derive a key from the code with
//! scrypt and MAC what they send:
//!
//! * the client MACs its device id and public key,
//! * the host MACs its host id plus the client's id and key it received.
//!
//! A relay that swaps the client's key or points the client at another host
//! can't produce a valid MAC without the code, and the scrypt cost plus the
//! pairing's ten-minute lifetime keep it from guessing the code.

use crate::{SealError, b64};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// Crockford base32, no I, L, O, U.
pub const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
pub const CODE_LEN: usize = 16;
pub const ID_LEN: usize = 6;
/// scrypt cost: N = 2^15, r = 8, p = 1.
pub const SCRYPT_LOG_N: u8 = 15;

/// Uppercase, drop separators, and map look-alike letters. `None` if the
/// result isn't a full code.
pub fn normalize(code: &str) -> Option<String> {
    let mut out = String::with_capacity(CODE_LEN);
    for c in code.chars() {
        let c = match c.to_ascii_uppercase() {
            '-' | ' ' => continue,
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        if !ALPHABET.contains(&(c as u8)) {
            return None;
        }
        out.push(c);
    }
    (out.len() == CODE_LEN).then_some(out)
}

/// `XXXX-XXXX-XXXX-XXXX`.
pub fn format(code: &str) -> String {
    code.as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect::<Vec<_>>()
        .join("-")
}

pub fn generate_code() -> Result<String, SealError> {
    let bytes: [u8; CODE_LEN] = crate::random()?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[(b & 31) as usize] as char)
        .collect())
}

/// The part of a normalized code the relay may see.
pub fn pairing_id(code: &str) -> &str {
    &code[..ID_LEN]
}

/// Key derived from a normalized code.
pub fn code_key(code: &str) -> [u8; 32] {
    let params = scrypt::Params::new(SCRYPT_LOG_N, 8, 1).expect("valid scrypt params");
    let salt = format!("pi-pair/v1\0{}", pairing_id(code));
    let mut out = [0u8; 32];
    scrypt::scrypt(code.as_bytes(), salt.as_bytes(), &params, &mut out).expect("32-byte output");
    out
}

fn mac(key: &[u8; 32], msg: &str) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("any key length");
    m.update(msg.as_bytes());
    m.finalize().into_bytes().to_vec()
}

fn client_msg(client_id: &str, public_key: &[u8]) -> String {
    format!("pi-pair/v1/client\0{client_id}\0{}", b64(public_key))
}

fn host_msg(host_id: &str, client_id: &str, public_key: &[u8]) -> String {
    format!(
        "pi-pair/v1/host\0{host_id}\0{client_id}\0{}",
        b64(public_key)
    )
}

pub fn client_mac(key: &[u8; 32], client_id: &str, public_key: &[u8]) -> String {
    b64(&mac(key, &client_msg(client_id, public_key)))
}

pub fn host_mac(key: &[u8; 32], host_id: &str, client_id: &str, public_key: &[u8]) -> String {
    b64(&mac(key, &host_msg(host_id, client_id, public_key)))
}

/// Constant-time check of the host's MAC.
pub fn verify_host_mac(
    key: &[u8; 32],
    host_id: &str,
    client_id: &str,
    public_key: &[u8],
    mac_b64: &str,
) -> bool {
    let Ok(given) = crate::unb64(mac_b64) else {
        return false;
    };
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("any key length");
    m.update(host_msg(host_id, client_id, public_key).as_bytes());
    m.verify_slice(&given).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        let c = generate_code().unwrap();
        assert_eq!(c.len(), CODE_LEN);
        let f = format(&c);
        assert_eq!(normalize(&f).unwrap(), c);
        assert_eq!(
            normalize("ilo0-0000-0000-0000").unwrap(),
            "1100000000000000"
        );
        assert!(normalize("short").is_none());
        assert!(normalize("UUUU-0000-0000-0000").is_none());
    }

    #[test]
    fn macs() {
        let code = normalize("K7P2-9XQM-4TWD-HC3A").unwrap();
        let k = code_key(&code);
        let pk = b"pk";
        let m = host_mac(&k, "h1", "c1", pk);
        assert!(verify_host_mac(&k, "h1", "c1", pk, &m));
        assert!(!verify_host_mac(&k, "h2", "c1", pk, &m));
        assert!(!verify_host_mac(&k, "h1", "c1", b"other", &m));
    }
}
