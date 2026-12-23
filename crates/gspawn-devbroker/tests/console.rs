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

#[tokio::test]
async fn the_help_lists_logs_purge_and_the_lifetime() {
    let out = command(&start().await, "help").await;
    for usage in [
        "logs <agent_id> <name> [lines]",
        "purge <agent_id> <name>",
        "--lifetime <secs>",
    ] {
        assert!(out.contains(usage), "{usage}: {out}");
    }
}

#[tokio::test]
async fn logs_asks_for_the_lines_it_names() {
    let broker = start().await;
    let (mut socket, _) = connect_agent(&broker).await;
    let logs = json!({"kind": "logs", "lines": ["one", "\u{1b}[2Jtwo"]});
    let (out, call) = answered(&broker, &mut socket, "logs agent-1 s", logs.clone()).await;
    assert_eq!(
        call,
        Call::Logs {
            name: "s".into(),
            lines: None
        }
    );
    // One line per log line, each made safe to print.
    assert_eq!(out, "one\n\\u{1b}[2Jtwo");
    let none = json!({"kind": "logs", "lines": []});
    let (out, call) = answered(&broker, &mut socket, "logs agent-1 s 200", none).await;
    assert_eq!(out, "no log lines");
    assert_eq!(
        call,
        Call::Logs {
            name: "s".into(),
            lines: Some(200)
        }
    );
}

#[tokio::test]
async fn logs_with_a_count_that_is_not_a_number_prints_the_usage() {
    let broker = start().await;
    for line in [
        "logs agent-1 s x",
        "logs agent-1 s -1",
        "logs agent-1 s 1 2",
        "logs agent-1",
    ] {
        let out = command(&broker, line).await;
        assert!(
            out.contains("logs <agent_id> <name> [lines]"),
            "{line}: {out}"
        );
    }
}

#[tokio::test]
async fn purge_asks_for_the_server() {
    let broker = start().await;
    let (mut socket, _) = connect_agent(&broker).await;
    let (out, call) = answered(
        &broker,
        &mut socket,
        "purge agent-1 s",
        json!({"kind": "purge"}),
    )
    .await;
    assert_eq!(call, Call::Purge { name: "s".into() });
    let shown: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown, json!({"kind": "purge"}));
}

#[tokio::test]
async fn spawn_takes_a_lifetime_alone_and_next_to_settings() {
    let broker = start().await;
    let (mut socket, _) = connect_agent(&broker).await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("oa.cfg");
    std::fs::write(&config, "map oa_dm1\n").unwrap();
    let config = config.display();
    let reply = json!({"kind": "stop"});
    for (options, settings) in [
        ("--lifetime 600", vec![]),
        ("--set dedicated 2 --lifetime 600", vec![("dedicated", "2")]),
        ("--lifetime 600 --set dedicated 2", vec![("dedicated", "2")]),
    ] {
        let line = format!("spawn agent-1 s gspawn-openarena:1 {config} {options}");
        let (_, call) = answered(&broker, &mut socket, &line, reply.clone()).await;
        let Call::Spawn { spec } = call else {
            panic!("{options}: expected a spawn, got {call:?}");
        };
        assert_eq!(spec.max_lifetime_secs, Some(600), "{options}");
        let settings = settings
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        assert_eq!(spec.settings, settings, "{options}");
    }
}

#[tokio::test]
async fn spawn_with_a_bad_lifetime_prints_the_usage() {
    let broker = start().await;
    for options in ["--lifetime", "--lifetime x", "--lifetime 60 --lifetime 70"] {
        let line = format!("spawn agent-1 s gspawn-openarena:1 /nonexistent {options}");
        let out = command(&broker, &line).await;
        assert!(out.contains("--lifetime <secs>"), "{options}: {out}");
    }
}
