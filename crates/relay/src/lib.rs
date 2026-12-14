//! The relay: hosts and clients hold outbound WebSockets to it. It routes
//! requests to hosts, responses back to the asking client, and appends each
//! session event to an ordered log that clients can replay by `seq`.
//!
//! The relay reads only the frame envelope. Payloads pass through untouched.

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
use pi_protocol::{ErrorCode, Event, Frame, Hello, HostInfo, PROTOCOL_VERSION, Role, Welcome};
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

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Shared secret every `hello` must carry. `None` accepts anyone, which
    /// is only safe on a loopback address.
    pub token: Option<String>,
}

type Tx = mpsc::UnboundedSender<Message>;

struct Peer {
    conn: u64,
    tx: Tx,
}

enum Sub {
    Live,
    /// Replay in progress: live events wait here until it ends.
    Replaying(Vec<Event>),
}

#[derive(Default)]
struct Routes {
    hosts: HashMap<String, Peer>,
    clients: HashMap<String, Peer>,
    /// session id -> client device id -> state
    subs: HashMap<String, HashMap<String, Sub>>,
}

pub struct Relay<S: Store> {
    store: S,
    config: Config,
    routes: Mutex<Routes>,
    next_conn: std::sync::atomic::AtomicU64,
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
            .with_state(self)
    }

    async fn host_list(&self) -> Vec<HostInfo> {
        let known = self.store.hosts().await.unwrap_or_default();
        let routes = self.routes.lock().unwrap();
        known
            .into_iter()
            .map(|h| HostInfo {
                online: routes.hosts.contains_key(&h.host_id),
                host_id: h.host_id,
                name: h.name,
            })
            .collect()
    }

    async fn broadcast_host_list(&self) {
        let msg = text(&Frame::HostList {
            hosts: self.host_list().await,
        });
        let routes = self.routes.lock().unwrap();
        for c in routes.clients.values() {
            let _ = c.tx.send(msg.clone());
        }
    }

    fn send_to_client(&self, device_id: &str, frame: &Frame) -> bool {
        let routes = self.routes.lock().unwrap();
        match routes.clients.get(device_id) {
            Some(p) => p.tx.send(text(frame)).is_ok(),
            None => false,
        }
    }

    /// Store a host's event and fan it out to subscribers.
    async fn on_event(&self, host_id: &str, mut ev: Event, tx: &Tx) {
        ev.host_id = Some(host_id.to_string());
        match self.store.append(host_id, &ev).await {
            Ok(true) => {}
            Ok(false) => return, // duplicate, already delivered
            Err(e) => {
                warn!(host_id, session = %ev.session_id, "append failed: {e}");
                let _ = tx.send(text(&Frame::error(
                    ErrorCode::Forbidden,
                    e.to_string(),
                    None,
                )));
                return;
            }
        }
        let frame = Frame::Event(ev.clone());
        let msg = text(&frame);
        let mut routes = self.routes.lock().unwrap();
        let Routes { subs, clients, .. } = &mut *routes;
        if let Some(subs) = subs.get_mut(&ev.session_id) {
            for (client, sub) in subs.iter_mut() {
                match sub {
                    Sub::Live => {
                        if let Some(p) = clients.get(client) {
                            let _ = p.tx.send(msg.clone());
                        }
                    }
                    Sub::Replaying(buf) => buf.push(ev.clone()),
                }
            }
        }
    }

    async fn subscribe(&self, client: &str, session_id: String, after_seq: u64, tx: &Tx) {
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
                    let _ = tx.send(text(&Frame::error(
                        ErrorCode::Internal,
                        e.to_string(),
                        None,
                    )));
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

    async fn handle_host_frame(&self, host_id: &str, frame: Frame, tx: &Tx) {
        match frame {
            Frame::Event(ev) => self.on_event(host_id, ev, tx).await,
            Frame::Response(r) => {
                let to = r.to.clone();
                if !self.send_to_client(&to, &Frame::Response(r)) {
                    debug!(to, "response for a client that is gone");
                }
            }
            Frame::HostEvent(mut he) => {
                he.host_id = Some(host_id.to_string());
                let msg = text(&Frame::HostEvent(he));
                let routes = self.routes.lock().unwrap();
                for c in routes.clients.values() {
                    let _ = c.tx.send(msg.clone());
                }
            }
            other => {
                let _ = tx.send(text(&Frame::error(
                    ErrorCode::BadFrame,
                    format!("hosts may not send {}", frame_name(&other)),
                    None,
                )));
            }
        }
    }

    async fn handle_client_frame(&self, client: &str, frame: Frame, tx: &Tx) {
        match frame {
            Frame::Request(mut r) => {
                r.from = Some(client.to_string());
                let req_id = r.req_id.clone();
                let delivered = {
                    let routes = self.routes.lock().unwrap();
                    routes
                        .hosts
                        .get(&r.host_id)
                        .map(|h| h.tx.send(text(&Frame::Request(r))).is_ok())
                        .unwrap_or(false)
                };
                if !delivered {
                    let _ = tx.send(text(&Frame::error(
                        ErrorCode::HostOffline,
                        "host is offline",
                        Some(req_id),
                    )));
                }
            }
            Frame::Subscribe {
                session_id,
                after_seq,
            } => self.subscribe(client, session_id, after_seq, tx).await,
            Frame::Unsubscribe { session_id } => self.unsubscribe(client, &session_id),
            other => {
                let _ = tx.send(text(&Frame::error(
                    ErrorCode::BadFrame,
                    format!("clients may not send {}", frame_name(&other)),
                    None,
                )));
            }
        }
    }

    fn register(&self, role: Role, device_id: &str, conn: u64, tx: Tx) {
        let mut routes = self.routes.lock().unwrap();
        let map = match role {
            Role::Host => &mut routes.hosts,
            Role::Client => &mut routes.clients,
        };
        if let Some(old) = map.insert(device_id.to_string(), Peer { conn, tx }) {
            // A device reconnected before its old socket timed out.
            let _ = old.tx.send(Message::Close(None));
        }
    }

    /// Returns true if this connection was still the registered one.
    fn unregister(&self, role: Role, device_id: &str, conn: u64) -> bool {
        let mut routes = self.routes.lock().unwrap();
        let map = match role {
            Role::Host => &mut routes.hosts,
            Role::Client => &mut routes.clients,
        };
        if map.get(device_id).is_some_and(|p| p.conn == conn) {
            map.remove(device_id);
            if role == Role::Client {
                routes.subs.retain(|_, m| {
                    m.remove(device_id);
                    !m.is_empty()
                });
            }
            true
        } else {
            false
        }
    }
}

fn text(frame: &Frame) -> Message {
    Message::Text(frame.to_json().into())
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

async fn serve_socket<S: Store>(relay: Arc<Relay<S>>, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();

    // The first frame must be hello.
    let hello = match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => match Frame::from_json(&t) {
            Ok(Frame::Hello(h)) => h,
            _ => {
                let _ = sink
                    .send(text(&Frame::error(
                        ErrorCode::BadFrame,
                        "expected hello",
                        None,
                    )))
                    .await;
                return;
            }
        },
        _ => return,
    };
    if let Err(msg) = check_hello(&relay.config, &hello) {
        let code = if msg.contains("token") {
            ErrorCode::Unauthorized
        } else {
            ErrorCode::BadFrame
        };
        let _ = sink.send(text(&Frame::error(code, msg, None))).await;
        return;
    }
    let Hello {
        role,
        device_id,
        name,
        ..
    } = hello;

    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let conn = relay
        .next_conn
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let session_heads = if role == Role::Host {
        if let Err(e) = relay.store.upsert_host(&device_id, name.as_deref()).await {
            warn!("upsert_host: {e}");
        }
        relay
            .store
            .session_heads(&device_id)
            .await
            .unwrap_or_default()
    } else {
        Default::default()
    };
    let _ = tx.send(text(&Frame::Welcome(Welcome {
        device_id: device_id.clone(),
        relay_version: env!("CARGO_PKG_VERSION").into(),
        session_heads,
    })));
    relay.register(role, &device_id, conn, tx.clone());
    info!(?role, device_id, conn, "connected");
    match role {
        Role::Host => relay.broadcast_host_list().await,
        Role::Client => {
            let _ = tx.send(text(&Frame::HostList {
                hosts: relay.host_list().await,
            }));
        }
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
                    let _ = tx.send(text(&Frame::error(
                        ErrorCode::BadFrame,
                        e.to_string(),
                        None,
                    )));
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
        relay.broadcast_host_list().await;
    }
}

fn check_hello(config: &Config, hello: &Hello) -> Result<(), String> {
    if hello.protocol != PROTOCOL_VERSION {
        return Err(format!(
            "protocol {} not supported, relay speaks {PROTOCOL_VERSION}",
            hello.protocol
        ));
    }
    if hello.device_id.is_empty() || hello.device_id.len() > 128 {
        return Err("device_id must be 1 to 128 characters".into());
    }
    if let Some(want) = &config.token
        && hello.token.as_deref() != Some(want.as_str())
    {
        return Err("bad or missing token".into());
    }
    Ok(())
}

/// Kept for callers that want a set of the hosts currently online.
pub fn online_hosts<S: Store>(relay: &Relay<S>) -> HashSet<String> {
    relay.routes.lock().unwrap().hosts.keys().cloned().collect()
}
