/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's state and how it answers the broker.

use std::convert::Infallible;
use std::time::Duration;

use gspawn_protocol::{Call, Event, Hello, Outcome, PROTOCOL_VERSION, ReplyBody, Request, Welcome};
use tokio::sync::{broadcast, watch};

use crate::config::AgentConfig;
use crate::console::Consoles;
use crate::containers::Containers;
use crate::host::HostFacts;
use crate::link::LinkPeer;
use crate::servers::{LOG_TAIL_LINES, Servers, unix_now};
use crate::status::{Link, ServerLine, Status, StatusFile};

/// The longest `keep_status` goes without building the status again. A server that the
/// retention sweep or a purge drops sends no event, so only this brings the file up to date.
const STATUS_EVERY: Duration = Duration::from_secs(60);

/// The most servers the agent runs at once: the configured limit, else one per core.
pub fn max_servers(config: &AgentConfig, host: &HostFacts) -> u32 {
    config.max_servers.unwrap_or(host.cores)
}

/// The agent: its game servers, and what it tells the broker about itself.
pub struct Agent<C: Containers, K: Consoles> {
    /// The hello without packages and servers, which `attach` fills in.
    hello: Hello,
    /// The broker's base URL. It holds no user name and no password.
    broker: String,
    /// `welcomed` and `disconnected` set it, `keep_status` waits on it.
    link: watch::Sender<LinkState>,
    servers: Servers<C, K>,
}

/// The link as the status shows it.
#[derive(Clone)]
struct LinkState {
    link: Link,
    /// Unix seconds since `link` has its value.
    since: u64,
    /// The protocol version of the last welcome, when it named one.
    protocol: Option<String>,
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
            broker: config.broker.to_string(),
            link: watch::Sender::new(LinkState {
                link: Link::Connecting,
                since: unix_now(),
                protocol: None,
            }),
            servers,
        }
    }

    /// Keeps `file` current: writes it now, after every change of the link, a welcome or a
    /// server, and at least every 60 seconds when its content changed. Never returns.
    /// A failed write is a warning.
    pub async fn keep_status(&self, file: &StatusFile) -> Infallible {
        // Both are taken before the first status, so no change after it goes unseen.
        let mut link = self.link.subscribe();
        let (_, mut events) = self.servers.attach();
        let mut written: Option<Status> = None;
        loop {
            let status = self.status();
            if written.as_ref() != Some(&status) {
                match file.write(&status) {
                    Ok(()) => written = Some(status),
                    Err(e) => tracing::warn!(error = %e, "cannot write the status file"),
                }
            }
            // Each status is built from the agent itself, so a receiver that lagged and
            // skipped events misses nothing.
            tokio::select! {
                _ = link.changed() => {}
                _ = events.recv() => {}
                _ = tokio::time::sleep(STATUS_EVERY) => {}
            }
        }
    }

    fn status(&self) -> Status {
        let link = self.link.borrow().clone();
        let servers = self.servers.attach().0;
        Status {
            pid: std::process::id(),
            agent_id: self.hello.agent_id.clone(),
            agent_version: self.hello.agent_version.clone(),
            broker: self.broker.clone(),
            link: link.link,
            link_since: link.since,
            protocol: link.protocol,
            registries: self.servers.trusted_prefixes(),
            login_hosts: self.servers.login_hosts(),
            servers: servers.iter().map(ServerLine::from).collect(),
        }
    }
}

impl<C: Containers, K: Consoles> LinkPeer for Agent<C, K> {
    fn welcomed(&self, welcome: Welcome) {
        // The logins first, so a status built for the new link shows their hosts.
        self.servers.welcomed(welcome.registry_logins);
        self.link.send_replace(LinkState {
            link: Link::Connected,
            since: unix_now(),
            protocol: welcome.protocol.map(|version| version.to_string()),
        });
    }

    fn disconnected(&self) {
        self.link.send_modify(|state| {
            state.link = Link::Connecting;
            state.since = unix_now();
        });
    }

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
    use std::sync::Arc;

    use gspawn_protocol::{ErrorCode, ProtocolVersion, RegistryLogin, ServerState, Spawn};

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
            hostname: "box".into(),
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
                port: None,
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

    /// Runs `keep_status` of `agent` into `<root>/state/status.json` until the test ends.
    fn keep_status(agent: &Arc<TestAgent>, root: &std::path::Path) -> StatusFile {
        let agent = agent.clone();
        let file = StatusFile::in_dir(&root.join("state"));
        let target = StatusFile::in_dir(&root.join("state"));
        tokio::spawn(async move { agent.keep_status(&target).await });
        file
    }

    /// The status in `file` once `expected` holds for it. Panics after 5 seconds.
    async fn status_when(file: &StatusFile, expected: impl Fn(&Status) -> bool) -> Status {
        let found = async {
            loop {
                match file.read().unwrap() {
                    Some(status) if expected(&status) => return status,
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(5), found).await {
            Ok(status) => status,
            Err(_) => panic!("the status file reads {:?}", file.read().unwrap()),
        }
    }

    /// A welcome of protocol 0.6 with a login for the trusted `registry.test`.
    fn welcome_with_login() -> Welcome {
        Welcome {
            protocol: Some(ProtocolVersion { major: 0, minor: 6 }),
            registry_logins: vec![RegistryLogin {
                registry: "registry.test".into(),
                username: "puller".into(),
                password: "marker-password".into(),
            }],
        }
    }

    #[tokio::test]
    async fn the_status_starts_as_connecting() {
        let root = tempfile::tempdir().unwrap();
        let agent = Arc::new(agent(root.path()).await);
        let file = keep_status(&agent, root.path());
        let status = status_when(&file, |_| true).await;
        let since = status.link_since;
        assert!(since.abs_diff(unix_now()) < 60, "{since}");
        let expected = Status {
            pid: std::process::id(),
            agent_id: "agent-1".into(),
            agent_version: env!("CARGO_PKG_VERSION").into(),
            broker: "http://unused/".into(),
            link: Link::Connecting,
            link_since: since,
            protocol: None,
            registries: vec!["registry.test/games".into()],
            login_hosts: vec![],
            servers: vec![],
        };
        assert_eq!(status, expected);
    }

    #[tokio::test]
    async fn a_welcome_makes_the_status_connected_with_its_protocol_and_login_hosts() {
        let root = tempfile::tempdir().unwrap();
        let agent = Arc::new(agent(root.path()).await);
        let file = keep_status(&agent, root.path());
        status_when(&file, |_| true).await;
        agent.welcomed(welcome_with_login());
        let status = status_when(&file, |s| s.link == Link::Connected).await;
        assert_eq!(status.protocol.as_deref(), Some("0.6"));
        assert_eq!(status.login_hosts, ["registry.test"]);
    }

    #[tokio::test]
    async fn a_disconnect_makes_the_status_connecting_and_keeps_the_login_hosts() {
        let root = tempfile::tempdir().unwrap();
        let agent = Arc::new(agent(root.path()).await);
        let file = keep_status(&agent, root.path());
        agent.welcomed(welcome_with_login());
        status_when(&file, |s| s.link == Link::Connected).await;
        agent.disconnected();
        let status = status_when(&file, |s| s.link == Link::Connecting).await;
        assert_eq!(status.login_hosts, ["registry.test"]);
        assert_eq!(status.protocol.as_deref(), Some("0.6"));
    }

    #[tokio::test]
    async fn a_spawned_server_appears_in_the_status_with_its_port() {
        let root = tempfile::tempdir().unwrap();
        let agent = Arc::new(agent(root.path()).await);
        let file = keep_status(&agent, root.path());
        status_when(&file, |_| true).await;
        spawn(&agent).await;
        let status = status_when(&file, |s| s.servers.iter().any(|l| l.port.is_some())).await;
        let (hello, _) = agent.attach().await;
        let server = &hello.servers[0];
        assert_eq!(status.servers.len(), 1);
        let line = &status.servers[0];
        assert_eq!(
            (line.name.as_str(), line.package.as_str()),
            ("match-7", "arena:1")
        );
        assert_eq!(line.port, server.status.port);
    }

    #[tokio::test]
    async fn the_status_holds_no_password() {
        let root = tempfile::tempdir().unwrap();
        let agent = Arc::new(agent(root.path()).await);
        let file = keep_status(&agent, root.path());
        agent.welcomed(welcome_with_login());
        status_when(&file, |s| s.link == Link::Connected).await;
        let text = std::fs::read_to_string(root.path().join("state/status.json")).unwrap();
        assert!(text.contains("registry.test"), "{text}");
        assert!(!text.contains("marker-password"), "{text}");
        assert!(!text.contains("secret"), "{text}");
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
