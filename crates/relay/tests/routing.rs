use futures_util::{SinkExt, StreamExt};
use pi_protocol::{
    Event, EventKind, Frame, Hello, HostEvent, PROTOCOL_VERSION, Payload, Request, Response, Role,
};
use pi_relay::{Config, Relay, store::MemoryStore};
use serde_json::json;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start(config: Config) -> String {
    let relay = Relay::new(MemoryStore::new(), config);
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

async fn connect(url: &str, role: Role, id: &str, token: Option<&str>) -> (Ws, Frame) {
    let (mut ws, _) = connect_async(url).await.unwrap();
    send(
        &mut ws,
        &Frame::Hello(Hello {
            role,
            device_id: id.into(),
            name: Some(format!("{id}-name")),
            protocol: PROTOCOL_VERSION,
            token: token.map(Into::into),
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

#[tokio::test]
async fn request_response_events_and_replay() {
    let url = start(Config::default()).await;
    let (mut host, w) = connect(&url, Role::Host, "h1", None).await;
    assert!(matches!(w, Frame::Welcome(_)));
    let (mut client, w) = connect(&url, Role::Client, "c1", None).await;
    assert!(matches!(w, Frame::Welcome(_)));
    match recv(&mut client).await {
        Frame::HostList { hosts } => {
            assert_eq!(hosts.len(), 1);
            assert!(hosts[0].online);
            assert_eq!(hosts[0].name.as_deref(), Some("h1-name"));
        }
        f => panic!("{f:?}"),
    }

    // Request goes to the host with `from` filled in; the response comes back.
    send(
        &mut client,
        &Frame::Request(Request {
            host_id: "h1".into(),
            req_id: "r1".into(),
            from: None,
            body: Payload::plain(json!({"op": "status"})),
        }),
    )
    .await;
    let Frame::Request(r) = recv(&mut host).await else {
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

    // Host events reach clients with host_id set.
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

    // Events before subscribing are stored, duplicates dropped.
    for seq in 1..=3 {
        send(&mut host, &event("s1", seq)).await;
    }
    send(&mut host, &event("s1", 2)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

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
    let (_host, w) = connect(&url, Role::Host, "h1", None).await;
    let Frame::Welcome(w) = w else { panic!() };
    assert_eq!(w.session_heads.get("s1"), Some(&4));

    // Another host may not write into h1's session.
    let (mut other, _) = connect(&url, Role::Host, "h2", None).await;
    send(&mut other, &event("s1", 5)).await;
    assert!(matches!(recv(&mut other).await, Frame::Error { .. }));
}

#[tokio::test]
async fn offline_host_and_token() {
    let url = start(Config {
        token: Some("t0k".into()),
    })
    .await;
    let (_, f) = connect(&url, Role::Client, "c1", Some("wrong")).await;
    assert!(matches!(
        f,
        Frame::Error {
            code: pi_protocol::ErrorCode::Unauthorized,
            ..
        }
    ));

    let (mut client, _) = connect(&url, Role::Client, "c1", Some("t0k")).await;
    let _ = recv(&mut client).await; // host list
    send(
        &mut client,
        &Frame::Request(Request {
            host_id: "nope".into(),
            req_id: "r9".into(),
            from: None,
            body: Payload::plain(json!({})),
        }),
    )
    .await;
    match recv(&mut client).await {
        Frame::Error { code, req_id, .. } => {
            assert_eq!(code, pi_protocol::ErrorCode::HostOffline);
            assert_eq!(req_id.as_deref(), Some("r9"));
        }
        f => panic!("{f:?}"),
    }
}
