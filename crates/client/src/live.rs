//! A long-lived client for UIs: one task owns the relay connection,
//! reconnects with backoff, keeps subscriptions alive across reconnects, and
//! reports everything as [`Update`]s. Callers talk to it through a [`Handle`].
//!
//! The task runs on tokio; the channels work from any executor, so a GPUI app
//! can await updates on its own foreground executor.

use crate::{Identity, OpenedEvent, PairedHost};
use anyhow::{Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use pi_protocol::app::{AppRequest, AppResult, HostUpdate};
use pi_protocol::{
    ErrorCode, Event, Frame, Hello, HostInfo, KeyEnvelope, PROTOCOL_VERSION, PairRequest, Payload,
    Request, Role,
};
use pi_seal::{Key, aad, b64, open_json, pairing, seal_json, unb64};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// How long a request may wait for keys or an answer.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    Offline(String),
}

#[derive(Debug, Clone)]
pub enum Update {
    Connection(ConnState),
    Hosts(Vec<HostInfo>),
    HostUpdate {
        host_id: String,
        update: HostUpdate,
    },
    Event {
        host_id: String,
        event: OpenedEvent,
    },
    /// Replay for a subscription finished; live events follow.
    Replayed {
        session_id: String,
        head_seq: u64,
    },
    /// Something went wrong that no caller is waiting for.
    Error(String),
}

enum Command {
    Pair {
        code: String,
        reply: oneshot::Sender<Result<String>>,
    },
    Call {
        host: String,
        req: AppRequest,
        reply: oneshot::Sender<Result<Value>>,
    },
    Subscribe {
        session_id: String,
        after: u64,
    },
    Unsubscribe {
        session_id: String,
    },
}

/// Cheap to clone; every method sends a command to the client task.
#[derive(Clone)]
pub struct Handle {
    tx: mpsc::UnboundedSender<Command>,
}

impl Handle {
    pub async fn pair(&self, code: &str) -> Result<String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Command::Pair {
                code: code.into(),
                reply,
            })
            .map_err(|_| anyhow!("client stopped"))?;
        rx.await.map_err(|_| anyhow!("client stopped"))?
    }

    pub async fn call(&self, host: &str, req: AppRequest) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Command::Call {
                host: host.into(),
                req,
                reply,
            })
            .map_err(|_| anyhow!("client stopped"))?;
        rx.await.map_err(|_| anyhow!("client stopped"))?
    }

    pub async fn call_as<T: serde::de::DeserializeOwned>(
        &self,
        host: &str,
        req: AppRequest,
    ) -> Result<T> {
        Ok(serde_json::from_value(self.call(host, req).await?)?)
    }

    /// Follow a session from `after`. Survives reconnects.
    pub fn subscribe(&self, session_id: &str, after: u64) {
        let _ = self.tx.send(Command::Subscribe {
            session_id: session_id.into(),
            after,
        });
    }

    pub fn unsubscribe(&self, session_id: &str) {
        let _ = self.tx.send(Command::Unsubscribe {
            session_id: session_id.into(),
        });
    }
}

pub struct Config {
    pub relay: String,
    pub token: Option<String>,
}

/// Start the client task on `runtime`. Updates arrive on the receiver.
pub fn spawn(
    runtime: &tokio::runtime::Handle,
    config: Config,
    identity: Identity,
) -> (Handle, mpsc::UnboundedReceiver<Update>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (utx, urx) = mpsc::unbounded_channel();
    runtime.spawn(run(config, identity, rx, utx));
    (Handle { tx }, urx)
}

struct PendingCall {
    host: String,
    req_id: String,
    reply: oneshot::Sender<Result<Value>>,
    deadline: Instant,
}

struct State {
    identity: Identity,
    config: Config,
    updates: mpsc::UnboundedSender<Update>,
    /// host -> kid -> key
    keys: HashMap<String, HashMap<String, Key>>,
    /// session -> last seq delivered to the UI
    subs: HashMap<String, u64>,
    calls: HashMap<String, PendingCall>,
    /// Calls waiting for a host key.
    waiting_calls: Vec<(String, AppRequest, oneshot::Sender<Result<Value>>, Instant)>,
    /// Events waiting for keys, per host, in order.
    waiting_events: HashMap<String, VecDeque<Event>>,
    pairing: Option<(String, [u8; 32], oneshot::Sender<Result<String>>)>,
    next_id: u64,
}

impl State {
    fn emit(&self, u: Update) {
        let _ = self.updates.send(u);
    }

    fn host_key(&self, host: &str) -> Option<(String, Key)> {
        self.keys
            .get(host)?
            .iter()
            .find(|(k, _)| k.starts_with("hk_"))
            .map(|(k, v)| (k.clone(), *v))
    }

    fn absorb(&mut self, host: &str, envelopes: &[KeyEnvelope]) {
        let me = self.identity.device_id().to_string();
        for e in envelopes.iter().filter(|e| e.device_id == me) {
            let (Ok(enc), Ok(wrapped)) = (unb64(&e.enc), unb64(&e.wrapped)) else {
                continue;
            };
            if let Ok(key) = self.identity.key.unwrap_key(&e.kid, &me, &enc, &wrapped) {
                self.keys
                    .entry(host.into())
                    .or_default()
                    .insert(e.kid.clone(), key);
            }
        }
    }

    fn open_event(&self, ev: &Event) -> Result<Option<OpenedEvent>> {
        let host = ev.host_id.as_deref().unwrap_or_default();
        if !ev.body.is_plain() {
            let kid = ev.body.kid.as_deref().unwrap_or_default();
            if self.keys.get(host).and_then(|k| k.get(kid)).is_none() {
                return Ok(None);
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
                self.keys.get(host).and_then(|m| m.get(k)).copied()
            })?
        };
        Ok(Some(OpenedEvent {
            session_id: ev.session_id.clone(),
            seq: ev.seq,
            kind: ev.kind,
            ts: ev.ts,
            record,
        }))
    }

    fn open_payload(&self, host: &str, body: &Payload, aad: &[u8]) -> Result<Value> {
        if body.is_plain() {
            return Ok(body.data.clone());
        }
        Ok(open_json(body, aad, |k| {
            self.keys.get(host).and_then(|m| m.get(k)).copied()
        })?)
    }
}

async fn run(
    config: Config,
    identity: Identity,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: mpsc::UnboundedSender<Update>,
) {
    crate::init_tls();
    let mut st = State {
        identity,
        config,
        updates,
        keys: HashMap::new(),
        subs: HashMap::new(),
        calls: HashMap::new(),
        waiting_calls: vec![],
        waiting_events: HashMap::new(),
        pairing: None,
        next_id: 1,
    };
    let mut backoff = Duration::from_millis(500);
    loop {
        st.emit(Update::Connection(ConnState::Connecting));
        let err = match connect_async(&st.config.relay).await {
            Ok((ws, _)) => {
                backoff = Duration::from_millis(500);
                match session(&mut st, ws, &mut commands).await {
                    Ok(()) => return, // the handle was dropped
                    Err(e) => e.to_string(),
                }
            }
            Err(e) => e.to_string(),
        };
        // Fail what can't survive a reconnect.
        for (_, c) in st.calls.drain() {
            let _ = c.reply.send(Err(anyhow!("connection lost: {err}")));
        }
        if let Some((_, _, reply)) = st.pairing.take() {
            let _ = reply.send(Err(anyhow!("connection lost: {err}")));
        }
        st.emit(Update::Connection(ConnState::Offline(err.clone())));
        // Wait out the backoff, but keep answering commands meanwhile.
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                cmd = commands.recv() => match cmd {
                    None => return,
                    Some(Command::Call { reply, .. }) => { let _ = reply.send(Err(anyhow!("offline: {err}"))); }
                    Some(Command::Pair { reply, .. }) => { let _ = reply.send(Err(anyhow!("offline: {err}"))); }
                    Some(Command::Subscribe { session_id, after }) => { st.subs.insert(session_id, after); }
                    Some(Command::Unsubscribe { session_id }) => { st.subs.remove(&session_id); }
                }
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(15));
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, f: &Frame) -> Result<()> {
    ws.send(Message::Text(f.to_json().into())).await?;
    Ok(())
}

/// One connected period. Returns Ok when the handle is gone, Err on disconnect.
async fn session(
    st: &mut State,
    mut ws: Ws,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> Result<()> {
    send(
        &mut ws,
        &Frame::Hello(Hello {
            role: Role::Client,
            device_id: st.identity.device_id().into(),
            name: Some(st.identity.name().into()),
            protocol: PROTOCOL_VERSION,
            token: st.config.token.clone(),
            device_secret: Some(st.identity.file.device_secret.clone()),
        }),
    )
    .await?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            msg = ws.next() => {
                let frame = match msg {
                    Some(Ok(Message::Text(t))) => Frame::from_json(&t)?,
                    Some(Ok(Message::Close(_))) | None => return Err(anyhow!("relay closed the connection")),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(e.into()),
                };
                on_frame(st, &mut ws, frame).await?;
            }
            cmd = commands.recv() => {
                let Some(cmd) = cmd else { return Ok(()) };
                on_command(st, &mut ws, cmd).await?;
            }
            _ = tick.tick() => expire(st),
        }
    }
}

fn expire(st: &mut State) {
    let now = Instant::now();
    let late: Vec<String> = st
        .calls
        .iter()
        .filter(|(_, c)| c.deadline < now)
        .map(|(k, _)| k.clone())
        .collect();
    for k in late {
        if let Some(c) = st.calls.remove(&k) {
            let _ = c.reply.send(Err(anyhow!("the host didn't answer in time")));
        }
    }
    let (late, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut st.waiting_calls)
        .into_iter()
        .partition(|w| w.3 < now);
    st.waiting_calls = keep;
    for (_, _, reply, _) in late {
        let _ = reply.send(Err(anyhow!(
            "the host hasn't shared its keys with this device"
        )));
    }
}

async fn start_call(
    st: &mut State,
    ws: &mut Ws,
    host: String,
    req: AppRequest,
    reply: oneshot::Sender<Result<Value>>,
    deadline: Instant,
) -> Result<()> {
    let Some((kid, key)) = st.host_key(&host) else {
        st.waiting_calls.push((host.clone(), req, reply, deadline));
        send(ws, &Frame::GetEnvelopes { host_id: host }).await?;
        return Ok(());
    };
    let req_id = format!("r{}", st.next_id);
    st.next_id += 1;
    let body = match seal_json(
        &key,
        &kid,
        &serde_json::to_value(&req)?,
        &aad::request(&host, &req_id),
    ) {
        Ok(b) => b,
        Err(e) => {
            let _ = reply.send(Err(e.into()));
            return Ok(());
        }
    };
    send(
        ws,
        &Frame::Request(Request {
            host_id: host.clone(),
            req_id: req_id.clone(),
            from: None,
            body,
        }),
    )
    .await?;
    st.calls.insert(
        req_id.clone(),
        PendingCall {
            host,
            req_id,
            reply,
            deadline,
        },
    );
    Ok(())
}

async fn on_command(st: &mut State, ws: &mut Ws, cmd: Command) -> Result<()> {
    match cmd {
        Command::Call { host, req, reply } => {
            start_call(st, ws, host, req, reply, Instant::now() + CALL_TIMEOUT).await?;
        }
        Command::Subscribe { session_id, after } => {
            st.subs.insert(session_id.clone(), after);
            send(
                ws,
                &Frame::Subscribe {
                    session_id,
                    after_seq: after,
                },
            )
            .await?;
        }
        Command::Unsubscribe { session_id } => {
            st.subs.remove(&session_id);
            send(ws, &Frame::Unsubscribe { session_id }).await?;
        }
        Command::Pair { code, reply } => {
            let Some(code) = pairing::normalize(&code) else {
                let _ = reply.send(Err(anyhow!("a pairing code has 16 letters and digits")));
                return Ok(());
            };
            let ck = tokio::task::spawn_blocking({
                let code = code.clone();
                move || pairing::code_key(&code)
            })
            .await?;
            let pk = st.identity.key.public_key();
            let me = st.identity.device_id().to_string();
            send(
                ws,
                &Frame::PairRequest(PairRequest {
                    pairing_id: pairing::pairing_id(&code).into(),
                    from: None,
                    name: st.identity.name().into(),
                    public_key: b64(&pk),
                    mac: pairing::client_mac(&ck, &me, &pk),
                }),
            )
            .await?;
            if let Some((_, _, old)) = st.pairing.replace((code, ck, reply)) {
                let _ = old.send(Err(anyhow!("replaced by a newer pairing attempt")));
            }
        }
    }
    Ok(())
}

async fn deliver_event(st: &mut State, ws: &mut Ws, ev: Event) -> Result<()> {
    let host = ev.host_id.clone().unwrap_or_default();
    let blocked = st.waiting_events.get(&host).is_some_and(|q| !q.is_empty());
    if !blocked {
        match st.open_event(&ev) {
            Ok(Some(opened)) => {
                if let Some(last) = st.subs.get_mut(&ev.session_id) {
                    *last = (*last).max(ev.seq);
                }
                st.emit(Update::Event {
                    host_id: host,
                    event: opened,
                });
                return Ok(());
            }
            Ok(None) => {}
            Err(e) => {
                st.emit(Update::Error(format!(
                    "could not open event {} of {}: {e}",
                    ev.seq, ev.session_id
                )));
                return Ok(());
            }
        }
    }
    let q = st.waiting_events.entry(host.clone()).or_default();
    let first = q.is_empty();
    q.push_back(ev);
    if first {
        send(ws, &Frame::GetEnvelopes { host_id: host }).await?;
    }
    Ok(())
}

async fn on_frame(st: &mut State, ws: &mut Ws, frame: Frame) -> Result<()> {
    match frame {
        Frame::Welcome(_) => {
            st.emit(Update::Connection(ConnState::Connected));
            for (s, after) in st.subs.clone() {
                send(
                    ws,
                    &Frame::Subscribe {
                        session_id: s,
                        after_seq: after,
                    },
                )
                .await?;
            }
        }
        Frame::HostList { hosts } => st.emit(Update::Hosts(hosts)),
        Frame::Envelopes { host_id, envelopes } => {
            st.absorb(&host_id, &envelopes);
            // Retry what waited for keys.
            let waiting = std::mem::take(&mut st.waiting_calls);
            for (host, req, reply, deadline) in waiting {
                if host == host_id && st.host_key(&host).is_some() {
                    start_call(st, ws, host, req, reply, deadline).await?;
                } else {
                    st.waiting_calls.push((host, req, reply, deadline));
                }
            }
            if let Some(q) = st.waiting_events.remove(&host_id) {
                for ev in q {
                    match st.open_event(&ev) {
                        Ok(Some(opened)) => {
                            if let Some(last) = st.subs.get_mut(&ev.session_id) {
                                *last = (*last).max(ev.seq);
                            }
                            st.emit(Update::Event {
                                host_id: host_id.clone(),
                                event: opened,
                            });
                        }
                        _ => st.emit(Update::Error(format!(
                            "no key for session {}; it may predate this device's pairing",
                            ev.session_id
                        ))),
                    }
                }
            }
        }
        Frame::Response(r) => {
            if let Some(call) = st.calls.remove(&r.req_id) {
                let result = st
                    .open_payload(
                        &call.host,
                        &r.body,
                        &aad::response(&call.host, &call.req_id),
                    )
                    .and_then(|v| Ok(serde_json::from_value::<AppResult>(v)?))
                    .and_then(|res| {
                        if res.ok {
                            Ok(res.data.unwrap_or(Value::Null))
                        } else {
                            Err(anyhow!(
                                res.error.unwrap_or_else(|| "request failed".into())
                            ))
                        }
                    });
                let _ = call.reply.send(result);
            }
        }
        Frame::Event(ev) => deliver_event(st, ws, ev).await?,
        Frame::HostEvent(he) => {
            let host = he.host_id.unwrap_or_default();
            // Without keys yet, skip it: lists are refetched anyway.
            if let Ok(update) = st
                .open_payload(&host, &he.body, &aad::host_event(&host))
                .and_then(|v| Ok(serde_json::from_value::<HostUpdate>(v)?))
            {
                st.emit(Update::HostUpdate {
                    host_id: host,
                    update,
                });
            }
        }
        Frame::Replayed {
            session_id,
            head_seq,
        } => st.emit(Update::Replayed {
            session_id,
            head_seq,
        }),
        Frame::PairResult(r) => {
            if let Some((_, ck, reply)) = st.pairing.take() {
                let outcome = (|| {
                    if !r.accepted {
                        return Err(anyhow!(
                            "the host refused: {}",
                            r.error.unwrap_or_else(|| "no reason".into())
                        ));
                    }
                    let host = r
                        .host_id
                        .clone()
                        .ok_or_else(|| anyhow!("relay sent no host id"))?;
                    let pk = st.identity.key.public_key();
                    if !pairing::verify_host_mac(
                        &ck,
                        &host,
                        st.identity.device_id(),
                        &pk,
                        r.mac.as_deref().unwrap_or(""),
                    ) {
                        return Err(anyhow!(
                            "the host's proof didn't match the code; the relay may be tampering"
                        ));
                    }
                    st.identity.file.hosts.insert(
                        host.clone(),
                        PairedHost {
                            relay: st.config.relay.clone(),
                            name: None,
                            paired_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                        },
                    );
                    st.identity.save()?;
                    Ok(host)
                })();
                let _ = reply.send(outcome);
            }
        }
        Frame::Error {
            code,
            message,
            req_id,
        } => {
            if let Some(id) = req_id
                && let Some(call) = st.calls.remove(&id)
            {
                let _ = call.reply.send(Err(anyhow!(message)));
                return Ok(());
            }
            if st.pairing.is_some() && matches!(code, ErrorCode::NotFound | ErrorCode::HostOffline)
            {
                let (_, _, reply) = st.pairing.take().unwrap();
                let _ = reply.send(Err(anyhow!(message)));
                return Ok(());
            }
            if code == ErrorCode::Unauthorized {
                return Err(anyhow!(message));
            }
            st.emit(Update::Error(message));
        }
        _ => {}
    }
    Ok(())
}
