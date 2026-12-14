//! Relay behaviour over real WebSockets, against the in-memory store and,
//! when `PI_RELAY_TEST_MONGO` holds a connection string, against MongoDB.

use futures_util::{SinkExt, StreamExt};
use pi_protocol::{
    ErrorCode, Event, EventKind, Frame, Hello, HostEvent, KeyEnvelope, PROTOCOL_VERSION,
    PairRequest, PairResult, Payload, Request, Response, Role,
};
use pi_relay::{Config, Relay, mongo::MongoStore, store::MemoryStore, store::Store};
use serde_json::json;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start<S: Store>(store: S, config: Config) -> String {
    let relay = Relay::new(store, config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, relay.router()).await.unwrap() });
    format!("ws://{addr}/ws")
}

async fn send(ws: &mut Ws, f: &Frame) {
    ws.send(Message::Text(f.to_json().into())).await.unwrap();
}

async fn recv(ws: &mut Ws) -> Frame {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out")
            .unwrap()
            .unwrap();
        if let Message::Text(t) = m {
            return Frame::from_json(&t).unwrap();
        }
    }
}

/// Next frame that isn't a host list.
async fn recv_skip_list(ws: &mut Ws) -> Frame {
    loop {
        match recv(ws).await {
            Frame::HostList { .. } => continue,
            f => return f,
        }
    }
}

const SECRET_A: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const SECRET_B: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

async fn connect(
    url: &str,
    role: Role,
    id: &str,
    secret: &str,
    token: Option<&str>,
) -> (Ws, Frame) {
    let (mut ws, _) = connect_async(url).await.unwrap();
    send(
        &mut ws,
        &Frame::Hello(Hello {
            role,
            device_id: id.into(),
            name: Some(format!("{id}-name")),
            protocol: PROTOCOL_VERSION,
            token: token.map(Into::into),
            device_secret: Some(secret.into()),
        }),
    )
    .await;
    let first = recv(&mut ws).await;
    (ws, first)
}

fn event(session: &str, seq: u64) -> Frame {
    Frame::Event(Event {
        host_id: None,
        session_id: session.into(),
        seq,
        kind: EventKind::Delta,
        ts: 0,
        body: Payload::plain(json!({ "n": seq })),
    })
}

fn request(host: &str, id: &str) -> Frame {
    Frame::Request(Request {
        host_id: host.into(),
        req_id: id.into(),
        from: None,
        body: Payload::plain(json!({"op": "status"})),
    })
}

async fn pair(host: &mut Ws, client: &mut Ws, host_id: &str, client_id: &str, pairing_id: &str) {
    send(
        host,
        &Frame::PairOffer {
            pairing_id: pairing_id.into(),
        },
    )
    .await;
    assert!(matches!(recv_skip_list(host).await, Frame::PairOpen { .. }));
    send(
        client,
        &Frame::PairRequest(PairRequest {
            pairing_id: pairing_id.to_lowercase(),
            from: None,
            name: "laptop".into(),
            public_key: "pk".into(),
            mac: "m".into(),
        }),
    )
    .await;
    let Frame::PairRequest(p) = recv_skip_list(host).await else {
        panic!()
    };
    assert_eq!(p.from.as_deref(), Some(client_id));
    send(
        host,
        &Frame::PairResult(PairResult {
            to: client_id.into(),
            host_id: None,
            accepted: true,
            mac: Some("hm".into()),
            error: None,
        }),
    )
    .await;
    match recv_skip_list(client).await {
        Frame::PairResult(r) => {
            assert!(r.accepted);
            assert_eq!(r.host_id.as_deref(), Some(host_id));
        }
        f => panic!("{f:?}"),
    }
    match recv(client).await {
        Frame::HostList { hosts } => {
            assert!(hosts.iter().any(|h| h.host_id == host_id && h.online))
        }
        f => panic!("{f:?}"),
    }
}

async fn full_flow<S: Store>(store: S) {
    let url = start(store, Config::default()).await;
    let (mut host, w) = connect(&url, Role::Host, "h1", SECRET_A, None).await;
    assert!(matches!(w, Frame::Welcome(_)));
    let (mut client, w) = connect(&url, Role::Client, "c1", SECRET_A, None).await;
    assert!(matches!(w, Frame::Welcome(_)));
    // Not paired yet: no hosts, and requests are refused.
    assert_eq!(recv(&mut client).await, Frame::HostList { hosts: vec![] });
    send(&mut client, &request("h1", "r0")).await;
    assert!(matches!(
        recv(&mut client).await,
        Frame::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    pair(&mut host, &mut client, "h1", "c1", "ABC123").await;

    // Request goes to the host with `from` filled in; the response comes back.
    send(&mut client, &request("h1", "r1")).await;
    let Frame::Request(r) = recv_skip_list(&mut host).await else {
        panic!()
    };
    assert_eq!(r.from.as_deref(), Some("c1"));
    send(
        &mut host,
        &Frame::Response(Response {
            to: "c1".into(),
            req_id: "r1".into(),
            body: Payload::plain(json!({"ok": true})),
        }),
    )
    .await;
    let Frame::Response(r) = recv(&mut client).await else {
        panic!()
    };
    assert_eq!(r.req_id, "r1");

    // Host events reach paired clients with host_id set.
    send(
        &mut host,
        &Frame::HostEvent(HostEvent {
            host_id: None,
            body: Payload::plain(json!(1)),
        }),
    )
    .await;
    let Frame::HostEvent(he) = recv(&mut client).await else {
        panic!()
    };
    assert_eq!(he.host_id.as_deref(), Some("h1"));

    // Key envelopes: stored, pushed to the device, fetched on request. Ones
    // for unpaired devices are dropped.
    let env = |d: &str, kid: &str| KeyEnvelope {
        kid: kid.into(),
        device_id: d.into(),
        enc: "e".into(),
        wrapped: "w".into(),
    };
    send(
        &mut host,
        &Frame::PutEnvelopes {
            envelopes: vec![env("c1", "hk_1"), env("c9", "hk_1")],
        },
    )
    .await;
    match recv(&mut client).await {
        Frame::Envelopes { host_id, envelopes } => {
            assert_eq!(host_id, "h1");
            assert_eq!(envelopes, vec![env("c1", "hk_1")]);
        }
        f => panic!("{f:?}"),
    }
    send(
        &mut client,
        &Frame::GetEnvelopes {
            host_id: "h1".into(),
        },
    )
    .await;
    let Frame::Envelopes { envelopes, .. } = recv(&mut client).await else {
        panic!()
    };
    assert_eq!(envelopes.len(), 1);

    // Events before subscribing are stored, duplicates dropped.
    for seq in 1..=3 {
        send(&mut host, &event("s1", seq)).await;
    }
    send(&mut host, &event("s1", 2)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    send(
        &mut client,
        &Frame::Subscribe {
            session_id: "s1".into(),
            after_seq: 1,
        },
    )
    .await;
    for want in [2, 3] {
        let Frame::Event(e) = recv(&mut client).await else {
            panic!()
        };
        assert_eq!(e.seq, want);
        assert_eq!(e.host_id.as_deref(), Some("h1"));
    }
    assert_eq!(
        recv(&mut client).await,
        Frame::Replayed {
            session_id: "s1".into(),
            head_seq: 3
        }
    );

    // Live after replay.
    send(&mut host, &event("s1", 4)).await;
    let Frame::Event(e) = recv(&mut client).await else {
        panic!()
    };
    assert_eq!(e.seq, 4);

    // A reconnecting host learns where its logs end.
    drop(host);
    let Frame::HostList { hosts } = recv(&mut client).await else {
        panic!()
    };
    assert!(!hosts[0].online);
    let (_bad, w) = connect(&url, Role::Host, "h1", SECRET_B, None).await;
    assert!(
        matches!(
            w,
            Frame::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ),
        "wrong secret must be refused: {w:?}"
    );
    let (mut host, w) = connect(&url, Role::Host, "h1", SECRET_A, None).await;
    let Frame::Welcome(w) = w else { panic!() };
    assert_eq!(w.session_heads.get("s1"), Some(&4));

    // A client can't pose as a host under its own id.
    let (_, w) = connect(&url, Role::Host, "c1", SECRET_A, None).await;
    assert!(matches!(
        w,
        Frame::Error {
            code: ErrorCode::Unauthorized,
            ..
        }
    ));

    // Another host may not write into h1's session, and an unpaired client
    // may not subscribe to it.
    let (mut other, _) = connect(&url, Role::Host, "h2", SECRET_A, None).await;
    send(&mut other, &event("s1", 5)).await;
    assert!(matches!(recv(&mut other).await, Frame::Error { .. }));
    let (mut stranger, _) = connect(&url, Role::Client, "c2", SECRET_A, None).await;
    let _ = recv(&mut stranger).await; // empty host list
    send(
        &mut stranger,
        &Frame::Subscribe {
            session_id: "s1".into(),
            after_seq: 0,
        },
    )
    .await;
    assert!(matches!(
        recv(&mut stranger).await,
        Frame::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    // Unlink revokes access.
    send(
        &mut host,
        &Frame::Unlink {
            device_id: "c1".into(),
        },
    )
    .await;
    loop {
        match recv(&mut client).await {
            Frame::HostList { hosts } if hosts.is_empty() => break,
            _ => continue,
        }
    }
    send(&mut client, &request("h1", "r2")).await;
    assert!(matches!(
        recv(&mut client).await,
        Frame::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
}

#[tokio::test]
async fn memory_store() {
    full_flow(MemoryStore::new()).await;
}

#[tokio::test]
async fn mongo_store() {
    let Ok(uri) = std::env::var("PI_RELAY_TEST_MONGO") else {
        eprintln!("PI_RELAY_TEST_MONGO not set; skipping");
        return;
    };
    let db = format!("pi_relay_test_{}", std::process::id());
    let store = MongoStore::connect(&uri, Some(&db)).await.unwrap();
    // Accounts.
    let a = store.account_by_email("dana@example.com").await.unwrap();
    assert_eq!(store.account_by_email("dana@example.com").await.unwrap(), a);
    assert_eq!(a.plan, "free");
    store.create_token(&a.user_id, [1; 32]).await.unwrap();
    assert_eq!(
        store
            .account_for_token([1; 32])
            .await
            .unwrap()
            .unwrap()
            .user_id,
        a.user_id
    );
    assert!(store.account_for_token([2; 32]).await.unwrap().is_none());
    let gh = store
        .account_by_github(42, "dana", Some("dana@example.com"))
        .await
        .unwrap();
    assert_eq!(
        gh.user_id, a.user_id,
        "GitHub sign-in joins the email account"
    );
    assert!(store.set_plan("dana@example.com", "pro").await.unwrap());
    assert_eq!(
        store
            .account_for_token([1; 32])
            .await
            .unwrap()
            .unwrap()
            .plan,
        "pro"
    );
    store
        .create_login("dana@example.com", [3; 32], Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(
        store.take_login([3; 32]).await.unwrap().as_deref(),
        Some("dana@example.com")
    );
    assert!(
        store.take_login([3; 32]).await.unwrap().is_none(),
        "links work once"
    );
    full_flow(store).await;
    let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
    client.database(&db).drop().await.unwrap();
}

#[tokio::test]
async fn pairing_errors_and_token() {
    let url = start(
        MemoryStore::new(),
        Config {
            token: Some("t0k".into()),
            hosted: None,
        },
    )
    .await;
    let (_, f) = connect(&url, Role::Client, "c1", SECRET_A, Some("wrong")).await;
    assert!(matches!(
        f,
        Frame::Error {
            code: ErrorCode::Unauthorized,
            ..
        }
    ));

    let (mut client, _) = connect(&url, Role::Client, "c1", SECRET_A, Some("t0k")).await;
    let _ = recv(&mut client).await;
    send(
        &mut client,
        &Frame::PairRequest(PairRequest {
            pairing_id: "ZZZZZZ".into(),
            from: None,
            name: "x".into(),
            public_key: "pk".into(),
            mac: "m".into(),
        }),
    )
    .await;
    assert!(matches!(
        recv(&mut client).await,
        Frame::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));

    // A host can't answer a pair request nobody made.
    let (mut host, _) = connect(&url, Role::Host, "h1", SECRET_A, Some("t0k")).await;
    send(
        &mut host,
        &Frame::PairResult(PairResult {
            to: "c1".into(),
            host_id: None,
            accepted: true,
            mac: None,
            error: None,
        }),
    )
    .await;
    assert!(matches!(
        recv(&mut host).await,
        Frame::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

#[tokio::test]
async fn hosted_accounts() {
    use pi_relay::hosted::HostedConfig;
    use sha2::{Digest, Sha256};
    let store = MemoryStore::new();
    let alice = store.account_by_email("alice@example.com").await.unwrap();
    let bob = store.account_by_email("bob@example.com").await.unwrap();
    store
        .create_token(&alice.user_id, Sha256::digest(b"tok-a").into())
        .await
        .unwrap();
    store
        .create_token(&bob.user_id, Sha256::digest(b"tok-b").into())
        .await
        .unwrap();

    let relay = Relay::new(
        store,
        Config {
            token: None,
            hosted: Some(HostedConfig {
                public_url: "http://relay.test".into(),
                retention_days: HostedConfig::parse_retention("free=7").unwrap(),
                ..Default::default()
            }),
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, relay.router()).await.unwrap() });
    let url = format!("ws://{addr}/ws");

    // No token, or an unknown one: refused, pointing at the sign-in page.
    let (_, f) = connect(&url, Role::Host, "h1", SECRET_A, None).await;
    assert!(
        matches!(&f, Frame::Error { code: ErrorCode::Unauthorized, message, .. } if message.contains("/login"))
    );
    let (_, f) = connect(&url, Role::Host, "h1", SECRET_A, Some("nope")).await;
    assert!(matches!(
        f,
        Frame::Error {
            code: ErrorCode::Unauthorized,
            ..
        }
    ));

    // Same account pairs.
    let (mut host, f) = connect(&url, Role::Host, "h1", SECRET_A, Some("tok-a")).await;
    assert!(matches!(f, Frame::Welcome(_)));
    let (mut client, _) = connect(&url, Role::Client, "c1", SECRET_A, Some("tok-a")).await;
    let _ = recv(&mut client).await;
    pair(&mut host, &mut client, "h1", "c1", "ABC123").await;

    // Another account can't use the host's code, or take over its devices.
    let (mut other, _) = connect(&url, Role::Client, "c2", SECRET_A, Some("tok-b")).await;
    let _ = recv(&mut other).await;
    send(
        &mut host,
        &Frame::PairOffer {
            pairing_id: "XYZ789".into(),
        },
    )
    .await;
    assert!(matches!(
        recv_skip_list(&mut host).await,
        Frame::PairOpen { .. }
    ));
    send(
        &mut other,
        &Frame::PairRequest(PairRequest {
            pairing_id: "XYZ789".into(),
            from: None,
            name: "x".into(),
            public_key: "pk".into(),
            mac: "m".into(),
        }),
    )
    .await;
    assert!(matches!(
        recv(&mut other).await,
        Frame::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    let (_, f) = connect(&url, Role::Client, "c1", SECRET_A, Some("tok-b")).await;
    assert!(matches!(
        f,
        Frame::Error {
            code: ErrorCode::Unauthorized,
            ..
        }
    ));

    // The sign-in pages answer.
    let http = reqwest::Client::new();
    let page = http
        .get(format!("http://{addr}/login"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Email me a link"));
    let sent = http
        .post(format!("http://{addr}/auth/email"))
        .form(&[("email", "carol@example.com")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sent.contains("Check your email"));
    let bad = http
        .get(format!("http://{addr}/auth/email/verify?t=nope"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(bad.contains("expired"));
}
