/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's state and how it answers the broker.

use gspawn_protocol::{
    BrokerMessage, ErrorCode, Hello, Outcome, PROTOCOL_VERSION, ProtocolError, ReplyBody,
};

use crate::config::AgentConfig;
use crate::host::HostFacts;
use crate::link::LinkPeer;

/// The agent's state. In this milestone it has no servers.
pub struct Agent {
    hello: Hello,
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
        }
    }
}

impl LinkPeer for Agent {
    fn hello(&self) -> Hello {
        self.hello.clone()
    }

    async fn handle(&self, request: BrokerMessage) -> Outcome {
        match request {
            BrokerMessage::List { .. } => Outcome::Result(ReplyBody::List {
                servers: self.hello.servers.clone(),
            }),
            BrokerMessage::Welcome => Outcome::Error(ProtocolError {
                code: ErrorCode::Internal,
                message: "welcome is not a request".into(),
            }),
        }
    }
}
