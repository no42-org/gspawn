/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gspawn_devbroker::console::command;
use gspawn_devbroker::testing::TestPki;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions, RequestError, TlsFiles};
use gspawn_protocol::{
    AgentMessage, BrokerMessage, Call, CloseReason, ErrorCode, Event, Hello, Outcome,
    PROTOCOL_VERSION, ProtocolError, ProtocolVersion, Reply, ReplyBody, Request, ServerState,
    ServerSummary, Spawn, Welcome,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::broadcast::Receiver;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TOKEN: &str = "dev-token";
const WAIT: Duration = Duration::from_secs(5);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start() -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// reqwest is built without a TLS provider. Installing one twice is harmless.
fn client() -> reqwest::Client {
    // ring's default_provider is deprecated for lacking post-quantum groups, which plain HTTP tests do not need.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::new()
}

async fn enroll(addr: SocketAddr, token: &str) -> reqwest::Response {
    client()
        .post(format!("http://{addr}/enroll"))
        .json(&json!({ "token": token }))
        .send()
        .await
        .unwrap()
}

/// Enrolls and returns (agent_id, credential).
async fn enrolled(addr: SocketAddr) -> (String, String) {
    let body: Value = enroll(addr, TOKEN).await.json().await.unwrap();
    (
        body["agent_id"].as_str().unwrap().into(),
        body["credential"].as_str().unwrap().into(),
    )
}

async fn connect(addr: SocketAddr, credential: Option<&str>) -> Socket {
    let mut request = format!("ws://{addr}/agent").into_client_request().unwrap();
    if let Some(credential) = credential {
        request.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {credential}")).unwrap(),
        );
    }
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

fn hello(agent_id: &str, protocol: ProtocolVersion) -> Message {
    let hello = AgentMessage::Hello(Hello {
        protocol,
        agent_id: agent_id.into(),
        agent_version: "0.1.0".into(),
        arch: "x86_64".into(),
        cores: 2,
        memory_bytes: 1 << 30,
        max_servers: 1,
        games: vec![],
        servers: vec![],
    });
    Message::text(serde_json::to_string(&hello).unwrap())
}

/// Connects, says hello and reads the welcome.
async fn welcomed(addr: SocketAddr, agent_id: &str, credential: &str) -> Socket {
    let mut socket = connect(addr, Some(credential)).await;
    socket
        .send(hello(agent_id, PROTOCOL_VERSION))
        .await
        .unwrap();
    assert_eq!(
        next_broker_message(&mut socket).await,
        BrokerMessage::Welcome(Welcome {
            protocol: Some(PROTOCOL_VERSION)
        })
    );
    socket
}

async fn next_broker_message(socket: &mut Socket) -> BrokerMessage {
    match timeout(WAIT, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected text, got {other:?}"),
    }
}

/// Waits for the close frame and checks it carries `expected`'s code and reason.
async fn assert_closed_with(socket: &mut Socket, expected: CloseReason) {
    loop {
        match timeout(WAIT, socket.next()).await.unwrap() {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(
                    (u16::from(frame.code), frame.reason.as_str()),
                    (expected.code(), expected.as_str())
                );
                return;
            }
            Some(Ok(_)) => {}
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

async fn next_event(events: &mut Receiver<BrokerEvent>) -> BrokerEvent {
    timeout(WAIT, events.recv()).await.unwrap().unwrap()
}

fn empty_list(id: u64) -> Message {
    let reply = AgentMessage::Reply(Reply {
        id,
        outcome: Outcome::Result(ReplyBody::List { servers: vec![] }),
    });
    Message::text(serde_json::to_string(&reply).unwrap())
}

#[tokio::test]
async fn enroll_with_the_right_token_returns_id_and_credential() {
    let broker = start().await;
    let response = enroll(broker.addr(), TOKEN).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["agent_id"], "agent-1");
    let credential = body["credential"].as_str().unwrap();
    assert_eq!(credential.len(), 32);
    assert!(credential.chars().all(|c| c.is_ascii_alphanumeric()));
    let second: Value = enroll(broker.addr(), TOKEN).await.json().await.unwrap();
    assert_eq!(second["agent_id"], "agent-2");
}

#[tokio::test]
async fn enroll_with_a_wrong_token_is_401() {
    let broker = start().await;
    let response = enroll(broker.addr(), "nope").await;
    assert_eq!(response.status(), 401);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body, json!({"error": "invalid token"}));
}

#[tokio::test]
async fn agent_without_credential_is_closed_with_4001() {
    let broker = start().await;
    let mut socket = connect(broker.addr(), None).await;
    assert_closed_with(&mut socket, CloseReason::Unauthorized).await;
    let mut socket = connect(broker.addr(), Some("bogus")).await;
    assert_closed_with(&mut socket, CloseReason::Unauthorized).await;
}

#[tokio::test]
async fn hello_with_major_1_is_closed_with_4000() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = connect(broker.addr(), Some(&credential)).await;
    let future = ProtocolVersion { major: 1, minor: 0 };
    socket.send(hello(&id, future)).await.unwrap();
    assert_closed_with(&mut socket, CloseReason::ProtocolMismatch).await;
}

#[tokio::test]
async fn hello_for_another_agent_id_is_closed_with_4001() {
    let broker = start().await;
    let (_, credential) = enrolled(broker.addr()).await;
    let mut socket = connect(broker.addr(), Some(&credential)).await;
    socket
        .send(hello("agent-99", PROTOCOL_VERSION))
        .await
        .unwrap();
    assert_closed_with(&mut socket, CloseReason::Unauthorized).await;
}

#[tokio::test]
async fn hello_is_answered_with_welcome_and_the_agent_is_listed() {
    let broker = start().await;
    let mut events = broker.events();
    let (id, credential) = enrolled(broker.addr()).await;
    let _socket = welcomed(broker.addr(), &id, &credential).await;
    assert_eq!(broker.agents(), ["agent-1"]);
    assert!(matches!(
        next_event(&mut events).await,
        BrokerEvent::Enrolled { agent_id } if agent_id == "agent-1"
    ));
    assert!(matches!(
        next_event(&mut events).await,
        BrokerEvent::Connected { hello } if hello.agent_id == "agent-1"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_listed_by_the_time_it_reads_the_welcome() {
    let broker = start().await;
    // The race is short and needs a second thread, so try it many times.
    for _ in 0..50 {
        let (id, credential) = enrolled(broker.addr()).await;
        let _socket = welcomed(broker.addr(), &id, &credential).await;
        assert!(broker.agents().contains(&id), "{id} is not listed yet");
    }
}

#[tokio::test]
async fn request_returns_the_reply_with_the_same_id() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;

    let agent = tokio::spawn(async move {
        let BrokerMessage::Request(Request {
            id,
            call: Call::List,
        }) = next_broker_message(&mut socket).await
        else {
            panic!("expected list");
        };
        socket.send(empty_list(id)).await.unwrap();
        socket
    });
    let outcome = broker.request("agent-1", Call::List).await.unwrap();
    assert_eq!(
        outcome,
        Outcome::Result(ReplyBody::List { servers: vec![] })
    );
    agent.await.unwrap();
}

#[tokio::test]
async fn unsolicited_reply_is_emitted_as_an_event() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let mut events = broker.events();
    socket.send(empty_list(42)).await.unwrap();
    assert!(matches!(
        next_event(&mut events).await,
        BrokerEvent::Reply { agent_id, reply } if agent_id == "agent-1" && reply.id == 42
    ));
}

#[tokio::test]
async fn send_raw_delivers_the_text() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    broker.send_raw("agent-1", "not json").await.unwrap();
    let message = timeout(WAIT, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message, Message::text("not json"));
}

#[tokio::test]
async fn request_to_an_unknown_agent_is_not_connected() {
    let broker = start().await;
    let result = broker.request("agent-1", Call::List).await;
    assert_eq!(result, Err(RequestError::NotConnected));
    assert_eq!(
        broker.send_raw("agent-1", "x").await,
        Err(RequestError::NotConnected)
    );
}

#[tokio::test]
async fn disconnect_emits_disconnected_and_empties_agents() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let mut events = broker.events();
    broker.disconnect("agent-1");
    assert!(matches!(
        next_event(&mut events).await,
        BrokerEvent::Disconnected { agent_id } if agent_id == "agent-1"
    ));
    assert!(broker.agents().is_empty());
    // No close frame: the stream ends or errors.
    loop {
        match timeout(WAIT, socket.next()).await.unwrap() {
            Some(Ok(Message::Close(_))) => panic!("broker sent a close frame"),
            Some(Ok(_)) => {}
            _ => break,
        }
    }
}

#[tokio::test]
async fn pending_request_fails_when_the_agent_disconnects() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let (result, _) = tokio::join!(broker.request("agent-1", Call::List), async {
        next_broker_message(&mut socket).await;
        broker.disconnect("agent-1");
    });
    assert_eq!(result, Err(RequestError::Disconnected));
}

#[tokio::test]
async fn a_second_connection_replaces_the_first() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut first = welcomed(broker.addr(), &id, &credential).await;
    let mut second = welcomed(broker.addr(), &id, &credential).await;
    assert_eq!(broker.agents(), ["agent-1"]);
    while let Some(Ok(_)) = timeout(WAIT, first.next()).await.unwrap() {}
    broker.send_raw("agent-1", "hi").await.unwrap();
    let message = timeout(WAIT, second.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message, Message::text("hi"));
    assert_eq!(broker.agents(), ["agent-1"]);
}

#[tokio::test]
async fn pause_frees_the_port_and_drops_agents_and_resume_keeps_credentials() {
    let broker = start().await;
    let addr = broker.addr();
    let (id, credential) = enrolled(addr).await;
    let mut socket = welcomed(addr, &id, &credential).await;

    broker.pause().await;
    assert!(TcpStream::connect(addr).await.is_err());
    while let Some(Ok(_)) = timeout(WAIT, socket.next()).await.unwrap() {}
    assert!(broker.agents().is_empty());

    broker.resume().await.unwrap();
    assert_eq!(broker.addr(), addr);
    let _socket = welcomed(addr, &id, &credential).await;
    assert_eq!(broker.agents(), ["agent-1"]);
}

async fn start_tls(pki: &TestPki) -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        tls: Some(TlsFiles {
            cert: pki.server.cert.clone(),
            key: pki.server.key.clone(),
        }),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// A client that trusts only the test CA.
fn tls_client(pki: &TestPki) -> reqwest::Client {
    let _ = client();
    let ca = reqwest::Certificate::from_pem(&std::fs::read(&pki.ca_cert).unwrap()).unwrap();
    reqwest::Client::builder()
        .tls_certs_only([ca])
        .build()
        .unwrap()
}

async fn tls_enroll(client: &reqwest::Client, port: u16) -> reqwest::Result<reqwest::Response> {
    client
        .post(format!("https://localhost:{port}/enroll"))
        .json(&json!({ "token": TOKEN }))
        .send()
        .await
}

#[tokio::test]
async fn a_tls_broker_answers_an_https_enroll() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let broker = start_tls(&pki).await;
    let response = tls_enroll(&tls_client(&pki), broker.addr().port())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["agent_id"], "agent-1");
}

#[tokio::test]
async fn a_failed_handshake_ends_only_its_own_connection() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let broker = start_tls(&pki).await;
    let mut junk = TcpStream::connect(broker.addr()).await.unwrap();
    junk.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    // A silent client holds its connection open without finishing a handshake.
    let _silent = TcpStream::connect(broker.addr()).await.unwrap();
    let response = timeout(WAIT, tls_enroll(&tls_client(&pki), broker.addr().port()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn pause_and_resume_work_for_a_tls_broker() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let broker = start_tls(&pki).await;
    let port = broker.addr().port();
    let client = tls_client(&pki);
    assert_eq!(tls_enroll(&client, port).await.unwrap().status(), 200);
    broker.pause().await;
    // Either the pooled connection is dead or the reconnect is refused.
    assert!(tls_enroll(&client, port).await.is_err());
    broker.resume().await.unwrap();
    let response = timeout(WAIT, tls_enroll(&tls_client(&pki), port))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn unusable_tls_files_are_invalid_input_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let garbage = dir.path().join("garbage.pem");
    std::fs::write(&garbage, "hello").unwrap();
    let missing = dir.path().join("missing.pem");
    let cases = [
        (missing.clone(), pki.server.key.clone(), missing.clone()),
        (garbage.clone(), pki.server.key.clone(), garbage.clone()),
        (pki.server.cert.clone(), missing.clone(), missing.clone()),
        (pki.server.cert.clone(), garbage.clone(), garbage.clone()),
    ];
    for (cert, key, named) in cases {
        let err = DevBroker::start(DevBrokerOptions {
            token: TOKEN.into(),
            tls: Some(TlsFiles { cert, key }),
            ..Default::default()
        })
        .await
        .err()
        .expect("start fails");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
        assert!(err.to_string().contains(named.to_str().unwrap()), "{err}");
    }
}

#[tokio::test]
async fn pause_cuts_connections_a_client_already_holds() {
    let broker = start().await;
    let addr = broker.addr();
    let client = client();
    let enroll = || async {
        client
            .post(format!("http://{addr}/enroll"))
            .json(&json!({ "token": TOKEN }))
            .send()
            .await
    };
    assert_eq!(enroll().await.unwrap().status(), 200);
    broker.pause().await;
    // Either the pooled connection is dead or the reconnect is refused.
    assert!(enroll().await.is_err());
}

fn summary(server_id: &str, state: ServerState) -> ServerSummary {
    ServerSummary {
        server_id: server_id.into(),
        label: "match-1".into(),
        game: "openarena".into(),
        state,
        address: None,
        port: None,
        reason: None,
        message: None,
        exit_code: None,
        log_tail: None,
        container_id: None,
    }
}

#[tokio::test]
async fn an_agent_event_is_published() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let mut events = broker.events();
    let event = Event::ServerState {
        server: summary("srv-1", ServerState::Ready),
    };
    let frame = serde_json::to_string(&AgentMessage::Event(event.clone())).unwrap();
    socket.send(Message::text(frame)).await.unwrap();
    match next_event(&mut events).await {
        BrokerEvent::Agent {
            agent_id,
            event: got,
        } => {
            assert_eq!((agent_id.as_str(), got), ("agent-1", event));
        }
        other => panic!("expected an agent event, got {other:?}"),
    }
}

#[tokio::test]
async fn a_reply_for_another_agents_request_is_not_delivered() {
    let broker = DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        request_timeout: Duration::from_millis(200),
        ..Default::default()
    })
    .await
    .unwrap();
    let (first_id, first_credential) = enrolled(broker.addr()).await;
    let (second_id, second_credential) = enrolled(broker.addr()).await;
    let mut first = welcomed(broker.addr(), &first_id, &first_credential).await;
    let mut second = welcomed(broker.addr(), &second_id, &second_credential).await;
    let mut events = broker.events();

    let (result, _) = tokio::join!(broker.request("agent-1", Call::List), async {
        let BrokerMessage::Request(request) = next_broker_message(&mut first).await else {
            panic!("expected a request");
        };
        second.send(empty_list(request.id)).await.unwrap();
    });
    assert_eq!(result, Err(RequestError::Timeout));
    // The reply is still reported, as the agent that sent it.
    assert!(matches!(
        next_event(&mut events).await,
        BrokerEvent::Reply { agent_id, .. } if agent_id == "agent-2"
    ));
}

#[tokio::test]
async fn an_unreadable_frame_is_published_as_dropped() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let mut events = broker.events();
    for frame in [
        "not json at all s3cret",
        r#"{"type":"from_the_future","note":"s3cret"}"#,
    ] {
        socket.send(Message::text(frame)).await.unwrap();
        match next_event(&mut events).await {
            BrokerEvent::Dropped { agent_id, why } => {
                assert_eq!(agent_id, "agent-1");
                assert!(!why.is_empty() && !why.contains("s3cret"), "{why}");
            }
            other => panic!("expected Dropped, got {other:?}"),
        }
    }
    // The connection stays up.
    assert_eq!(broker.agents(), ["agent-1"]);
}

#[tokio::test]
async fn a_wrong_credential_is_published_as_rejected() {
    let broker = start().await;
    let mut events = broker.events();
    let mut socket = connect(broker.addr(), Some("bogus")).await;
    assert_closed_with(&mut socket, CloseReason::Unauthorized).await;
    assert!(matches!(
        next_event(&mut events).await,
        BrokerEvent::Rejected { why } if why == CloseReason::Unauthorized.as_str()
    ));
}

#[tokio::test]
async fn a_wrong_enrollment_token_is_published_as_rejected() {
    let broker = start().await;
    let mut events = broker.events();
    assert_eq!(enroll(broker.addr(), "nope").await.status(), 401);
    assert!(matches!(
        next_event(&mut events).await,
        BrokerEvent::Rejected { why } if why == "401"
    ));
}

#[tokio::test]
async fn a_request_times_out_after_the_configured_time() {
    let broker = DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        request_timeout: Duration::from_millis(200),
        ..Default::default()
    })
    .await
    .unwrap();
    let (id, credential) = enrolled(broker.addr()).await;
    let _socket = welcomed(broker.addr(), &id, &credential).await;
    let started = std::time::Instant::now();
    let result = broker.request("agent-1", Call::List).await;
    assert_eq!(result, Err(RequestError::Timeout));
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(200), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
}

#[tokio::test]
async fn the_prompt_spawns_from_a_config_file() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.cfg");
    let config = "set sv_hostname \"a match\"\nset g_gametype 0\n";
    std::fs::write(&path, config).unwrap();

    let line = format!("spawn agent-1 openarena {} match-7", path.display());
    let (out, spawn) = tokio::join!(command(&broker, &line), async {
        let BrokerMessage::Request(Request {
            id,
            call: Call::Spawn(spawn),
        }) = next_broker_message(&mut socket).await
        else {
            panic!("expected spawn");
        };
        let reply = AgentMessage::Reply(Reply {
            id,
            outcome: Outcome::Result(ReplyBody::Spawn {
                server_id: "srv-1".into(),
            }),
        });
        socket
            .send(Message::text(serde_json::to_string(&reply).unwrap()))
            .await
            .unwrap();
        spawn
    });
    let Spawn {
        request_key,
        label,
        game,
        config: sent,
        files,
        settings,
    } = spawn;
    assert!(files.is_empty() && settings.is_empty());
    assert_eq!(
        (label.as_str(), game.as_str(), sent.as_str()),
        ("match-7", "openarena", config)
    );
    assert!(!request_key.is_empty());
    assert!(out.contains("srv-1"), "{out}");
}

#[tokio::test]
async fn the_prompt_spawns_with_files() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.cfg");
    std::fs::write(&path, "map oa_dm1\n").unwrap();
    let sha = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    let url = "http://127.0.0.1:1/s3cret/zz.pk3";

    // With a label and without one.
    for label in ["match-7 ", ""] {
        let line = format!(
            "spawn agent-1 openarena {} {label}--file baseoa/zz.pk3 {sha} {url} --file baseoa/yy.pk3 {sha} {url}",
            path.display()
        );
        let (out, spawn) = tokio::join!(command(&broker, &line), async {
            let BrokerMessage::Request(Request {
                id,
                call: Call::Spawn(spawn),
            }) = next_broker_message(&mut socket).await
            else {
                panic!("expected spawn");
            };
            let reply = AgentMessage::Reply(Reply {
                id,
                outcome: Outcome::Result(ReplyBody::Spawn {
                    server_id: "srv-1".into(),
                }),
            });
            socket
                .send(Message::text(serde_json::to_string(&reply).unwrap()))
                .await
                .unwrap();
            spawn
        });
        assert_eq!(spawn.label, label.trim());
        let named: Vec<_> = spawn
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.sha256.as_str(), f.url.as_str()))
            .collect();
        assert_eq!(
            named,
            [("baseoa/zz.pk3", sha, url), ("baseoa/yy.pk3", sha, url)]
        );
        assert!(out.contains("srv-1") && !out.contains("s3cret"), "{out}");
    }
}

#[tokio::test]
async fn the_prompt_spawns_with_settings() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.cfg");
    std::fs::write(&path, "map oa_dm1\n").unwrap();
    let sha = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    let url = "http://127.0.0.1:1/s3cret/zz.pk3";

    // With a label and without one. Settings and files in any order.
    for label in ["match-7 ", ""] {
        let line = format!(
            "spawn agent-1 openarena {} {label}--set dedicated 2 --file baseoa/zz.pk3 {sha} {url} --set fs_game cpma",
            path.display()
        );
        let (out, spawn) = tokio::join!(command(&broker, &line), async {
            let BrokerMessage::Request(Request {
                id,
                call: Call::Spawn(spawn),
            }) = next_broker_message(&mut socket).await
            else {
                panic!("expected spawn");
            };
            let reply = AgentMessage::Reply(Reply {
                id,
                outcome: Outcome::Result(ReplyBody::Spawn {
                    server_id: "srv-1".into(),
                }),
            });
            socket
                .send(Message::text(serde_json::to_string(&reply).unwrap()))
                .await
                .unwrap();
            spawn
        });
        assert!(out.contains("srv-1"), "{out}");
        assert_eq!(spawn.label, label.trim());
        assert_eq!(spawn.files.len(), 1);
        let settings: Vec<(&str, &str)> = spawn
            .settings
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(settings, [("dedicated", "2"), ("fs_game", "cpma")]);
    }
}

#[tokio::test]
async fn a_set_argument_with_a_missing_value_shows_the_help() {
    let broker = start().await;
    for tail in [
        "--set dedicated",
        "--set",
        "match-7 extra --set dedicated 2",
        "--set dedicated 1 --set dedicated 2",
    ] {
        let out = command(
            &broker,
            &format!("spawn agent-1 openarena /nonexistent {tail}"),
        )
        .await;
        assert!(out.starts_with("commands:"), "{tail}: {out}");
    }
}

#[tokio::test]
async fn a_file_argument_with_a_missing_value_shows_the_help() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.cfg");
    std::fs::write(&path, "map oa_dm1\n").unwrap();
    for files in [
        "--file baseoa/zz.pk3 abc",
        "--file",
        "one two",
        "m --file a b c d",
    ] {
        let line = format!("spawn agent-1 openarena {} {files}", path.display());
        let out = command(&broker, &line).await;
        assert!(out.starts_with("commands:"), "{line}: {out}");
    }
}

/// An agent that answers its next request with an error whose message is `message`.
async fn answer_with_error(socket: &mut Socket, message: String) {
    let BrokerMessage::Request(request) = next_broker_message(socket).await else {
        panic!("expected a request");
    };
    let reply = AgentMessage::Reply(Reply {
        id: request.id,
        outcome: Outcome::Error(ProtocolError {
            code: ErrorCode::Internal,
            message,
        }),
    });
    socket
        .send(Message::text(serde_json::to_string(&reply).unwrap()))
        .await
        .unwrap();
}

#[tokio::test]
async fn reply_text_at_the_prompt_is_escaped_and_capped() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    // DEL, a C1 control (CSI) and a long tail.
    let message = format!("a\u{7f}\u{9b}[2Jb{}", "x".repeat(50_000));

    let (out, _) = tokio::join!(
        command(&broker, "stop agent-1 srv-1"),
        answer_with_error(&mut socket, message.clone())
    );
    assert!(out.contains("a\\u{7f}\\u{9b}[2Jb"), "{}", &out[..200]);
    assert!(out.lines().count() > 1, "pretty output keeps its lines");
    assert!(!out.chars().any(|c| c.is_control() && c != '\n'));
    assert!(out.chars().count() < 25_000, "{}", out.chars().count());
}

#[test]
fn a_reply_event_is_escaped_and_capped_when_described() {
    let event = BrokerEvent::Reply {
        agent_id: "agent-1".into(),
        reply: Reply {
            id: 1,
            outcome: Outcome::Error(ProtocolError {
                code: ErrorCode::Internal,
                message: format!("a\u{7f}\u{9b}[2Jb{}", "x".repeat(50_000)),
            }),
        },
    };
    let line = gspawn_devbroker::console::describe(&event);
    assert!(line.contains("a\\u{7f}\\u{9b}[2Jb"), "{}", &line[..120]);
    assert!(!line.chars().any(char::is_control));
    assert!(line.chars().count() < 25_000);
}
