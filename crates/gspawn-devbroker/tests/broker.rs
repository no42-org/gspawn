/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions, RequestError};
use gspawn_protocol::{
    AgentMessage, BrokerMessage, CLOSE_PROTOCOL_MISMATCH, CLOSE_REASON_PROTOCOL_MISMATCH,
    CLOSE_REASON_UNAUTHORIZED, CLOSE_UNAUTHORIZED, Hello, Outcome, PROTOCOL_VERSION,
    ProtocolVersion, Reply, ReplyBody,
};
use serde_json::{Value, json};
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
        listen: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.into(),
        tls: None,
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
        BrokerMessage::Welcome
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

async fn close_frame(socket: &mut Socket) -> (u16, String) {
    loop {
        match timeout(WAIT, socket.next()).await.unwrap() {
            Some(Ok(Message::Close(Some(frame)))) => {
                return (frame.code.into(), frame.reason.to_string());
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
    assert_eq!(
        close_frame(&mut socket).await,
        (CLOSE_UNAUTHORIZED, CLOSE_REASON_UNAUTHORIZED.into())
    );
    let mut socket = connect(broker.addr(), Some("bogus")).await;
    assert_eq!(
        close_frame(&mut socket).await,
        (CLOSE_UNAUTHORIZED, CLOSE_REASON_UNAUTHORIZED.into())
    );
}

#[tokio::test]
async fn hello_with_major_1_is_closed_with_4000() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = connect(broker.addr(), Some(&credential)).await;
    let future = ProtocolVersion { major: 1, minor: 0 };
    socket.send(hello(&id, future)).await.unwrap();
    assert_eq!(
        close_frame(&mut socket).await,
        (
            CLOSE_PROTOCOL_MISMATCH,
            CLOSE_REASON_PROTOCOL_MISMATCH.into()
        )
    );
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
    assert_eq!(
        close_frame(&mut socket).await,
        (CLOSE_UNAUTHORIZED, CLOSE_REASON_UNAUTHORIZED.into())
    );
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

#[tokio::test]
async fn request_returns_the_reply_with_the_same_id() {
    let broker = start().await;
    let (id, credential) = enrolled(broker.addr()).await;
    let mut socket = welcomed(broker.addr(), &id, &credential).await;

    let agent = tokio::spawn(async move {
        let BrokerMessage::List { id } = next_broker_message(&mut socket).await else {
            panic!("expected list");
        };
        socket.send(empty_list(id)).await.unwrap();
        socket
    });
    let outcome = broker
        .request("agent-1", |id| BrokerMessage::List { id })
        .await
        .unwrap();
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
    let result = broker
        .request("agent-1", |id| BrokerMessage::List { id })
        .await;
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
    let (result, _) = tokio::join!(
        broker.request("agent-1", |id| BrokerMessage::List { id }),
        async {
            next_broker_message(&mut socket).await;
            broker.disconnect("agent-1");
        }
    );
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

#[tokio::test]
async fn tls_is_not_supported_yet() {
    let result = DevBroker::start(DevBrokerOptions {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.into(),
        tls: Some(gspawn_devbroker::TlsFiles {
            cert: "c".into(),
            key: "k".into(),
        }),
    })
    .await;
    assert_eq!(
        result.err().unwrap().kind(),
        std::io::ErrorKind::Unsupported
    );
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
