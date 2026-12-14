//! Wire protocol between a `pi --rc` host, the relay, and clients.
//!
//! Two layers:
//!
//! * [`Frame`] is the envelope the relay reads. It carries routing data only:
//!   device, host and session ids, sequence numbers and a coarse event kind.
//! * [`Payload`] is the body. In M0 it is `plain` JSON; from M1 it is sealed
//!   and only the host and the user's devices can open it. The relay never
//!   looks inside a payload.
//!
//! The [`app`] module defines what goes inside payloads.
//!
//! TypeScript bindings for the pi-rc extension are generated with
//! `cargo test -p pi-protocol export_bindings` into `packages/pi-rc/src/protocol/`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use ts_rs::TS;

pub mod app;

/// Bumped on any breaking change to [`Frame`].
pub const PROTOCOL_VERSION: u32 = 2;

/// Payload algorithm ids.
pub mod alg {
    /// Unsealed JSON in `data`. Only for local development relays.
    pub const PLAIN: &str = "plain";
    /// AES-256-GCM with a per-session key; `data` is base64 of nonce || ciphertext.
    pub const AES256GCM_V1: &str = "a256gcm-v1";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Role {
    Host,
    Client,
}

/// An opaque body. The relay stores and forwards it untouched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Payload {
    /// Algorithm id, see [`alg`].
    pub alg: String,
    /// Key id for sealed payloads (a session key or a host key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub kid: Option<String>,
    /// JSON for `plain`, a base64 string otherwise.
    pub data: serde_json::Value,
}

impl Payload {
    pub fn plain(data: serde_json::Value) -> Self {
        Self {
            alg: alg::PLAIN.into(),
            kid: None,
            data,
        }
    }

    pub fn is_plain(&self) -> bool {
        self.alg == alg::PLAIN
    }
}

/// Coarse kind of a session event. Visible to the relay, so it can drive
/// notifications without reading the payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum EventKind {
    /// Streaming text or thinking delta.
    Delta,
    /// A message started or ended.
    Message,
    /// Tool execution start, update or end.
    Tool,
    /// The agent will not continue on its own (`agent_settled`).
    Settled,
    /// Session lifecycle owned by the supervisor (spawned, exited, ...).
    State,
    /// An extension asks the user something.
    Ui,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Hello {
    pub role: Role,
    /// Stable id of this device (host or client).
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    pub protocol: u32,
    /// Bearer token for the relay, when it requires one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub token: Option<String>,
    /// Base64 of 32 random bytes the device keeps. The relay remembers a hash
    /// the first time it sees a device id and refuses later connections that
    /// don't present the same secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub device_secret: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Welcome {
    pub device_id: String,
    pub relay_version: String,
    /// Hosts only: the highest stored seq of each of this host's sessions, so
    /// a restarted host continues numbering where the log ends.
    #[serde(default)]
    #[ts(type = "Record<string, number>")]
    pub session_heads: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostInfo {
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    pub online: bool,
}

/// A client's request to a host. The relay fills in `from`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Request {
    pub host_id: String,
    pub req_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub from: Option<String>,
    pub body: Payload,
}

/// A host's answer to one [`Request`], routed back to the requesting device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Response {
    pub to: String,
    pub req_id: String,
    pub body: Payload,
}

/// One entry of a session's ordered log. The host assigns `seq`, starting at 1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Event {
    /// Filled in by the relay from the sending connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host_id: Option<String>,
    pub session_id: String,
    #[ts(type = "number")]
    pub seq: u64,
    pub kind: EventKind,
    /// Milliseconds since the Unix epoch, set by the host.
    #[ts(type = "number")]
    pub ts: u64,
    pub body: Payload,
}

/// Host-wide news that is not part of a session log (projects or session
/// list changed). Fanned out to every client, not stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host_id: Option<String>,
    pub body: Payload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum Frame {
    /// First frame on every connection.
    Hello(Hello),
    /// Relay's answer to `hello`.
    Welcome(Welcome),
    /// Relay to client: known hosts. Sent after `welcome` and on any change.
    HostList {
        hosts: Vec<HostInfo>,
    },
    Request(Request),
    Response(Response),
    Event(Event),
    HostEvent(HostEvent),
    /// Client to relay: send stored events after `after_seq`, then live ones.
    Subscribe {
        session_id: String,
        #[serde(default)]
        #[ts(type = "number")]
        after_seq: u64,
    },
    Unsubscribe {
        session_id: String,
    },
    /// Relay to client: replay for a subscription is complete.
    Replayed {
        session_id: String,
        #[ts(type = "number")]
        head_seq: u64,
    },
    /// Host to relay: open a pairing under this id for ten minutes.
    PairOffer {
        pairing_id: String,
    },
    /// Relay to host: the pairing is open.
    PairOpen {
        pairing_id: String,
        #[ts(type = "number")]
        expires_in_secs: u64,
    },
    /// Client to relay to host: join the pairing. The relay fills in `from`.
    PairRequest(PairRequest),
    /// Host to relay to client. On `accepted` the relay links the two devices.
    PairResult(PairResult),
    /// Host to relay: store key envelopes; the relay passes them on to the
    /// devices they're for.
    PutEnvelopes {
        envelopes: Vec<KeyEnvelope>,
    },
    /// Client to relay: send me my envelopes from this host.
    GetEnvelopes {
        host_id: String,
    },
    /// Relay to client.
    Envelopes {
        host_id: String,
        envelopes: Vec<KeyEnvelope>,
    },
    /// Host to relay: forget a paired client.
    Unlink {
        device_id: String,
    },
    Error {
        code: ErrorCode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        req_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PairRequest {
    pub pairing_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub from: Option<String>,
    /// Client device name, shown on the host.
    pub name: String,
    /// Base64 X-Wing public key of the client.
    pub public_key: String,
    /// Base64 HMAC proving the client knows the code.
    pub mac: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PairResult {
    pub to: String,
    /// Filled in by the relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host_id: Option<String>,
    pub accepted: bool,
    /// Base64 HMAC proving the host knows the code and saw the client's key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
}

/// A host key or session key, wrapped for one device. Opaque to the relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct KeyEnvelope {
    pub kid: String,
    pub device_id: String,
    /// Base64 X-Wing ciphertext.
    pub enc: String,
    /// Base64 AES-256-GCM of the key.
    pub wrapped: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ErrorCode {
    BadFrame,
    Unauthorized,
    HostOffline,
    NotFound,
    Forbidden,
    Internal,
}

impl Frame {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("frames always serialize")
    }

    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }

    pub fn error(code: ErrorCode, message: impl Into<String>, req_id: Option<String>) -> Self {
        Frame::Error {
            code,
            message: message.into(),
            req_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frame_round_trip() {
        let f = Frame::Event(Event {
            host_id: None,
            session_id: "s1".into(),
            seq: 3,
            kind: EventKind::Delta,
            ts: 1,
            body: Payload::plain(json!({"type": "message_update"})),
        });
        let s = f.to_json();
        assert!(s.contains(r#""type":"event""#));
        assert!(!s.contains("host_id"));
        assert_eq!(Frame::from_json(&s).unwrap(), f);
    }

    #[test]
    fn subscribe_defaults_after_seq() {
        let f = Frame::from_json(r#"{"type":"subscribe","session_id":"x"}"#).unwrap();
        assert_eq!(
            f,
            Frame::Subscribe {
                session_id: "x".into(),
                after_seq: 0
            }
        );
    }
}
