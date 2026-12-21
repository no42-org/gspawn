/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's state and how it answers the broker.

use gspawn_protocol::{
    Call, ErrorCode, Event, Hello, Outcome, PROTOCOL_VERSION, ProtocolError, ReplyBody, Request,
};
use tokio::sync::broadcast;

use crate::config::AgentConfig;
use crate::host::HostFacts;
use crate::link::LinkPeer;

/// The agent's state. In this milestone it has no servers.
pub struct Agent {
    hello: Hello,
    /// Without servers nothing changes, so nothing is ever sent here.
    events: broadcast::Sender<Event>,
}

impl Agent {
    pub fn new(config: &AgentConfig, host: HostFacts) -> Agent {
        Agent {
            hello: Hello {
                protocol: PROTOCOL_VERSION,
                agent_id: config.agent_id.clone(),
                agent_version: env!("CARGO_PKG_VERSION").to_string(),
                arch: host.arch,
                cores: host.cores,
                memory_bytes: host.memory_bytes,
                max_servers: config.max_servers.unwrap_or(host.cores),
                games: vec![],
                servers: vec![],
            },
            events: broadcast::channel(1).0,
        }
    }
}

impl LinkPeer for Agent {
    fn attach(&self) -> (Hello, broadcast::Receiver<Event>) {
        (self.hello.clone(), self.events.subscribe())
    }

    async fn handle(&self, request: Request) -> Outcome {
        match request.call {
            Call::List => Outcome::Result(ReplyBody::List {
                servers: self.hello.servers.clone(),
            }),
            // Until the agent runs servers it serves `list` only.
            _ => Outcome::Error(ProtocolError {
                code: ErrorCode::UnknownRequest,
                message: "this agent does not serve this request yet".into(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use gspawn_protocol::Spawn;

    use super::*;
    use crate::config::BrokerUrl;

    #[tokio::test]
    async fn requests_other_than_list_are_not_served_yet() {
        let config = AgentConfig {
            broker: BrokerUrl::parse("http://unused", true).unwrap(),
            agent_id: "agent-1".into(),
            credential: "secret".into(),
            ca_cert: None,
            insecure: true,
            max_servers: None,
        };
        let agent = Agent::new(&config, HostFacts::detect());
        let server_id = || "s-1".to_string();
        let calls = [
            Call::Spawn(Spawn {
                request_key: "match-7".into(),
                label: "Final".into(),
                game: "openarena".into(),
                config: String::new(),
            }),
            Call::Stop {
                server_id: server_id(),
            },
            Call::Command {
                server_id: server_id(),
                command: "status".into(),
            },
            Call::Status {
                server_id: server_id(),
            },
        ];
        for call in calls {
            let outcome = agent.handle(Request { id: 1, call }).await;
            assert!(
                matches!(&outcome, Outcome::Error(e) if e.code == ErrorCode::UnknownRequest),
                "{outcome:?}"
            );
        }
    }
}
