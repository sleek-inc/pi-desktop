//! The relay: hosts and clients hold outbound WebSockets to it. It routes
//! requests to hosts, responses back to the asking client, and appends each
//! session event to an ordered log that clients can replay by `seq`.
//!
//! The relay reads only frame envelopes. Payloads are sealed end to end, and
//! key envelopes are wrapped for devices, so the relay can't read either.
//!
//! Access: a client reaches a host only after pairing with it. Pairing runs
//! through the relay but is verified by the two ends (see `pi_seal::pairing`);
//! the relay records the resulting link and enforces it on every frame.

pub mod hosted;
pub mod mongo;
pub mod store;

use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::IntoResponse,
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use pi_protocol::{
    ErrorCode, Event, Frame, Hello, HostInfo, KeyEnvelope, PROTOCOL_VERSION, PairRequest,
    PairResult, Role, Welcome,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use store::Store;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Largest frame the relay accepts.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Events sent per store read during replay.
const REPLAY_PAGE: usize = 500;
const PING_EVERY: Duration = Duration::from_secs(20);
pub const PAIRING_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Shared secret every `hello` must carry. `None` accepts anyone, which
    /// is only safe on a loopback address. Not used on a hosted relay.
    pub token: Option<String>,
    /// Accounts, sign-in and retention for the paid hosted relay.
    pub hosted: Option<hosted::HostedConfig>,
}

type Tx = mpsc::UnboundedSender<Message>;

struct HostPeer {
    conn: u64,
    tx: Tx,
    /// How long this host's events are kept (hosted relay, by plan).
    keep_for: Option<Duration>,
}

struct ClientPeer {
    conn: u64,
    tx: Tx,
    /// The account, on a hosted relay.
    user: Option<String>,
    /// Hosts this client is paired with.
    links: HashSet<String>,
}

enum Sub {
    Live,
    /// Replay in progress: live events wait here until it ends.
    Replaying(Vec<Event>),
}

#[derive(Default)]
struct Routes {
    hosts: HashMap<String, HostPeer>,
    clients: HashMap<String, ClientPeer>,
    /// session id -> client device id -> state
    subs: HashMap<String, HashMap<String, Sub>>,
    /// client id -> (host id, pairing id) while a pair request is in flight
    pending_pairs: HashMap<String, (String, String)>,
}

impl Routes {
    fn linked(&self, client: &str, host: &str) -> bool {
        self.clients
            .get(client)
            .is_some_and(|c| c.links.contains(host))
    }
}

pub struct Relay<S: Store> {
    store: S,
    config: Config,
    routes: Mutex<Routes>,
    next_conn: std::sync::atomic::AtomicU64,
}

fn text(frame: &Frame) -> Message {
    Message::Text(frame.to_json().into())
}

fn err(code: ErrorCode, msg: impl Into<String>, req_id: Option<String>) -> Message {
    text(&Frame::error(code, msg, req_id))
}

fn valid_pairing_id(id: &str) -> bool {
    id.len() == 6
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

impl<S: Store> Relay<S> {
    pub fn new(store: S, config: Config) -> Arc<Self> {
        Arc::new(Self {
            store,
            config,
            routes: Mutex::new(Routes::default()),
            next_conn: 1.into(),
        })
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/ws", get(ws_handler::<S>))
            .route("/healthz", get(|| async { "ok" }))
            .merge(hosted::routes::<S>())
            .with_state(self)
    }

    /// The hosts a client is paired with, and whether each is online.
    async fn host_list_for(&self, client: &str) -> Vec<HostInfo> {
        let links: Vec<String> = {
            let routes = self.routes.lock().unwrap();
            routes
                .clients
                .get(client)
                .map(|c| c.links.iter().cloned().collect())
                .unwrap_or_default()
        };
        let mut out = Vec::with_capacity(links.len());
        for host_id in links {
            let name = self
                .store
                .host(&host_id)
                .await
                .ok()
                .flatten()
                .and_then(|h| h.name);
            let online = self.routes.lock().unwrap().hosts.contains_key(&host_id);
            out.push(HostInfo {
                host_id,
                name,
                online,
            });
        }
        out.sort_by(|a, b| a.host_id.cmp(&b.host_id));
        out
    }

    async fn send_host_list(&self, client: &str) {
        let hosts = self.host_list_for(client).await;
        let routes = self.routes.lock().unwrap();
        if let Some(c) = routes.clients.get(client) {
            let _ = c.tx.send(text(&Frame::HostList { hosts }));
        }
    }

    /// Tell every connected client paired with `host` about its hosts.
    async fn host_changed(&self, host: &str) {
        let clients: Vec<String> = {
            let routes = self.routes.lock().unwrap();
            routes
                .clients
                .iter()
                .filter(|(_, c)| c.links.contains(host))
                .map(|(id, _)| id.clone())
                .collect()
        };
        for c in clients {
            self.send_host_list(&c).await;
        }
    }

    /// Store a host's event and fan it out to subscribers.
    async fn on_event(&self, host_id: &str, mut ev: Event, tx: &Tx) {
        ev.host_id = Some(host_id.to_string());
        let keep_for = self
            .routes
            .lock()
            .unwrap()
            .hosts
            .get(host_id)
            .and_then(|h| h.keep_for);
        match self.store.append(host_id, &ev, keep_for).await {
            Ok(true) => {}
            Ok(false) => return, // duplicate, already delivered
            Err(e) => {
                warn!(host_id, session = %ev.session_id, "append failed: {e}");
                let _ = tx.send(err(ErrorCode::Forbidden, e.to_string(), None));
                return;
            }
        }
        let msg = text(&Frame::Event(ev.clone()));
        let mut routes = self.routes.lock().unwrap();
        let Routes { subs, clients, .. } = &mut *routes;
        if let Some(subs) = subs.get_mut(&ev.session_id) {
            for (client, sub) in subs.iter_mut() {
                let Some(p) = clients.get(client).filter(|p| p.links.contains(host_id)) else {
                    continue;
                };
                match sub {
                    Sub::Live => {
                        let _ = p.tx.send(msg.clone());
                    }
                    Sub::Replaying(buf) => buf.push(ev.clone()),
                }
            }
        }
    }

    async fn subscribe(&self, client: &str, session_id: String, after_seq: u64, tx: &Tx) {
        match self.store.session_host(&session_id).await {
            Ok(Some(host)) if !self.routes.lock().unwrap().linked(client, &host) => {
                let _ = tx.send(err(
                    ErrorCode::Forbidden,
                    "not paired with this session's host",
                    None,
                ));
                return;
            }
            Err(e) => {
                let _ = tx.send(err(ErrorCode::Internal, e.to_string(), None));
                return;
            }
            _ => {}
        }
        self.routes
            .lock()
            .unwrap()
            .subs
            .entry(session_id.clone())
            .or_default()
            .insert(client.to_string(), Sub::Replaying(Vec::new()));

        let mut last = after_seq;
        loop {
            let page = match self
                .store
                .events_after(&session_id, last, REPLAY_PAGE)
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    let _ = tx.send(err(ErrorCode::Internal, e.to_string(), None));
                    break;
                }
            };
            let n = page.len();
            for ev in page {
                last = ev.seq;
                let _ = tx.send(text(&Frame::Event(ev)));
            }
            if n < REPLAY_PAGE {
                break;
            }
        }

        // Flush what arrived during the replay, then go live.
        let mut routes = self.routes.lock().unwrap();
        if let Some(sub) = routes
            .subs
            .get_mut(&session_id)
            .and_then(|m| m.get_mut(client))
            && let Sub::Replaying(buf) = std::mem::replace(sub, Sub::Live)
        {
            for ev in buf {
                if ev.seq > last {
                    last = ev.seq;
                    let _ = tx.send(text(&Frame::Event(ev)));
                }
            }
        }
        let _ = tx.send(text(&Frame::Replayed {
            session_id,
            head_seq: last,
        }));
    }

    fn unsubscribe(&self, client: &str, session_id: &str) {
        let mut routes = self.routes.lock().unwrap();
        if let Some(m) = routes.subs.get_mut(session_id) {
            m.remove(client);
            if m.is_empty() {
                routes.subs.remove(session_id);
            }
        }
    }

    async fn on_pair_result(&self, host_id: &str, mut r: PairResult, tx: &Tx) {
        let pending = self.routes.lock().unwrap().pending_pairs.remove(&r.to);
        let Some((pending_host, pairing_id)) = pending.filter(|(h, _)| h == host_id) else {
            let _ = tx.send(err(
                ErrorCode::NotFound,
                "no pair request from that device",
                None,
            ));
            return;
        };
        let _ = pending_host;
        r.host_id = Some(host_id.to_string());
        if r.accepted {
            if let Err(e) = self.store.link(host_id, &r.to).await {
                let _ = tx.send(err(ErrorCode::Internal, e.to_string(), None));
                return;
            }
            let _ = self.store.close_pairing(&pairing_id).await;
            if let Some(c) = self.routes.lock().unwrap().clients.get_mut(&r.to) {
                c.links.insert(host_id.to_string());
            }
            info!(host_id, client = %r.to, "paired");
        }
        let to = r.to.clone();
        let accepted = r.accepted;
        if let Some(c) = self.routes.lock().unwrap().clients.get(&to) {
            let _ = c.tx.send(text(&Frame::PairResult(r)));
        }
        if accepted {
            self.send_host_list(&to).await;
        }
    }

    async fn on_put_envelopes(&self, host_id: &str, envelopes: Vec<KeyEnvelope>, tx: &Tx) {
        // Only for devices paired with this host.
        let mut by_device: HashMap<String, Vec<KeyEnvelope>> = HashMap::new();
        for e in envelopes {
            by_device.entry(e.device_id.clone()).or_default().push(e);
        }
        for (device, envs) in by_device {
            let linked = match self.store.linked_hosts(&device).await {
                Ok(hosts) => hosts.iter().any(|h| h == host_id),
                Err(e) => {
                    let _ = tx.send(err(ErrorCode::Internal, e.to_string(), None));
                    continue;
                }
            };
            if !linked {
                debug!(host_id, device, "envelopes for an unpaired device dropped");
                continue;
            }
            if let Err(e) = self.store.put_envelopes(host_id, &envs).await {
                let _ = tx.send(err(ErrorCode::Internal, e.to_string(), None));
                continue;
            }
            if let Some(c) = self.routes.lock().unwrap().clients.get(&device) {
                let _ = c.tx.send(text(&Frame::Envelopes {
                    host_id: host_id.into(),
                    envelopes: envs,
                }));
            }
        }
    }

    async fn handle_host_frame(&self, host_id: &str, frame: Frame, tx: &Tx) {
        match frame {
            Frame::Event(ev) => self.on_event(host_id, ev, tx).await,
            Frame::Response(r) => {
                let routes = self.routes.lock().unwrap();
                match routes
                    .clients
                    .get(&r.to)
                    .filter(|c| c.links.contains(host_id))
                {
                    Some(c) => {
                        let _ = c.tx.send(text(&Frame::Response(r)));
                    }
                    None => debug!(to = %r.to, "response for a client that is gone or unpaired"),
                }
            }
            Frame::HostEvent(mut he) => {
                he.host_id = Some(host_id.to_string());
                let msg = text(&Frame::HostEvent(he));
                let routes = self.routes.lock().unwrap();
                for c in routes
                    .clients
                    .values()
                    .filter(|c| c.links.contains(host_id))
                {
                    let _ = c.tx.send(msg.clone());
                }
            }
            Frame::PairOffer { pairing_id } => {
                if !valid_pairing_id(&pairing_id) {
                    let _ = tx.send(err(
                        ErrorCode::BadFrame,
                        "pairing id must be 6 characters",
                        None,
                    ));
                    return;
                }
                match self
                    .store
                    .open_pairing(&pairing_id, host_id, PAIRING_TTL)
                    .await
                {
                    Ok(()) => {
                        let _ = tx.send(text(&Frame::PairOpen {
                            pairing_id,
                            expires_in_secs: PAIRING_TTL.as_secs(),
                        }));
                    }
                    Err(e) => {
                        let _ = tx.send(err(ErrorCode::Forbidden, e.to_string(), None));
                    }
                }
            }
            Frame::PairResult(r) => self.on_pair_result(host_id, r, tx).await,
            Frame::PutEnvelopes { envelopes } => {
                self.on_put_envelopes(host_id, envelopes, tx).await
            }
            Frame::Unlink { device_id } => {
                let _ = self.store.unlink(host_id, &device_id).await;
                let _ = self.store.delete_envelopes(host_id, &device_id).await;
                if let Some(c) = self.routes.lock().unwrap().clients.get_mut(&device_id) {
                    c.links.remove(host_id);
                }
                self.send_host_list(&device_id).await;
                info!(host_id, device_id, "unlinked");
            }
            other => {
                let _ = tx.send(err(
                    ErrorCode::BadFrame,
                    format!("hosts may not send {}", frame_name(&other)),
                    None,
                ));
            }
        }
    }

    async fn handle_client_frame(&self, client: &str, frame: Frame, tx: &Tx) {
        match frame {
            Frame::Request(mut r) => {
                r.from = Some(client.to_string());
                let req_id = r.req_id.clone();
                let routes = self.routes.lock().unwrap();
                if !routes.linked(client, &r.host_id) {
                    let _ = tx.send(err(
                        ErrorCode::Forbidden,
                        "not paired with this host",
                        Some(req_id),
                    ));
                    return;
                }
                let delivered = routes
                    .hosts
                    .get(&r.host_id)
                    .map(|h| h.tx.send(text(&Frame::Request(r))).is_ok())
                    .unwrap_or(false);
                if !delivered {
                    let _ = tx.send(err(ErrorCode::HostOffline, "host is offline", Some(req_id)));
                }
            }
            Frame::Subscribe {
                session_id,
                after_seq,
            } => self.subscribe(client, session_id, after_seq, tx).await,
            Frame::Unsubscribe { session_id } => self.unsubscribe(client, &session_id),
            Frame::PairRequest(mut p) => self.on_pair_request(client, &mut p, tx).await,
            Frame::GetEnvelopes { host_id } => {
                if !self.routes.lock().unwrap().linked(client, &host_id) {
                    let _ = tx.send(err(ErrorCode::Forbidden, "not paired with this host", None));
                    return;
                }
                match self.store.envelopes(&host_id, client).await {
                    Ok(envelopes) => {
                        let _ = tx.send(text(&Frame::Envelopes { host_id, envelopes }));
                    }
                    Err(e) => {
                        let _ = tx.send(err(ErrorCode::Internal, e.to_string(), None));
                    }
                }
            }
            other => {
                let _ = tx.send(err(
                    ErrorCode::BadFrame,
                    format!("clients may not send {}", frame_name(&other)),
                    None,
                ));
            }
        }
    }

    async fn on_pair_request(&self, client: &str, p: &mut PairRequest, tx: &Tx) {
        let id = p.pairing_id.to_ascii_uppercase();
        let host = match self.store.pairing_host(&id).await {
            Ok(Some(h)) => h,
            Ok(None) => {
                let _ = tx.send(err(
                    ErrorCode::NotFound,
                    "no open pairing with that code",
                    None,
                ));
                return;
            }
            Err(e) => {
                let _ = tx.send(err(ErrorCode::Internal, e.to_string(), None));
                return;
            }
        };
        if self.config.hosted.is_some() {
            // Pairing never crosses accounts.
            let client_user = self
                .routes
                .lock()
                .unwrap()
                .clients
                .get(client)
                .and_then(|c| c.user.clone());
            let host_user = self.store.device_user(&host).await.ok().flatten();
            if client_user.is_none() || client_user != host_user {
                let _ = tx.send(err(
                    ErrorCode::NotFound,
                    "no open pairing with that code",
                    None,
                ));
                return;
            }
        }
        p.from = Some(client.to_string());
        p.pairing_id = id.clone();
        let mut routes = self.routes.lock().unwrap();
        let Some(h) = routes.hosts.get(&host) else {
            let _ = tx.send(err(
                ErrorCode::HostOffline,
                "the host showing that code is offline",
                None,
            ));
            return;
        };
        let _ = h.tx.send(text(&Frame::PairRequest(p.clone())));
        routes.pending_pairs.insert(client.to_string(), (host, id));
    }

    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        role: Role,
        device_id: &str,
        conn: u64,
        tx: Tx,
        links: HashSet<String>,
        user: Option<String>,
        keep_for: Option<Duration>,
    ) {
        let mut routes = self.routes.lock().unwrap();
        let old = match role {
            Role::Host => routes
                .hosts
                .insert(device_id.to_string(), HostPeer { conn, tx, keep_for })
                .map(|p| p.tx),
            Role::Client => routes
                .clients
                .insert(
                    device_id.to_string(),
                    ClientPeer {
                        conn,
                        tx,
                        user,
                        links,
                    },
                )
                .map(|p| p.tx),
        };
        if let Some(old) = old {
            // The device reconnected before its old socket timed out.
            let _ = old.send(Message::Close(None));
        }
    }

    /// Returns true if this connection was still the registered one.
    fn unregister(&self, role: Role, device_id: &str, conn: u64) -> bool {
        let mut routes = self.routes.lock().unwrap();
        let current = match role {
            Role::Host => routes.hosts.get(device_id).is_some_and(|p| p.conn == conn),
            Role::Client => routes
                .clients
                .get(device_id)
                .is_some_and(|p| p.conn == conn),
        };
        if !current {
            return false;
        }
        match role {
            Role::Host => {
                routes.hosts.remove(device_id);
            }
            Role::Client => {
                routes.clients.remove(device_id);
                routes.pending_pairs.remove(device_id);
                routes.subs.retain(|_, m| {
                    m.remove(device_id);
                    !m.is_empty()
                });
            }
        }
        true
    }
}

fn frame_name(f: &Frame) -> &'static str {
    match f {
        Frame::Hello(_) => "hello",
        Frame::Welcome(_) => "welcome",
        Frame::HostList { .. } => "host_list",
        Frame::Request(_) => "request",
        Frame::Response(_) => "response",
        Frame::Event(_) => "event",
        Frame::HostEvent(_) => "host_event",
        Frame::Subscribe { .. } => "subscribe",
        Frame::Unsubscribe { .. } => "unsubscribe",
        Frame::Replayed { .. } => "replayed",
        Frame::PairOffer { .. } => "pair_offer",
        Frame::PairOpen { .. } => "pair_open",
        Frame::PairRequest(_) => "pair_request",
        Frame::PairResult(_) => "pair_result",
        Frame::PutEnvelopes { .. } => "put_envelopes",
        Frame::GetEnvelopes { .. } => "get_envelopes",
        Frame::Envelopes { .. } => "envelopes",
        Frame::Unlink { .. } => "unlink",
        Frame::Error { .. } => "error",
    }
}

async fn ws_handler<S: Store>(
    ws: WebSocketUpgrade,
    State(relay): State<Arc<Relay<S>>>,
) -> impl IntoResponse {
    ws.max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| serve_socket(relay, socket))
}

fn secret_hash(hello: &Hello) -> Result<Option<[u8; 32]>, String> {
    let Some(s) = &hello.device_secret else {
        return Ok(None);
    };
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|_| "device_secret must be base64".to_string())?;
    if bytes.len() < 16 {
        return Err("device_secret is too short".into());
    }
    Ok(Some(Sha256::digest(&bytes).into()))
}

async fn serve_socket<S: Store>(relay: Arc<Relay<S>>, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();

    // The first frame must be hello.
    let hello = match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => match Frame::from_json(&t) {
            Ok(Frame::Hello(h)) => h,
            _ => {
                let _ = sink
                    .send(err(ErrorCode::BadFrame, "expected hello", None))
                    .await;
                return;
            }
        },
        _ => return,
    };
    if let Err((code, msg)) = check_hello(&relay.config, &hello) {
        let _ = sink.send(err(code, msg, None)).await;
        return;
    }
    let hash = match secret_hash(&hello) {
        Ok(h) => h,
        Err(msg) => {
            let _ = sink.send(err(ErrorCode::BadFrame, msg, None)).await;
            return;
        }
    };
    // On a hosted relay the token is the account's, from signing in.
    let account = match &relay.config.hosted {
        None => None,
        Some(h) => {
            let found = match &hello.token {
                Some(t) => {
                    relay
                        .store
                        .account_for_token(Sha256::digest(t.as_bytes()).into())
                        .await
                }
                None => Ok(None),
            };
            match found {
                Ok(Some(a)) => Some(a),
                Ok(None) => {
                    let msg = format!(
                        "sign in at {}/login and use the token it gives you",
                        h.public_url
                    );
                    let _ = sink.send(err(ErrorCode::Unauthorized, msg, None)).await;
                    return;
                }
                Err(e) => {
                    let _ = sink
                        .send(err(ErrorCode::Internal, e.to_string(), None))
                        .await;
                    return;
                }
            }
        }
    };
    let keep_for = match (&relay.config.hosted, &account) {
        (Some(h), Some(a)) => h.retention(&a.plan),
        _ => None,
    };
    let user = account.map(|a| a.user_id);
    let Hello {
        role,
        device_id,
        name,
        ..
    } = hello;
    if let Err(e) = relay
        .store
        .check_device(&device_id, role, hash, name.as_deref(), user.as_deref())
        .await
    {
        let code = match e {
            store::StoreError::Backend(_) => ErrorCode::Internal,
            _ => ErrorCode::Unauthorized,
        };
        let _ = sink.send(err(code, e.to_string(), None)).await;
        return;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let conn = relay
        .next_conn
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let (session_heads, links) = match role {
        Role::Host => (
            relay
                .store
                .session_heads(&device_id)
                .await
                .unwrap_or_default(),
            HashSet::new(),
        ),
        Role::Client => (
            Default::default(),
            relay
                .store
                .linked_hosts(&device_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .collect(),
        ),
    };
    let _ = tx.send(text(&Frame::Welcome(Welcome {
        device_id: device_id.clone(),
        relay_version: env!("CARGO_PKG_VERSION").into(),
        session_heads,
    })));
    relay.register(role, &device_id, conn, tx.clone(), links, user, keep_for);
    info!(?role, device_id, conn, "connected");
    match role {
        Role::Host => relay.host_changed(&device_id).await,
        Role::Client => relay.send_host_list(&device_id).await,
    }

    // Writer: drains the channel and pings.
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(m) => {
                        let close = matches!(m, Message::Close(_));
                        if sink.send(m).await.is_err() || close { break; }
                    }
                    None => break,
                },
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Default::default())).await.is_err() { break; }
                }
            }
        }
    });

    // Reader. A peer that sends nothing (not even pongs) for 3 pings is dead.
    loop {
        let next = tokio::time::timeout(PING_EVERY * 3, stream.next()).await;
        let msg = match next {
            Ok(Some(Ok(m))) => m,
            _ => break,
        };
        match msg {
            Message::Text(t) => match Frame::from_json(&t) {
                Ok(frame) => match role {
                    Role::Host => relay.handle_host_frame(&device_id, frame, &tx).await,
                    Role::Client => relay.handle_client_frame(&device_id, frame, &tx).await,
                },
                Err(e) => {
                    let _ = tx.send(err(ErrorCode::BadFrame, e.to_string(), None));
                }
            },
            Message::Close(_) => break,
            _ => {}
        }
    }

    writer.abort();
    let was_current = relay.unregister(role, &device_id, conn);
    info!(?role, device_id, conn, "disconnected");
    if role == Role::Host && was_current {
        relay.host_changed(&device_id).await;
    }
}

fn check_hello(config: &Config, hello: &Hello) -> Result<(), (ErrorCode, String)> {
    if hello.protocol != PROTOCOL_VERSION {
        return Err((
            ErrorCode::BadFrame,
            format!(
                "protocol {} not supported, relay speaks {PROTOCOL_VERSION}",
                hello.protocol
            ),
        ));
    }
    if hello.device_id.is_empty() || hello.device_id.len() > 128 {
        return Err((
            ErrorCode::BadFrame,
            "device_id must be 1 to 128 characters".into(),
        ));
    }
    if config.hosted.is_none()
        && let Some(want) = &config.token
        && hello.token.as_deref() != Some(want.as_str())
    {
        return Err((ErrorCode::Unauthorized, "bad or missing token".into()));
    }
    Ok(())
}
