/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's state and how it answers the broker.

use gspawn_protocol::{Call, Event, Hello, Outcome, PROTOCOL_VERSION, ReplyBody, Request, Welcome};
use tokio::sync::broadcast;

use crate::config::AgentConfig;
use crate::console::Consoles;
use crate::containers::Containers;
use crate::host::HostFacts;
use crate::link::LinkPeer;
use crate::servers::{LOG_TAIL_LINES, Servers};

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
    fn welcomed(&self, welcome: Welcome) {
        self.servers.welcomed(welcome.registry_logins);
    }

    fn disconnected(&self) {}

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
            Call::Spawn { spec } => servers
                .spawn(spec)
                .await
                .map(|server| ReplyBody::Spawn { server }),
            Call::Stop { name } => servers.stop(&name).await.map(|()| ReplyBody::Stop),
            Call::Purge { name } => servers.purge(&name).await.map(|()| ReplyBody::Purge),
            Call::Command { name, command } => servers
                .command(&name, &command)
                .await
                .map(|output| ReplyBody::Command { output }),
            Call::Status { name } => servers.status(&name).await.map(ReplyBody::Status),
            Call::Logs { name, lines } => {
                let lines = lines.map_or(LOG_TAIL_LINES, |n| n as usize);
                servers
                    .logs(&name, lines)
                    .await
                    .map(|lines| ReplyBody::Logs { lines })
            }
            Call::Artifacts { name } => servers
                .artifacts(&name)
                .await
                .map(|(artifacts, more)| ReplyBody::Artifacts { artifacts, more }),
            Call::Upload {
                name,
                artifact,
                url,
            } => servers
                .upload(&name, &artifact, &url)
                .await
                .map(|()| ReplyBody::Upload),
        };
        match body {
            Ok(body) => Outcome::Result(body),
            Err(e) => Outcome::Error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use gspawn_protocol::{ErrorCode, RegistryLogin, ServerState, Spawn};

    use super::*;
    use crate::config::BrokerUrl;
    use crate::packages::Registries;
    use crate::servers::fakes::{Call as FakeCall, FakeConsoles, FakeContainers, GAME};
    use crate::servers::{Servers, ServersOptions};
    use crate::store::Store;
    use crate::tls::Trust;
    use crate::uploads::Uploads;

    type TestAgent = Agent<FakeContainers, FakeConsoles>;

    /// An agent with fakes, the package `arena:1` on the box and an empty state directory.
    async fn agent(root: &std::path::Path) -> TestAgent {
        agent_over(root, FakeContainers::new()).await
    }

    /// `agent` over `containers`, which the test keeps to look at.
    /// No link runs, so the first welcome, which carried no login, is given here.
    async fn agent_over(root: &std::path::Path, containers: FakeContainers) -> TestAgent {
        let config = AgentConfig {
            broker: BrokerUrl::parse("http://unused", true).unwrap(),
            agent_id: "agent-1".into(),
            credential: "secret".into(),
            ca_cert: None,
            insecure: true,
            max_servers: Some(3),
            registries: vec![],
            advertise_addr: None,
            keep_ended_hours: None,
        };
        let host = HostFacts {
            arch: "x86_64".into(),
            cores: 8,
            memory_bytes: 1 << 30,
        };
        containers.add_image("registry.test/games/arena:1", "sha256:a1", Some(GAME));
        let options = ServersOptions {
            agent_id: config.agent_id.clone(),
            max_servers: max_servers(&config, &host),
            address: "192.0.2.10".into(),
            keep_ended: std::time::Duration::from_secs(4 * 60 * 60),
            uploads: Uploads::new(&Trust::new(None).unwrap()),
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
        servers.welcomed(Vec::new());
        Agent::new(&config, host, servers)
    }

    async fn spawn(agent: &TestAgent) -> Outcome {
        let call = Call::Spawn {
            spec: Spawn {
                name: "match-7".into(),
                package: "arena:1".into(),
                settings: Default::default(),
                config: "map q3dm17\n".into(),
                max_lifetime_secs: None,
            },
        };
        agent.handle(Request { id: 1, call }).await
    }

    #[tokio::test]
    async fn a_spawn_request_is_answered_with_the_server() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        let Outcome::Result(ReplyBody::Spawn { server }) = spawn(&agent).await else {
            panic!("expected a spawn reply");
        };
        assert_eq!(server.spec.name, "match-7");
        assert_eq!(server.status.state, ServerState::Fetching);
        let call = Call::Status {
            name: server.spec.name,
        };
        let outcome = agent.handle(Request { id: 2, call }).await;
        // The server is known, and not ready yet.
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.code == ErrorCode::NotReady),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_welcome_reaches_the_pull() {
        let root = tempfile::tempdir().unwrap();
        let containers = FakeContainers::new();
        let agent = agent_over(root.path(), containers.clone()).await;
        let image = "registry.test/games/arena:1";
        containers.remove_image(image);
        containers.offer(image, "sha256:arena1", Some(GAME));
        agent.welcomed(Welcome {
            protocol: None,
            registry_logins: vec![RegistryLogin {
                registry: "registry.test".into(),
                username: "puller".into(),
                password: "p".into(),
            }],
        });
        let (_, mut events) = agent.attach().await;
        spawn(&agent).await;
        let starting = async {
            loop {
                match events.recv().await {
                    Ok(Event::ServerState { server })
                        if server.status.state == ServerState::Starting =>
                    {
                        return;
                    }
                    // A lagged receiver skips events, and the next ones still come.
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => panic!("the events ended"),
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), starting)
            .await
            .expect("the server reaches starting");
        let pulls: Vec<_> = (containers.calls().into_iter())
            .filter(|call| matches!(call, FakeCall::Pull(..)))
            .collect();
        assert_eq!(pulls, [FakeCall::Pull(image.into(), Some("puller".into()))]);
    }

    #[tokio::test]
    async fn a_logs_request_is_answered_with_lines() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        spawn(&agent).await;
        let call = Call::Logs {
            name: "match-7".into(),
            lines: None,
        };
        let outcome = agent.handle(Request { id: 2, call }).await;
        assert!(
            matches!(&outcome, Outcome::Result(ReplyBody::Logs { .. })),
            "{outcome:?}"
        );
        let call = Call::Logs {
            name: "match-8".into(),
            lines: Some(1),
        };
        let outcome = agent.handle(Request { id: 3, call }).await;
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.code == ErrorCode::UnknownServer),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_artifacts_request_is_answered_by_the_servers() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        spawn(&agent).await;
        let call = Call::Artifacts {
            name: "match-7".into(),
        };
        let outcome = agent.handle(Request { id: 2, call }).await;
        // The server is known, and has not ended.
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.code == ErrorCode::NotReady),
            "{outcome:?}"
        );
        let call = Call::Artifacts {
            name: "match-8".into(),
        };
        let outcome = agent.handle(Request { id: 3, call }).await;
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.code == ErrorCode::UnknownServer),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_upload_request_is_answered_by_the_servers() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        spawn(&agent).await;
        for (name, code) in [
            ("match-7", ErrorCode::NotReady),
            ("match-8", ErrorCode::UnknownServer),
        ] {
            let call = Call::Upload {
                name: name.into(),
                artifact: "server.log".into(),
                url: gspawn_protocol::UploadUrl::new("https://store.example.org/put/abc"),
            };
            let outcome = agent.handle(Request { id: 2, call }).await;
            assert!(
                matches!(&outcome, Outcome::Error(e) if e.code == code),
                "{outcome:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_purge_request_is_answered_by_the_servers() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        spawn(&agent).await;
        let call = Call::Purge {
            name: "match-7".into(),
        };
        let outcome = agent.handle(Request { id: 2, call }).await;
        // The server is known, and has not ended.
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.code == ErrorCode::NotReady),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn the_hello_lists_packages_and_servers() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path()).await;
        let Outcome::Result(ReplyBody::Spawn { server }) = spawn(&agent).await else {
            panic!("expected a spawn reply");
        };
        let (hello, _) = agent.attach().await;
        assert_eq!(hello.agent_id, "agent-1");
        assert_eq!((hello.cores, hello.max_servers), (8, 3));
        assert_eq!(hello.packages, ["arena:1"]);
        assert_eq!(hello.servers.len(), 1);
        assert_eq!(hello.servers[0].spec, server.spec);
        assert_ne!(hello.servers[0].status.state, ServerState::Unmanaged);
    }
}
