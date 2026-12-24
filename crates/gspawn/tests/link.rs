/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::sync::Arc;
use std::time::Duration;

use gspawn::agent::Agent;
use gspawn::config::{AgentConfig, BrokerUrl};
use gspawn::console::Rcon;
use gspawn::enroll::enroll;
use gspawn::link::{self, LinkPeer};
use gspawn::tls::Trust;
use gspawn_devbroker::{BrokerEvent, DevBroker};
use gspawn_protocol::{Call, ErrorCode, Outcome, PROTOCOL_VERSION, ReplyBody, Request};
use tokio::sync::broadcast::Receiver;

mod common;
use common::{NoDocker, agent, spawn_link, start_broker};

/// How long a test waits for the broker to see an event.
/// A link test needs about 3 seconds when the suite runs in parallel, and
/// a loaded machine has taken more than 5.
const WAIT: Duration = Duration::from_secs(30);

async fn enrolled(broker: &DevBroker) -> AgentConfig {
    let url = BrokerUrl::parse(&format!("http://{}", broker.addr()), true).unwrap();
    let got = enroll(&url, "t0ken", &Trust::new(None).unwrap())
        .await
        .unwrap();
    AgentConfig {
        broker: url,
        agent_id: got.agent_id,
        credential: got.credential,
        ca_cert: None,
        insecure: true,
        max_servers: None,
        registries: vec![],
        advertise_addr: None,
        keep_ended_hours: None,
    }
}

/// Waits for the first event the filter accepts.
async fn next<T>(events: &mut Receiver<BrokerEvent>, pick: impl Fn(BrokerEvent) -> Option<T>) -> T {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(found) = pick(events.recv().await.unwrap()) {
                return found;
            }
        }
    })
    .await
    .expect("event within 30 s")
}

async fn connected(events: &mut Receiver<BrokerEvent>) -> gspawn_protocol::Hello {
    next(events, |e| match e {
        BrokerEvent::Connected { hello } => Some(hello),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn agent_says_hello_with_host_facts() {
    let broker = start_broker().await;
    let config = enrolled(&broker).await;
    let mut events = broker.events();
    let link = spawn_link(config);
    let hello = connected(&mut events).await;
    assert_eq!(hello.protocol, PROTOCOL_VERSION);
    assert_eq!(hello.agent_id, "agent-1");
    assert!(hello.cores >= 1);
    assert_eq!(hello.max_servers, hello.cores);
    assert!(hello.packages.is_empty() && hello.servers.is_empty());
    link.abort();
}

#[tokio::test]
async fn list_returns_an_empty_server_list() {
    let broker = start_broker().await;
    let config = enrolled(&broker).await;
    let mut events = broker.events();
    let link = spawn_link(config);
    connected(&mut events).await;
    let outcome = broker.request("agent-1", Call::List).await.unwrap();
    assert_eq!(
        outcome,
        Outcome::Result(ReplyBody::List { servers: vec![] })
    );
    link.abort();
}

#[tokio::test]
async fn unknown_request_type_gets_an_error_reply() {
    let broker = start_broker().await;
    let config = enrolled(&broker).await;
    let mut events = broker.events();
    let link = spawn_link(config);
    connected(&mut events).await;
    broker
        .send_raw("agent-1", r#"{"type":"frobnicate","id":9}"#)
        .await
        .unwrap();
    let reply = next(&mut events, |e| match e {
        BrokerEvent::Reply { reply, .. } => Some(reply),
        _ => None,
    })
    .await;
    assert_eq!(reply.id, 9);
    let Outcome::Error(error) = reply.outcome else {
        panic!("expected an error reply");
    };
    assert_eq!(error.code, ErrorCode::UnknownRequest);
    assert_eq!(error.message, "no such request: frobnicate");
    link.abort();
}

#[tokio::test]
async fn garbage_does_not_break_the_link() {
    let broker = start_broker().await;
    let config = enrolled(&broker).await;
    let mut events = broker.events();
    let link = spawn_link(config);
    connected(&mut events).await;
    broker.send_raw("agent-1", "not json").await.unwrap();
    broker
        .send_raw("agent-1", r#"{"type":"mystery"}"#)
        .await
        .unwrap();
    let outcome = broker.request("agent-1", Call::List).await.unwrap();
    assert_eq!(
        outcome,
        Outcome::Result(ReplyBody::List { servers: vec![] })
    );
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, BrokerEvent::Disconnected { .. }));
    }
    link.abort();
}

#[tokio::test]
async fn agent_reconnects_after_a_dropped_connection() {
    let broker = start_broker().await;
    let config = enrolled(&broker).await;
    let mut events = broker.events();
    let link = spawn_link(config);
    connected(&mut events).await;
    broker.disconnect("agent-1");
    next(&mut events, |e| {
        matches!(e, BrokerEvent::Disconnected { .. }).then_some(())
    })
    .await;
    connected(&mut events).await;
    link.abort();
}

#[tokio::test]
async fn agent_keeps_trying_while_the_broker_is_down() {
    let broker = start_broker().await;
    let config = enrolled(&broker).await;
    let mut events = broker.events();
    broker.pause().await;
    let link = spawn_link(config);
    // The one fixed wait: the link must still be retrying after a few failed attempts.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!link.is_finished());
    broker.resume().await.unwrap();
    connected(&mut events).await;
    link.abort();
}

#[tokio::test]
async fn a_revoked_credential_keeps_retrying_without_a_panic() {
    let broker = start_broker().await;
    let mut config = enrolled(&broker).await;
    config.credential = "bogus".into();
    let link = spawn_link(config);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!link.is_finished());
    assert!(broker.agents().is_empty());
    link.abort();
}

/// A peer whose handler is slow and records that it finished.
struct Slow {
    finished: Arc<std::sync::atomic::AtomicBool>,
    agent: Agent<NoDocker, Rcon>,
}

impl LinkPeer for Slow {
    fn welcomed(&self, welcome: gspawn_protocol::Welcome) {
        self.agent.welcomed(welcome);
    }

    fn disconnected(&self) {
        self.agent.disconnected();
    }

    async fn attach(
        &self,
    ) -> (
        gspawn_protocol::Hello,
        tokio::sync::broadcast::Receiver<gspawn_protocol::Event>,
    ) {
        self.agent.attach().await
    }

    async fn handle(&self, _: Request) -> Outcome {
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.finished
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Outcome::Result(ReplyBody::List { servers: vec![] })
    }
}

#[tokio::test]
async fn a_request_finishes_even_when_the_link_drops() {
    let broker = start_broker().await;
    let config = enrolled(&broker).await;
    let mut events = broker.events();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (agent, _state) = agent(&config).await;
    let peer = Arc::new(Slow {
        finished: finished.clone(),
        agent,
    });
    let link = tokio::spawn(async move {
        let trust = Trust::new(None).unwrap();
        link::run(&config, &trust, peer).await;
    });
    connected(&mut events).await;
    broker
        .send_raw("agent-1", r#"{"type":"list","id":1}"#)
        .await
        .unwrap();
    broker.disconnect("agent-1");
    tokio::time::timeout(WAIT, async {
        while !finished.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the handler finished");
    connected(&mut events).await;
    link.abort();
}
