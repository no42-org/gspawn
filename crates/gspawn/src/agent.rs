/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's state and how it answers the broker.

use gspawn_protocol::{Call, Event, Hello, Outcome, PROTOCOL_VERSION, ReplyBody, Request};
use tokio::sync::broadcast;

use crate::config::AgentConfig;
use crate::console::Consoles;
use crate::containers::Containers;
use crate::host::HostFacts;
use crate::link::LinkPeer;
use crate::servers::Servers;

/// The most servers the agent runs at once: the configured limit, else one per core.
pub fn max_servers(config: &AgentConfig, host: &HostFacts) -> u32 {
    config.max_servers.unwrap_or(host.cores)
}

/// The agent: its game servers, and what it tells the broker about itself.
pub struct Agent<C: Containers, K: Consoles> {
    /// The hello without packages and servers, which `attach` fills in.
    hello: Hello,
    servers: Servers<C, K>,
}

impl<C: Containers, K: Consoles> Agent<C, K> {
    pub fn new(config: &AgentConfig, host: HostFacts, servers: Servers<C, K>) -> Agent<C, K> {
        Agent {
            hello: Hello {
                protocol: PROTOCOL_VERSION,
                agent_id: config.agent_id.clone(),
                agent_version: env!("CARGO_PKG_VERSION").to_string(),
                max_servers: max_servers(config, &host),
                arch: host.arch,
                cores: host.cores,
                memory_bytes: host.memory_bytes,
                packages: vec![],
                servers: vec![],
            },
            servers,
        }
    }
}

impl<C: Containers, K: Consoles> LinkPeer for Agent<C, K> {
    async fn attach(&self) -> (Hello, broadcast::Receiver<Event>) {
        // Asked before the servers and the events, which are taken together.
        let packages = self.servers.packages().await;
        let (servers, events) = self.servers.attach();
        let hello = Hello {
            packages,
            servers,
            ..self.hello.clone()
        };
        (hello, events)
    }

    async fn handle(&self, request: Request) -> Outcome {
        let servers = &self.servers;
        let body = match request.call {
            Call::List => Ok(ReplyBody::List {
                servers: servers.attach().0,
            }),
            Call::Spawn(spawn) => servers
                .spawn(spawn)
                .await
                .map(|server_id| ReplyBody::Spawn { server_id }),
            Call::Stop { server_id } => servers.stop(&server_id).await.map(|()| ReplyBody::Stop),
            Call::Command { server_id, command } => servers
                .command(&server_id, &command)
                .await
                .map(|output| ReplyBody::Command { output }),
            Call::Status { server_id } => servers.status(&server_id).await.map(ReplyBody::Status),
        };
        match body {
            Ok(body) => Outcome::Result(body),
            Err(e) => Outcome::Error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use gspawn_protocol::{ErrorCode, ServerState, Spawn};

    use super::*;
    use crate::config::BrokerUrl;
    use crate::packages::Registries;
    use crate::servers::fakes::{FakeConsoles, FakeContainers, GAME};
    use crate::servers::{Servers, ServersOptions};
    use crate::store::Store;

    type TestAgent = Agent<FakeContainers, FakeConsoles>;

    /// An agent with fakes, the package `arena:1` on the box and an empty state directory.
    async fn agent(root: &std::path::Path) -> TestAgent {
        let config = AgentConfig {
            broker: BrokerUrl::parse("http://unused", true).unwrap(),
            agent_id: "agent-1".into(),
            credential: "secret".into(),
            ca_cert: None,
            insecure: true,
            max_servers: Some(3),
        };
        let host = HostFacts {
            arch: "x86_64".into(),
            cores: 8,
            memory_bytes: 1 << 30,
        };
        let containers = FakeContainers::new();
        containers.add_image("registry.test/games/arena:1", "sha256:a1", Some(GAME));
        let options = ServersOptions {
            agent_id: config.agent_id.clone(),
            max_servers: max_servers(&config, &host),
            address: "192.0.2.10".into(),
            keep_ended: std::time::Duration::from_secs(4 * 60 * 60),
        };
        let servers = Servers::with_port_check(
            options,
            Registries::new(vec!["registry.test/games".into()]).unwrap(),
            Store::open(&root.join("state")).unwrap(),
            containers,
            FakeConsoles::new(),
            |_| true,
        )
        .await;
        Agent::new(&config, host, servers)
    }

    async fn spawn(agent: &TestAgent) -> Outcome {
        let call = Call::Spawn(Spawn {
            request_key: "match-7".into(),
            label: "Final".into(),
            game: "arena:1".into(),
            config: "map q3dm17\n".into(),
            settings: Default::default(),
        });
        agent.handle(Request { id: 1, call }).await
    }

    #[tokio::test]
    async fn a_spawn_request_is_answered_with_a_server_id() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        let Outcome::Result(ReplyBody::Spawn { server_id }) = spawn(&agent).await else {
            panic!("expected a spawn reply");
        };
        let call = Call::Status { server_id };
        let outcome = agent.handle(Request { id: 2, call }).await;
        // The server is known, and not ready yet.
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.code == ErrorCode::NotReady),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn the_hello_lists_packages_and_servers() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        let Outcome::Result(ReplyBody::Spawn { server_id }) = spawn(&agent).await else {
            panic!("expected a spawn reply");
        };
        let (hello, _) = agent.attach().await;
        assert_eq!(hello.agent_id, "agent-1");
        assert_eq!((hello.cores, hello.max_servers), (8, 3));
        assert_eq!(hello.packages, ["arena:1"]);
        assert_eq!(hello.servers.len(), 1);
        assert_eq!(hello.servers[0].server_id, server_id);
        assert_ne!(hello.servers[0].state, ServerState::Unmanaged);
    }
}
