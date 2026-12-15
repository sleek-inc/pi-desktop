//! Client side of Pi Desktop, shared by `pdctl` and the desktop app.
//!
//! * [`Identity`]: this device's id, relay secret and X-Wing key, plus the
//!   hosts it paired with, in one JSON file.
//! * [`Conn`]: one WebSocket to the relay. Pairs with hosts, seals requests
//!   with the host key, opens responses, host updates and session events.

pub mod live;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use pi_protocol::app::{AppRequest, AppResult, HostUpdate, ProjectInfo, SessionSummary};
use pi_protocol::{
    ErrorCode, Event, Frame, Hello, HostInfo, KeyEnvelope, PROTOCOL_VERSION, PairRequest, Payload,
    Request, Role,
};
use pi_seal::{DeviceKey, Key, aad, b64, open_json, pairing, seal_json, unb64};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

/// Pick the TLS crypto provider. Dependencies enable more than one, and rustls
/// panics on the first `wss://` connection rather than choose between them.
fn init_tls() {
    // An error means one is installed already, which is just as good.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedHost {
    pub relay: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub paired_at: u64,
}

#[derive(Serialize, Deserialize)]
struct IdentityFile {
    device_id: String,
    device_secret: String,
    /// Base64 X-Wing seed.
    key_seed: String,
    name: String,
    #[serde(default)]
    hosts: BTreeMap<String, PairedHost>,
}

/// This device. The file holds secrets: it's written with mode 0600.
pub struct Identity {
    path: PathBuf,
    file: IdentityFile,
    key: DeviceKey,
}

impl Identity {
    pub fn load_or_create(path: impl AsRef<Path>, name: &str) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Ok(text) = std::fs::read_to_string(&path) {
            let file: IdentityFile = serde_json::from_str(&text)
                .with_context(|| format!("reading {}", path.display()))?;
            let seed: [u8; 32] = unb64(&file.key_seed)?
                .try_into()
                .map_err(|_| anyhow!("bad key seed in {}", path.display()))?;
            return Ok(Self {
                key: DeviceKey::from_seed(seed),
                path,
                file,
            });
        }
        let key = DeviceKey::generate()?;
        let secret: [u8; 32] = pi_seal::random()?;
        let file = IdentityFile {
            device_id: format!("c_{}", uuid::Uuid::new_v4().simple()),
            device_secret: b64(&secret),
            key_seed: b64(key.seed()),
            name: name.into(),
            hosts: BTreeMap::new(),
        };
        let id = Self { path, file, key };
        id.save()?;
        Ok(id)
    }

    pub fn save(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("tmp");
        let text = serde_json::to_string_pretty(&self.file)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(text.as_bytes())?;
        }
        #[cfg(not(unix))]
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn device_id(&self) -> &str {
        &self.file.device_id
    }

    pub fn name(&self) -> &str {
        &self.file.name
    }

    pub fn hosts(&self) -> &BTreeMap<String, PairedHost> {
        &self.file.hosts
    }

    pub fn fingerprint(&self) -> String {
        pi_seal::fingerprint(&self.key.public_key())
    }
}

/// Keys this device received from each host.
#[derive(Default)]
struct KeyRing {
    /// host id -> kid -> key
    keys: HashMap<String, HashMap<String, Key>>,
}

impl KeyRing {
    fn host_key(&self, host: &str) -> Option<(String, Key)> {
        self.keys
            .get(host)?
            .iter()
            .find(|(k, _)| k.starts_with("hk_"))
            .map(|(k, v)| (k.clone(), *v))
    }

    fn get(&self, host: &str, kid: &str) -> Option<Key> {
        self.keys.get(host)?.get(kid).copied()
    }
}

/// A session event with its payload opened.
#[derive(Debug, Clone)]
pub struct OpenedEvent {
    pub session_id: String,
    pub seq: u64,
    pub kind: pi_protocol::EventKind,
    pub ts: u64,
    pub record: Value,
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// One connection to the relay.
pub struct Conn {
    ws: Ws,
    pub identity: Identity,
    relay: String,
    backlog: VecDeque<Frame>,
    pub hosts: Vec<HostInfo>,
    keys: KeyRing,
    next_id: u64,
}

impl Conn {
    pub async fn open(relay: &str, token: Option<String>, identity: Identity) -> Result<Self> {
        init_tls();
        let (ws, _) = connect_async(relay)
            .await
            .with_context(|| format!("connecting to {relay}"))?;
        let mut c = Conn {
            ws,
            relay: relay.into(),
            backlog: VecDeque::new(),
            hosts: vec![],
            keys: KeyRing::default(),
            next_id: 1,
            identity,
        };
        c.send(&Frame::Hello(Hello {
            role: Role::Client,
            device_id: c.identity.device_id().into(),
            name: Some(c.identity.name().into()),
            protocol: PROTOCOL_VERSION,
            token,
            device_secret: Some(c.identity.file.device_secret.clone()),
        }))
        .await?;
        match c.read().await? {
            Frame::Welcome(_) => {}
            Frame::Error { message, .. } => bail!("relay: {message}"),
            f => bail!("unexpected first frame: {f:?}"),
        }
        // The host list follows the welcome.
        loop {
            match c.read().await? {
                Frame::HostList { .. } => break,
                f => c.backlog.push_back(f),
            }
        }
        Ok(c)
    }

    pub async fn send(&mut self, f: &Frame) -> Result<()> {
        self.ws.send(Message::Text(f.to_json().into())).await?;
        Ok(())
    }

    /// Read one frame from the socket, absorbing host lists and key envelopes.
    async fn read(&mut self) -> Result<Frame> {
        loop {
            let frame = match self.ws.next().await {
                Some(Ok(Message::Text(t))) => Frame::from_json(&t)?,
                Some(Ok(Message::Close(_))) | None => bail!("relay closed the connection"),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e.into()),
            };
            match &frame {
                Frame::HostList { hosts } => self.hosts = hosts.clone(),
                Frame::Envelopes { host_id, envelopes } => self.absorb(host_id, envelopes),
                _ => {}
            }
            return Ok(frame);
        }
    }

    fn absorb(&mut self, host_id: &str, envelopes: &[KeyEnvelope]) {
        let me = self.identity.device_id().to_string();
        for e in envelopes.iter().filter(|e| e.device_id == me) {
            let (Ok(enc), Ok(wrapped)) = (unb64(&e.enc), unb64(&e.wrapped)) else {
                continue;
            };
            if let Ok(key) = self.identity.key.unwrap_key(&e.kid, &me, &enc, &wrapped) {
                self.keys
                    .keys
                    .entry(host_id.into())
                    .or_default()
                    .insert(e.kid.clone(), key);
            }
        }
    }

    /// Frames read while waiting for something else, in order.
    pub fn take_backlog(&mut self) -> Vec<Frame> {
        self.backlog.drain(..).collect()
    }

    /// Next frame: backlog first, then the socket.
    pub async fn next(&mut self) -> Result<Frame> {
        if let Some(f) = self.backlog.pop_front() {
            return Ok(f);
        }
        self.read().await
    }

    pub fn pick_host(&self, want: Option<&str>) -> Result<String> {
        if let Some(w) = want {
            return self
                .hosts
                .iter()
                .find(|h| h.host_id == w || h.name.as_deref() == Some(w))
                .map(|h| h.host_id.clone())
                .ok_or_else(|| anyhow!("not paired with a host {w}"));
        }
        let online: Vec<_> = self.hosts.iter().filter(|h| h.online).collect();
        match online.as_slice() {
            [one] => Ok(one.host_id.clone()),
            [] if self.hosts.is_empty() => {
                bail!("not paired with any host yet: run `pdctl pair <code>`")
            }
            [] => bail!("none of your hosts is online"),
            _ => bail!("several hosts are online; pick one with --host"),
        }
    }

    /// Pair with the host showing `code`. Returns the host id.
    pub async fn pair(&mut self, code: &str) -> Result<String> {
        let code = pairing::normalize(code)
            .ok_or_else(|| anyhow!("a pairing code has 16 letters and digits"))?;
        let ck = pairing::code_key(&code);
        let pk = self.identity.key.public_key();
        let me = self.identity.device_id().to_string();
        self.send(&Frame::PairRequest(PairRequest {
            pairing_id: pairing::pairing_id(&code).into(),
            from: None,
            name: self.identity.name().into(),
            public_key: b64(&pk),
            mac: pairing::client_mac(&ck, &me, &pk),
        }))
        .await?;
        let result = loop {
            match self.read().await? {
                Frame::PairResult(r) => break r,
                Frame::Error { message, .. } => bail!("{message}"),
                f => self.backlog.push_back(f),
            }
        };
        if !result.accepted {
            bail!(
                "the host refused: {}",
                result.error.unwrap_or_else(|| "no reason given".into())
            );
        }
        let host_id = result
            .host_id
            .ok_or_else(|| anyhow!("relay sent no host id"))?;
        let mac = result.mac.unwrap_or_default();
        if !pairing::verify_host_mac(&ck, &host_id, &me, &pk, &mac) {
            bail!(
                "the host's proof didn't match the code: the relay may be tampering. Not paired."
            );
        }
        let name = self
            .hosts
            .iter()
            .find(|h| h.host_id == host_id)
            .and_then(|h| h.name.clone());
        self.identity.file.hosts.insert(
            host_id.clone(),
            PairedHost {
                relay: self.relay.clone(),
                name,
                paired_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            },
        );
        self.identity.save()?;
        Ok(host_id)
    }

    async fn ensure_host_key(&mut self, host: &str) -> Result<(String, Key)> {
        if let Some(k) = self.keys.host_key(host) {
            return Ok(k);
        }
        self.send(&Frame::GetEnvelopes {
            host_id: host.into(),
        })
        .await?;
        loop {
            match self.read().await? {
                Frame::Envelopes { host_id, .. } if host_id == host => break,
                Frame::Error {
                    message,
                    code: ErrorCode::Forbidden,
                    ..
                } => bail!("{message}"),
                f => self.backlog.push_back(f),
            }
        }
        self.keys
            .host_key(host)
            .ok_or_else(|| anyhow!("the host hasn't shared its keys with this device yet"))
    }

    /// Send an app request to a host and wait for its result.
    pub async fn call(&mut self, host: &str, req: &AppRequest) -> Result<Value> {
        let (kid, key) = self.ensure_host_key(host).await?;
        let req_id = format!("r{}", self.next_id);
        self.next_id += 1;
        let body = seal_json(
            &key,
            &kid,
            &serde_json::to_value(req)?,
            &aad::request(host, &req_id),
        )?;
        self.send(&Frame::Request(Request {
            host_id: host.into(),
            req_id: req_id.clone(),
            from: None,
            body,
        }))
        .await?;
        loop {
            match self.read().await? {
                Frame::Response(r) if r.req_id == req_id => {
                    let v = self.open_response(host, &req_id, &r.body)?;
                    let res: AppResult = serde_json::from_value(v)?;
                    return if res.ok {
                        Ok(res.data.unwrap_or(Value::Null))
                    } else {
                        Err(anyhow!(
                            res.error.unwrap_or_else(|| "request failed".into())
                        ))
                    };
                }
                Frame::Error {
                    req_id: Some(id),
                    message,
                    ..
                } if id == req_id => bail!("{message}"),
                f => self.backlog.push_back(f),
            }
        }
    }

    fn open_response(&self, host: &str, req_id: &str, body: &Payload) -> Result<Value> {
        if body.is_plain() {
            // Only errors from a host that couldn't open the request.
            return Ok(body.data.clone());
        }
        Ok(open_json(body, &aad::response(host, req_id), |kid| {
            self.keys.get(host, kid)
        })?)
    }

    pub async fn call_as<T: serde::de::DeserializeOwned>(
        &mut self,
        host: &str,
        req: &AppRequest,
    ) -> Result<T> {
        Ok(serde_json::from_value(self.call(host, req).await?)?)
    }

    /// Open a session event. Fetches keys once if the session is new to us.
    pub async fn open_event(&mut self, ev: &Event) -> Result<OpenedEvent> {
        let host = ev
            .host_id
            .clone()
            .ok_or_else(|| anyhow!("event without host"))?;
        let kid = ev.body.kid.clone().unwrap_or_default();
        if !ev.body.is_plain() && self.keys.get(&host, &kid).is_none() {
            self.send(&Frame::GetEnvelopes {
                host_id: host.clone(),
            })
            .await?;
            loop {
                match self.read().await? {
                    Frame::Envelopes { host_id, .. } if host_id == host => break,
                    f => self.backlog.push_back(f),
                }
            }
        }
        let kind = serde_json::to_value(ev.kind)?
            .as_str()
            .unwrap_or("other")
            .to_string();
        let record = if ev.body.is_plain() {
            ev.body.data.clone()
        } else {
            open_json(&ev.body, &aad::event(&ev.session_id, ev.seq, &kind), |k| {
                self.keys.get(&host, k)
            })?
        };
        Ok(OpenedEvent {
            session_id: ev.session_id.clone(),
            seq: ev.seq,
            kind: ev.kind,
            ts: ev.ts,
            record,
        })
    }

    /// Open a host-wide update.
    pub fn open_host_update(&self, host: &str, body: &Payload) -> Result<HostUpdate> {
        let v = open_json(body, &aad::host_event(host), |k| self.keys.get(host, k))?;
        Ok(serde_json::from_value(v)?)
    }

    pub async fn project_id(&mut self, host: &str, want: &str) -> Result<String> {
        let projects: Vec<ProjectInfo> = self.call_as(host, &AppRequest::ListProjects).await?;
        projects
            .iter()
            .find(|p| p.id == want || p.name == want)
            .map(|p| p.id.clone())
            .ok_or_else(|| anyhow!("no project {want}"))
    }

    /// Resolve a session by id or unique id prefix across all projects.
    pub async fn find_session(&mut self, host: &str, want: &str) -> Result<SessionSummary> {
        let projects: Vec<ProjectInfo> = self.call_as(host, &AppRequest::ListProjects).await?;
        let mut found = vec![];
        for p in projects {
            let list: Vec<SessionSummary> = self
                .call_as(host, &AppRequest::ListSessions { project_id: p.id })
                .await?;
            found.extend(list.into_iter().filter(|s| s.id.starts_with(want)));
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => bail!("no session {want}"),
            n => bail!("{n} sessions start with {want}; give more of the id"),
        }
    }

    /// Subscribe from `after` and wait until the relay finished replaying,
    /// leaving replayed events in the backlog.
    pub async fn subscribe(&mut self, session_id: &str, after: u64) -> Result<()> {
        self.send(&Frame::Subscribe {
            session_id: session_id.into(),
            after_seq: after,
        })
        .await?;
        loop {
            match self.read().await? {
                Frame::Replayed { session_id: s, .. } if s == session_id => return Ok(()),
                Frame::Error {
                    message,
                    code: ErrorCode::Forbidden,
                    ..
                } => bail!("{message}"),
                f => self.backlog.push_back(f),
            }
        }
    }
}

/// Default identity file for a client program: `$XDG_CONFIG_HOME/pi-desktop/<program>.json`.
pub fn default_identity_path(program: &str) -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("pi-desktop").join(format!("{program}.json"))
}

#[cfg(test)]
mod tests {
    /// Without one, every `wss://` connection panics.
    #[test]
    fn tls_has_one_provider() {
        super::init_tls();
        super::init_tls();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}
