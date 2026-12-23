/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gspawn_devbroker::console::{command, describe};
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};
use gspawn_protocol::{
    AgentMessage, BrokerMessage, Call, EndReason, Event, Hello, PROTOCOL_VERSION, Request, Server,
    ServerSpec, ServerState, ServerStatus,
};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const WAIT: Duration = Duration::from_secs(5);

async fn start() -> DevBroker {
    DevBroker::start(DevBrokerOptions::default()).await.unwrap()
}

#[tokio::test]
async fn help_and_unknown_commands_print_the_commands() {
    let broker = start().await;
    for line in ["help", "frobnicate", "list", "agents extra"] {
        let out = command(&broker, line).await;
        assert!(
            out.contains("agents") && out.contains("list <agent_id>"),
            "{line}: {out}"
        );
    }
    assert_eq!(command(&broker, "   ").await, "");
}

#[tokio::test]
async fn agents_says_when_none_are_connected() {
    let broker = start().await;
    assert_eq!(command(&broker, "agents").await, "no agents connected");
}

#[tokio::test]
async fn list_for_an_unknown_agent_is_a_one_line_error() {
    let broker = start().await;
    let out = command(&broker, "list agent-9").await;
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.contains("agent-9") && out.contains("not connected"),
        "{out}"
    );
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A fake agent `agent-1`, enrolled and connected to `broker`.
/// Returns its socket and the event lines the broker showed up to its `connected` line.
async fn connect_agent(broker: &DevBroker) -> (Socket, Vec<String>) {
    let mut events = broker.events();
    // reqwest is built without a TLS provider. Installing one twice is harmless.
    // ring's default_provider is deprecated for lacking post-quantum groups, which plain HTTP does not need.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::new();
    let issued: Value = client
        .post(format!("http://{}/enroll", broker.addr()))
        .json(&json!({"token": "t0ken"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut request = format!("ws://{}/agent", broker.addr())
        .into_client_request()
        .unwrap();
    let bearer = format!("Bearer {}", issued["credential"].as_str().unwrap());
    request
        .headers_mut()
        .insert("Authorization", HeaderValue::from_str(&bearer).unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let hello = AgentMessage::Hello(Hello {
        protocol: PROTOCOL_VERSION,
        agent_id: "agent-1".into(),
        agent_version: "0.1.0".into(),
        arch: "x86_64".into(),
        cores: 2,
        memory_bytes: 1 << 30,
        max_servers: 1,
        packages: vec![],
        servers: vec![],
    });
    socket
        .send(Message::text(serde_json::to_string(&hello).unwrap()))
        .await
        .unwrap();
    let mut lines = vec![];
    while !lines.iter().any(|l: &String| l.starts_with("connected")) {
        lines.push(describe(
            &timeout(WAIT, events.recv()).await.unwrap().unwrap(),
        ));
    }
    (socket, lines)
}

/// Runs `line` at the console while the fake agent answers the one request it gets
/// with the reply body `result`.
/// Returns what the console printed and the call the agent got.
async fn answered(
    broker: &DevBroker,
    socket: &mut Socket,
    line: &str,
    result: Value,
) -> (String, Call) {
    tokio::join!(command(broker, line), async {
        // Skips the welcome and anything else that is not a request.
        loop {
            let Message::Text(text) = timeout(WAIT, socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            else {
                continue;
            };
            if let BrokerMessage::Request(Request { id, call }) =
                serde_json::from_str(&text).unwrap()
            {
                let reply = json!({"type": "reply", "id": id, "result": result});
                socket.send(Message::text(reply.to_string())).await.unwrap();
                return call;
            }
        }
    })
}

#[tokio::test]
async fn a_connected_agent_is_listed_and_answers_list() {
    let broker = start().await;
    let (mut socket, lines) = connect_agent(&broker).await;
    assert_eq!(lines[0], "enrolled agent-1");
    assert!(
        lines[1].contains("agent-1") && lines[1].contains("0.1"),
        "{lines:?}"
    );
    assert_eq!(command(&broker, "agents").await, "agent-1");

    let list = json!({"kind": "list", "servers": []});
    let (out, call) = answered(&broker, &mut socket, "list agent-1", list.clone()).await;
    assert_eq!(call, Call::List);
    let shown: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown, list);
    assert!(out.lines().count() > 1, "pretty printed: {out}");
}

#[tokio::test]
async fn describe_names_each_event_kind_on_one_line() {
    let line = describe(&BrokerEvent::Disconnected {
        agent_id: "agent-1".into(),
    });
    assert_eq!(line, "disconnected agent-1");
}

#[test]
fn an_agent_event_is_printed_with_its_details_and_escaped_text() {
    let event = BrokerEvent::Agent {
        agent_id: "agent-1".into(),
        event: Event::ServerState {
            server: Server {
                spec: ServerSpec {
                    name: "srv-1".into(),
                    package: "openarena:1".into(),
                    settings: Default::default(),
                    max_lifetime_secs: None,
                },
                status: ServerStatus {
                    state: ServerState::Failed,
                    address: None,
                    port: None,
                    reason: Some(EndReason::StartTimeout),
                    message: Some("late".into()),
                    exit_code: Some(1),
                    log_tail: Some(vec!["one".into(), "\u{1b}[2Jtwo\nthree".into()]),
                    container_id: None,
                },
            },
        },
    };
    assert_eq!(
        describe(&event),
        "agent-1: srv-1 is failed\n  reason: start_timeout\n  message: late\n  exit_code: 1\n  log: one\n  log: \\u{1b}[2Jtwo\\nthree"
    );
}
