/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gspawn_devbroker::console::command;
use gspawn_devbroker::testing::TestPki;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions, RequestError, TlsFiles};
use gspawn_protocol::{
    AccountLinkOffer, AccountLinkState, AgentMessage, BrokerMessage, Call, CloseReason, ErrorCode,
    Event, Outcome, PROTOCOL_VERSION, ProtocolError, ProtocolVersion, RegistryLogin, Reply,
    ReplyBody, Request, Server, ServerSpec, ServerState, ServerStatus, Spawn, Welcome,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::broadcast::Receiver;
use tokio::time::timeout;

#[allow(dead_code)]
mod common;
use common::{Socket, client, connect, hello};
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "dev-token";
const WAIT: Duration = Duration::from_secs(5);

async fn start() -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        ..Default::default()
    })
    .await
    .unwrap()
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
            protocol: Some(PROTOCOL_VERSION),
            registry_logins: vec![],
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

fn login() -> RegistryLogin {
    RegistryLogin {
        registry: "registry.test".into(),
        username: "robot".into(),
        password: "s3cret".into(),
    }
}

#[tokio::test]
async fn every_welcome_carries_the_configured_logins() {
    let broker = DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        registry_logins: vec![login()],
        ..Default::default()
    })
    .await
    .unwrap();
    let (id, credential) = enrolled(broker.addr()).await;
    for _ in 0..2 {
        let mut socket = connect(broker.addr(), Some(&credential)).await;
        socket.send(hello(&id, PROTOCOL_VERSION)).await.unwrap();
        assert_eq!(
            next_broker_message(&mut socket).await,
            BrokerMessage::Welcome(Welcome {
                protocol: Some(PROTOCOL_VERSION),
                registry_logins: vec![login()],
            })
        );
    }
}

#[tokio::test]
async fn a_welcome_has_no_logins_member_by_default() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = connect(broker.addr(), Some(&credential)).await;
    socket.send(hello(&id, PROTOCOL_VERSION)).await.unwrap();
    let Message::Text(text) = timeout(WAIT, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected text");
    };
    let frame: Value = serde_json::from_str(&text).unwrap();
    assert!(frame.get("registry_logins").is_none(), "{frame}");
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

fn server(name: &str, state: ServerState) -> Server {
    Server {
        spec: ServerSpec {
            name: name.into(),
            package: "openarena:1".into(),
            settings: Default::default(),
            max_lifetime_secs: None,
            port: None,
        },
        status: ServerStatus {
            state,
            address: None,
            port: None,
            reason: None,
            message: None,
            exit_code: None,
            log_tail: None,
            container_id: None,
        },
    }
}

#[tokio::test]
async fn an_agent_event_is_published() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let mut events = broker.events();
    let event = Event::ServerState {
        server: server("srv-1", ServerState::Ready),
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

    let line = format!("spawn agent-1 match-7 openarena:1 {}", path.display());
    let (out, spawn) = tokio::join!(command(&broker, &line), async {
        let BrokerMessage::Request(Request {
            id,
            call: Call::Spawn { spec: spawn },
        }) = next_broker_message(&mut socket).await
        else {
            panic!("expected spawn");
        };
        let reply = AgentMessage::Reply(Reply {
            id,
            outcome: Outcome::Result(ReplyBody::Spawn {
                server: server(&spawn.name, ServerState::Fetching),
            }),
        });
        socket
            .send(Message::text(serde_json::to_string(&reply).unwrap()))
            .await
            .unwrap();
        spawn
    });
    let Spawn {
        name,
        package,
        settings,
        config: sent,
        max_lifetime_secs,
        port,
    } = spawn;
    assert!(settings.is_empty());
    assert_eq!((max_lifetime_secs, port), (None, None));
    assert_eq!(
        (name.as_str(), package.as_str(), sent.as_str()),
        ("match-7", "openarena:1", config)
    );
    assert!(out.contains("match-7"), "{out}");
}

#[tokio::test]
async fn the_prompt_spawns_with_settings() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.cfg");
    std::fs::write(&path, "map oa_dm1\n").unwrap();

    {
        let line = format!(
            "spawn agent-1 match-7 openarena:1 {} --set dedicated 2 --set fs_game cpma",
            path.display()
        );
        let (out, spawn) = tokio::join!(command(&broker, &line), async {
            let BrokerMessage::Request(Request {
                id,
                call: Call::Spawn { spec: spawn },
            }) = next_broker_message(&mut socket).await
            else {
                panic!("expected spawn");
            };
            let reply = AgentMessage::Reply(Reply {
                id,
                outcome: Outcome::Result(ReplyBody::Spawn {
                    server: server(&spawn.name, ServerState::Fetching),
                }),
            });
            socket
                .send(Message::text(serde_json::to_string(&reply).unwrap()))
                .await
                .unwrap();
            spawn
        });
        assert!(out.contains("match-7"), "{out}");
        assert_eq!(spawn.name, "match-7");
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
            &format!("spawn agent-1 match-7 openarena:1 /nonexistent {tail}"),
        )
        .await;
        assert!(out.starts_with("commands:"), "{tail}: {out}");
    }
}

#[tokio::test]
async fn a_stray_argument_shows_the_help() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.cfg");
    std::fs::write(&path, "map oa_dm1\n").unwrap();
    for stray in ["--file baseoa/zz.pk3 abc", "one two", "m --file a b c d"] {
        let line = format!(
            "spawn agent-1 match-7 openarena:1 {} {stray}",
            path.display()
        );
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
    let line = gspawn_devbroker::console::Describer::default().describe(&event);
    assert!(line.contains("a\\u{7f}\\u{9b}[2Jb"), "{}", &line[..120]);
    assert!(!line.chars().any(char::is_control));
    assert!(line.chars().count() < 25_000);
}

/// A broker that writes the uploads it receives into `dir`.
async fn start_uploads(dir: &Path) -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        uploads: Some(dir.to_owned()),
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn put(url: &str, body: impl Into<reqwest::Body>) -> reqwest::StatusCode {
    client().put(url).body(body).send().await.unwrap().status()
}

/// The next `Uploaded` event.
async fn next_uploaded(events: &mut Receiver<BrokerEvent>) -> BrokerEvent {
    loop {
        let event = next_event(events).await;
        if matches!(event, BrokerEvent::Uploaded { .. }) {
            return event;
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The names in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_put_on_a_ticket_is_written_and_reported() {
    let dir = tempfile::tempdir().unwrap();
    let broker = start_uploads(dir.path()).await;
    let mut events = broker.events();
    let url = broker.upload_url("s-1", "baseoa/games.log").unwrap();
    let ticket = url.as_str().rsplit('/').next().unwrap().to_owned();
    let body: Vec<u8> = (0..8 << 20).map(|i: u32| (i % 251) as u8).collect();

    assert_eq!(put(url.as_str(), body.clone()).await, 200);
    let BrokerEvent::Uploaded {
        server,
        artifact,
        size_bytes,
        sha256,
        path,
    } = next_uploaded(&mut events).await
    else {
        unreachable!()
    };
    assert_eq!(
        (server.as_str(), artifact.as_str()),
        ("s-1", "baseoa/games.log")
    );
    assert_eq!(size_bytes, body.len() as u64);
    assert_eq!(sha256, sha256_hex(&body));
    let name = format!("{ticket}-s-1-baseoa_games.log");
    assert_eq!(path, dir.path().join(&name));
    assert_eq!(std::fs::read(&path).unwrap(), body);
    // No temporary file is left behind.
    assert_eq!(names_in(dir.path()), std::slice::from_ref(&name));

    // A ticket takes another PUT, and the last one wins.
    assert_eq!(put(url.as_str(), "again").await, 200);
    next_uploaded(&mut events).await;
    assert_eq!(std::fs::read(&path).unwrap(), b"again");
    assert_eq!(names_in(dir.path()), [name]);
}

/// The status line of a raw PUT of one byte on `path`, which no URL parser has touched.
async fn raw_put(addr: SocketAddr, path: &str) -> String {
    use tokio::io::AsyncReadExt;
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "PUT {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx"
    );
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(WAIT, tcp.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response.lines().next().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn a_put_without_a_ticket_is_404() {
    let dir = tempfile::tempdir().unwrap();
    let broker = start_uploads(dir.path()).await;
    let url = broker.upload_url("s-1", "server.log").unwrap();
    let (base, ticket) = url.as_str().rsplit_once('/').unwrap();
    let (prefix, token) = base.rsplit_once('/').unwrap();
    let wrong_token = format!("{prefix}/{}/{ticket}", "x".repeat(token.len()));
    let unknown_ticket = format!("{base}/999");
    for url in [wrong_token, unknown_ticket] {
        assert_eq!(put(&url, "x").await, 404, "{url}");
    }
    let dotted = format!("/uploads/{token}/../x");
    assert_eq!(
        raw_put(broker.addr(), &dotted).await,
        "HTTP/1.1 404 Not Found"
    );
    assert!(names_in(dir.path()).is_empty());

    let without = start().await;
    let path = format!("/uploads/{token}/{ticket}");
    let url = format!("http://{}{path}", without.addr());
    assert_eq!(put(&url, "x").await, 404);
    assert!(without.upload_url("s-1", "server.log").is_none());
}

#[tokio::test]
async fn no_part_of_the_request_becomes_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let broker = start_uploads(dir.path()).await;
    let mut events = broker.events();
    let url = broker.upload_url("s-1", "../../etc/passwd").unwrap();
    assert_eq!(put(url.as_str(), "x").await, 200);
    let BrokerEvent::Uploaded { path, .. } = next_uploaded(&mut events).await else {
        unreachable!()
    };
    assert_eq!(path.parent(), Some(dir.path()));
    let ticket = url.as_str().rsplit('/').next().unwrap();
    assert_eq!(
        names_in(dir.path()),
        [format!("{ticket}-s-1-.._.._etc_passwd")]
    );
}

#[tokio::test]
async fn the_upload_url_is_https_when_the_broker_serves_tls() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let uploads = dir.path().join("uploads");
    let broker = DevBroker::start(DevBrokerOptions {
        token: TOKEN.into(),
        tls: Some(TlsFiles {
            cert: pki.server.cert.clone(),
            key: pki.server.key.clone(),
        }),
        uploads: Some(uploads.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let url = broker.upload_url("s-1", "server.log").unwrap();
    let base = format!("https://{}/uploads/", broker.addr());
    assert!(url.as_str().starts_with(&base), "{}", url.as_str());
    let response = tls_client(&pki).put(url.as_str()).body("x").send().await;
    assert_eq!(response.unwrap().status(), 200);
    assert_eq!(names_in(&uploads).len(), 1);

    let plain = tempfile::tempdir().unwrap();
    let broker = start_uploads(plain.path()).await;
    let url = broker.upload_url("s-1", "server.log").unwrap();
    let base = format!("http://{}/uploads/", broker.addr());
    assert!(url.as_str().starts_with(&base), "{}", url.as_str());
}

async fn start_with_link_lifetime(lifetime: Duration) -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        account_link_lifetime: lifetime,
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Asks for an account link as the box `scummbar`.
async fn ask_for_link(addr: SocketAddr) -> AccountLinkOffer {
    let response = client()
        .post(format!("http://{addr}/link"))
        .json(
            &json!({"hostname": "scummbar", "arch": "x86_64", "cores": 2,
                      "memory_bytes": 1 << 30, "agent_version": "0.3.0"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn poll_link(addr: SocketAddr, poll_secret: &str) -> AccountLinkState {
    let response = client()
        .post(format!("http://{addr}/link/poll"))
        .json(&json!({ "poll_secret": poll_secret }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

/// Polls an approved link and returns (agent_id, credential).
async fn poll_enrollment(addr: SocketAddr, poll_secret: &str) -> (String, String) {
    match poll_link(addr, poll_secret).await {
        AccountLinkState::Approved { enrollment, .. } => {
            (enrollment.agent_id, enrollment.credential)
        }
        other => panic!("expected an approved link, got {other:?}"),
    }
}

fn is_link_code(code: &str) -> bool {
    let consonants =
        |part: &str| part.len() == 4 && part.chars().all(|c| "BCDFGHJKLMNPQRSTVWXZ".contains(c));
    code.split_once('-')
        .is_some_and(|(a, b)| consonants(a) && consonants(b))
}

#[tokio::test]
async fn an_account_link_is_pending_until_it_is_approved() {
    let broker = start().await;
    let addr = broker.addr();
    let mut events = broker.events();
    let offer = ask_for_link(addr).await;
    assert!(is_link_code(&offer.code), "{}", offer.code);
    assert_eq!(offer.url, format!("http://{addr}/link/{}", offer.code));
    assert_eq!(offer.expires_in_secs, 600);
    match next_event(&mut events).await {
        BrokerEvent::AccountLinkRequested { code, request } => {
            assert_eq!(
                (code, request.hostname),
                (offer.code.clone(), "scummbar".into())
            );
        }
        other => panic!("expected a link request, got {other:?}"),
    }
    assert_eq!(
        poll_link(addr, &offer.poll_secret).await,
        AccountLinkState::Pending
    );

    assert!(broker.approve_link(&offer.code, "ronny", Some("box-1")));
    let AccountLinkState::Approved {
        enrollment,
        account,
        box_name,
    } = poll_link(addr, &offer.poll_secret).await
    else {
        panic!("the link is not approved");
    };
    assert_eq!((account.as_str(), box_name.as_str()), ("ronny", "box-1"));
    welcomed(addr, &enrollment.agent_id, &enrollment.credential).await;
}

#[tokio::test]
async fn every_credential_of_a_link_works_until_the_agent_connects_with_one() {
    let broker = start().await;
    let addr = broker.addr();
    let offer = ask_for_link(addr).await;
    assert!(broker.approve_link(&offer.code, "ronny", Some("box-1")));
    let (agent_id, stored) = poll_enrollment(addr, &offer.poll_secret).await;
    // A poll the agent gave up on, which reaches the broker late.
    let (late_id, late) = poll_enrollment(addr, &offer.poll_secret).await;
    assert_eq!(agent_id, late_id);
    assert_ne!(stored, late);

    let _agent = welcomed(addr, &agent_id, &stored).await;
    let mut dropped = connect(addr, Some(&late)).await;
    assert_closed_with(&mut dropped, CloseReason::Unauthorized).await;
    assert_eq!(
        poll_link(addr, &offer.poll_secret).await,
        AccountLinkState::Expired
    );
    // The credential the agent uses stays good for its next connection.
    welcomed(addr, &agent_id, &stored).await;
}

#[tokio::test]
async fn a_rejected_link_stays_rejected() {
    let broker = start().await;
    let offer = ask_for_link(broker.addr()).await;
    assert!(broker.reject_link(&offer.code));
    assert!(!broker.approve_link(&offer.code, "ronny", Some("box-1")));
    assert_eq!(
        poll_link(broker.addr(), &offer.poll_secret).await,
        AccountLinkState::Rejected
    );
}

#[tokio::test]
async fn an_account_link_expires() {
    let broker = start_with_link_lifetime(Duration::from_secs(1)).await;
    let offer = ask_for_link(broker.addr()).await;
    assert_eq!(offer.expires_in_secs, 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!broker.approve_link(&offer.code, "ronny", Some("box-1")));
    assert_eq!(
        poll_link(broker.addr(), &offer.poll_secret).await,
        AccountLinkState::Expired
    );
}

#[tokio::test]
async fn an_unknown_poll_secret_is_expired() {
    let broker = start().await;
    assert_eq!(
        poll_link(broker.addr(), "unknown").await,
        AccountLinkState::Expired
    );
}

#[tokio::test]
async fn a_box_linked_without_a_name_gets_its_host_name() {
    let broker = start().await;
    let offer = ask_for_link(broker.addr()).await;
    let answer = command(&broker, &format!("approve {}", offer.code)).await;
    assert_eq!(answer, format!("approved {}", offer.code));
    match poll_link(broker.addr(), &offer.poll_secret).await {
        AccountLinkState::Approved {
            account, box_name, ..
        } => assert_eq!((account.as_str(), box_name.as_str()), ("dev", "scummbar")),
        other => panic!("expected an approved link, got {other:?}"),
    }
}
