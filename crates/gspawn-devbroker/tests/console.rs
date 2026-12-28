/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gspawn_devbroker::console::{Describer, command};
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};
use gspawn_protocol::{
    AgentMessage, BrokerMessage, Call, EndReason, Event, Hello, PROTOCOL_VERSION, Request, Server,
    ServerSpec, ServerState, ServerStatus, UploadOutcome,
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
    let mut describer = Describer::default();
    let mut lines = vec![];
    while !lines.iter().any(|l: &String| l.starts_with("connected")) {
        lines.push(describer.describe(&timeout(WAIT, events.recv()).await.unwrap().unwrap()));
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
    let line = Describer::default().describe(&BrokerEvent::Disconnected {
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
                    port: None,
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
        Describer::default().describe(&event),
        "agent-1: srv-1 is failed\n  reason: start_timeout\n  message: late\n  exit_code: 1\n  log: one\n  log: \\u{1b}[2Jtwo\\nthree"
    );
}

#[tokio::test]
async fn the_help_lists_logs_purge_the_lifetime_and_the_port() {
    let out = command(&start().await, "help").await;
    for usage in [
        "logs <agent_id> <name> [lines]",
        "purge <agent_id> <name>",
        "--lifetime <secs>",
        "--port <port>",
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
async fn spawn_takes_a_port_alone_and_next_to_other_options() {
    let broker = start().await;
    let (mut socket, _) = connect_agent(&broker).await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("oa.cfg");
    std::fs::write(&config, "map oa_dm1\n").unwrap();
    let config = config.display();
    for (options, lifetime, settings) in [
        ("--port 27965", None, 0),
        ("--lifetime 0 --port 27965 --set dedicated 2", Some(0), 1),
    ] {
        let line = format!("spawn agent-1 s gspawn-openarena:1 {config} {options}");
        let reply = json!({"kind": "stop"});
        let (_, call) = answered(&broker, &mut socket, &line, reply).await;
        let Call::Spawn { spec } = call else {
            panic!("{options}: expected a spawn, got {call:?}");
        };
        assert_eq!(spec.port, Some(27965), "{options}");
        assert_eq!(spec.max_lifetime_secs, lifetime, "{options}");
        assert_eq!(spec.settings.len(), settings, "{options}");
    }
}

#[tokio::test]
async fn spawn_with_a_bad_port_prints_the_usage() {
    let broker = start().await;
    for options in ["--port", "--port x", "--port 70000", "--port 1 --port 2"] {
        let line = format!("spawn agent-1 s gspawn-openarena:1 /nonexistent {options}");
        let out = command(&broker, &line).await;
        assert!(out.contains("--port <port>"), "{options}: {out}");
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

/// A broker that writes uploads into `dir`.
async fn start_uploads(dir: &std::path::Path) -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        uploads: Some(dir.to_owned()),
        ..Default::default()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn the_help_lists_artifacts_and_upload() {
    let out = command(&start().await, "help").await;
    for usage in [
        "artifacts <agent_id> <name>",
        "upload <agent_id> <name> <artifact>",
    ] {
        assert!(out.contains(usage), "{usage}: {out}");
    }
}

#[tokio::test]
async fn artifacts_prints_one_line_per_artifact() {
    let broker = start().await;
    let (mut socket, _) = connect_agent(&broker).await;
    let sha = "ab".repeat(32);
    let listing = json!({"kind": "artifacts", "artifacts": [
        {"name": "baseoa/games.log", "size_bytes": 0, "sha256": sha},
        {"name": "server.log", "size_bytes": 1234, "sha256": sha},
    ]});
    let (out, call) = answered(&broker, &mut socket, "artifacts agent-1 s", listing).await;
    assert_eq!(call, Call::Artifacts { name: "s".into() });
    assert_eq!(
        out,
        format!("baseoa/games.log  0 bytes  sha256 {sha}\nserver.log  1234 bytes  sha256 {sha}")
    );

    let more = json!({"kind": "artifacts", "more": true, "artifacts": [
        {"name": "a\u{1b}[2J", "size_bytes": 1, "sha256": sha},
    ]});
    let (out, _) = answered(&broker, &mut socket, "artifacts agent-1 s", more).await;
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert_eq!(lines[0], format!("a\\u{{1b}}[2J  1 bytes  sha256 {sha}"));
    assert!(lines[1].contains("more"), "{out}");

    let none = json!({"kind": "artifacts", "artifacts": []});
    let (out, _) = answered(&broker, &mut socket, "artifacts agent-1 s", none).await;
    assert_eq!(out, "no artifacts");
}

#[tokio::test]
async fn upload_without_an_uploads_directory_says_so_and_sends_nothing() {
    let broker = start().await;
    let (mut socket, _) = connect_agent(&broker).await;
    let out = command(&broker, "upload agent-1 s server.log").await;
    assert!(out.contains("--uploads"), "{out}");
    // The next request the agent gets is the list, not an upload.
    let (_, call) = answered(
        &broker,
        &mut socket,
        "list agent-1",
        json!({"kind": "list", "servers": []}),
    )
    .await;
    assert_eq!(call, Call::List);
}

#[tokio::test]
async fn upload_sends_a_url_of_this_broker_and_never_prints_it() {
    let dir = tempfile::tempdir().unwrap();
    let broker = start_uploads(dir.path()).await;
    let (mut socket, _) = connect_agent(&broker).await;
    let line = "upload agent-1 s baseoa/games.log";
    let (out, call) = answered(&broker, &mut socket, line, json!({"kind": "upload"})).await;
    let Call::Upload {
        name,
        artifact,
        url,
    } = call
    else {
        panic!("expected an upload, got {call:?}");
    };
    assert_eq!(
        (name.as_str(), artifact.as_str()),
        ("s", "baseoa/games.log")
    );
    let base = format!("http://{}/uploads/", broker.addr());
    assert!(url.as_str().starts_with(&base));
    assert!(!out.contains("/uploads/"), "{out}");
    let shown: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown, json!({"kind": "upload"}));

    for line in ["upload agent-1 s", "upload agent-1 s a b"] {
        assert!(
            command(&broker, line).await.contains("upload <agent_id>"),
            "{line}"
        );
    }
}

fn upload_done(outcome: UploadOutcome) -> BrokerEvent {
    BrokerEvent::Agent {
        agent_id: "agent-1".into(),
        event: Event::UploadDone {
            name: "s".into(),
            artifact: "baseoa/games.log".into(),
            outcome,
        },
    }
}

fn sent(sha256: &str) -> BrokerEvent {
    upload_done(UploadOutcome::Sent {
        size_bytes: 12,
        sha256: sha256.into(),
    })
}

fn uploaded(sha256: &str) -> BrokerEvent {
    BrokerEvent::Uploaded {
        server: "s".into(),
        artifact: "baseoa/games.log".into(),
        size_bytes: 12,
        sha256: sha256.into(),
        path: "/tmp/up/1-s-baseoa_games.log".into(),
    }
}

#[test]
fn upload_done_names_the_server_the_artifact_and_the_outcome() {
    let mut describer = Describer::default();
    let sha = "ab".repeat(32);
    assert_eq!(
        describer.describe(&sent(&sha)),
        format!("agent-1: s sent baseoa/games.log: 12 bytes, sha256 {sha}")
    );
    let failed = upload_done(UploadOutcome::Failed {
        error: "the receiver answered 404".into(),
    });
    assert_eq!(
        describer.describe(&failed),
        "agent-1: s failed to send baseoa/games.log: the receiver answered 404"
    );
}

#[test]
fn a_received_file_is_compared_with_the_reported_sha256() {
    let same = "ab".repeat(32);
    let other = "cd".repeat(32);
    let received = format!(
        "received baseoa/games.log of s: 12 bytes, sha256 {same}, in /tmp/up/1-s-baseoa_games.log"
    );

    // Either may come first. The broker sees the PUT before the agent reports it.
    let mut describer = Describer::default();
    assert_eq!(describer.describe(&uploaded(&same)), received);
    let line = describer.describe(&sent(&same));
    assert!(
        line.ends_with("\n  the received file has the reported sha256"),
        "{line}"
    );

    let mut describer = Describer::default();
    describer.describe(&sent(&same));
    let line = describer.describe(&uploaded(&same));
    assert_eq!(
        line,
        format!("{received}\n  the received file has the reported sha256")
    );

    let mut describer = Describer::default();
    describer.describe(&uploaded(&other));
    let line = describer.describe(&sent(&same));
    assert!(
        line.ends_with("\n  the received file differs from the reported sha256"),
        "{line}"
    );

    // A pair is compared once. The next upload of the same artifact starts afresh.
    let mut describer = Describer::default();
    describer.describe(&uploaded(&same));
    describer.describe(&sent(&same));
    assert_eq!(
        describer.describe(&uploaded(&other)),
        received.replace(&same, &other)
    );

    // A failed upload is not compared with a file received before it.
    let mut describer = Describer::default();
    describer.describe(&uploaded(&same));
    describer.describe(&upload_done(UploadOutcome::Failed {
        error: "timed out".into(),
    }));
    assert!(!describer.describe(&sent(&other)).contains("received file"));
}

#[tokio::test]
async fn approve_and_reject_answer_at_the_prompt() {
    let broker = start().await;
    let mut events = broker.events();
    let box_facts = json!({"hostname": "scumm\u{1b}[2Jbar", "arch": "x86_64", "cores": 2,
                           "memory_bytes": 1024, "agent_version": "0.3.0"});
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut codes = vec![];
    for _ in 0..2 {
        let offer: Value = reqwest::Client::new()
            .post(format!("http://{}/link", broker.addr()))
            .json(&box_facts)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let code = offer["code"].as_str().unwrap().to_owned();
        let event = timeout(WAIT, events.recv()).await.unwrap().unwrap();
        assert_eq!(
            Describer::default().describe(&event),
            format!(
                "link request {code} from scumm\\u{{1b}}[2Jbar \
                 (agent 0.3.0, x86_64, 2 cores, 1024 bytes of memory)"
            )
        );
        codes.push(code);
    }
    let run = |line: String| {
        let broker = &broker;
        async move { command(broker, &line).await }
    };
    let (first, second) = (&codes[0], &codes[1]);
    assert_eq!(
        run(format!("approve {first}")).await,
        format!("approved {first}")
    );
    assert_eq!(
        run(format!("reject {second}")).await,
        format!("rejected {second}")
    );
    for line in ["approve BCDF-GHJK box-1", "reject BCDF-GHJK"] {
        assert_eq!(
            run(line.into()).await,
            "no open link request with code BCDF-GHJK"
        );
    }
}
