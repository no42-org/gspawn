/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use super::fakes::{Call, FakeConsoles, FakeContainers, GAME};
use super::retention::SWEEP_EVERY;
use super::*;
use crate::beneath::WALK_TOO_LARGE;
use crate::containers::{LABEL_AGENT, LABEL_SERVER};
use crate::store::{Packaged, Record, StopReason};
use crate::test_logs::Logs;
use crate::uploads::tests::{MARKERS, Received, read_request, url};
use gspawn_protocol::{EndReason, ErrorCode, Player, RegistryLogin, ServerSpec, ServerState};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const KEEP: Duration = Duration::from_secs(4 * 60 * 60);
/// Long enough after an end for the sweep to have dropped the server.
const PAST_KEEP: Duration = Duration::from_secs(4 * 60 * 60 + 2 * 60);
const CONFIG: &str = "seta sv_hostname \"Final\"\n";
/// The image of the package `arena:1` below the trusted prefix `registry.test/games`.
const IMAGE: &str = "registry.test/games/arena:1";
const IMAGE_ID: &str = "sha256:arena1";

type TestServers = Servers<FakeContainers, FakeConsoles>;

/// An agent with fakes, a state directory and a receiver attached before the first spawn.
struct Rig {
    servers: Arc<TestServers>,
    containers: FakeContainers,
    consoles: FakeConsoles,
    events: broadcast::Receiver<Event>,
    root: tempfile::TempDir,
    max_servers: u32,
    port_free: fn(u16) -> bool,
}

impl Rig {
    async fn new() -> Rig {
        Rig::with(4, |_| true).await
    }

    async fn with(max_servers: u32, port_free: fn(u16) -> bool) -> Rig {
        let root = tempfile::tempdir().unwrap();
        let containers = FakeContainers::new();
        containers.add_image(IMAGE, IMAGE_ID, Some(GAME));
        let consoles = FakeConsoles::new();
        let fakes = (&containers, &consoles);
        let servers = open(root.path(), max_servers, port_free, fakes).await;
        let (_, events) = servers.attach();
        Rig {
            servers: Arc::new(servers),
            containers,
            consoles,
            events,
            root,
            max_servers,
            port_free,
        }
    }

    /// Starts the agent again over the same state directory and Docker, and attaches.
    /// Returns the server list of the first attach.
    async fn reopen(&mut self) -> Vec<Server> {
        let list = self.reopen_unwelcomed().await;
        self.servers.welcomed(Vec::new());
        list
    }

    /// `reopen`, with an agent that has had no welcome yet.
    async fn reopen_unwelcomed(&mut self) -> Vec<Server> {
        let servers = open_unwelcomed(
            self.root.path(),
            self.max_servers,
            self.port_free,
            (&self.containers, &self.consoles),
        )
        .await;
        let (list, events) = servers.attach();
        self.servers = Arc::new(servers);
        self.events = events;
        list
    }

    /// Saves `record` as if an earlier run of the agent had.
    fn save(&self, record: &Record) {
        Store::open(self.root.path()).unwrap().save(record).unwrap();
    }

    /// The next event, as the server it carries.
    async fn next(&mut self) -> Server {
        let event = tokio::time::timeout(Duration::from_secs(600), self.events.recv())
            .await
            .expect("an event within 10 minutes")
            .expect("the receiver keeps up");
        match event {
            Event::ServerState { server } => server,
            other => panic!("expected a server_state event, got {other:?}"),
        }
    }

    /// Skips events until one reaches `state`.
    async fn until(&mut self, state: ServerState) -> Server {
        loop {
            let server = self.next().await;
            if server.status.state == state {
                return server;
            }
        }
    }

    /// Spawns `spec(name)` and waits for `ready`. Returns the name.
    async fn ready(&mut self, name: &str) -> String {
        self.servers.spawn(spec(name)).await.unwrap();
        assert_eq!(self.until(ServerState::Ready).await.spec.name, name);
        name.to_owned()
    }

    /// Spawns `spec(name)` and lets its container exit before the server is ready, so it
    /// ends `failed`. The removal of its container fails, so the container stays.
    async fn fail_before_ready(&mut self, name: &str) {
        self.consoles.fail_next(usize::MAX);
        self.servers.spawn(spec(name)).await.unwrap();
        self.until(ServerState::Starting).await;
        settle(|| self.record(name).container_id.is_some()).await;
        let container = self.record(name).container_id.unwrap();
        self.containers.fail_removes(1);
        self.containers.exit(&container, 1);
        self.until(ServerState::Failed).await;
        settle(|| self.calls(is_remove).len() == 1).await;
        self.consoles.fail_next(0);
    }

    /// The stored record of the server `name`.
    fn record(&self, name: &str) -> Record {
        let (records, _) = Store::open(self.root.path()).unwrap().load();
        records
            .into_iter()
            .find(|r| r.server.spec.name == name)
            .expect("a stored record")
    }

    /// Where the broker's config text of the server `name` lands.
    fn config_file(&self, name: &str) -> PathBuf {
        self.root
            .path()
            .join("servers")
            .join(name)
            .join("cfg/server.cfg")
    }

    fn calls(&self, pick: fn(&Call) -> bool) -> Vec<Call> {
        self.containers.calls().into_iter().filter(pick).collect()
    }

    /// No event is waiting.
    fn quiet(&mut self) -> bool {
        matches!(self.events.try_recv(), Err(TryRecvError::Empty))
    }

    /// Takes the package's image off the box and offers it for a pull, so a spawn pulls it.
    fn pull_needed(&self) {
        self.containers.remove_image(IMAGE);
        self.containers.offer(IMAGE, IMAGE_ID, Some(GAME));
    }
}

/// An agent with the fakes over `root`, as after its first welcome, which carried no login.
async fn open(
    root: &Path,
    max_servers: u32,
    port_free: fn(u16) -> bool,
    fakes: (&FakeContainers, &FakeConsoles),
) -> TestServers {
    let servers = open_unwelcomed(root, max_servers, port_free, fakes).await;
    servers.welcomed(Vec::new());
    servers
}

/// `open`, before the first welcome.
async fn open_unwelcomed(
    root: &Path,
    max_servers: u32,
    port_free: fn(u16) -> bool,
    (containers, consoles): (&FakeContainers, &FakeConsoles),
) -> TestServers {
    let options = ServersOptions {
        agent_id: "agent-1".into(),
        max_servers,
        address: "192.0.2.10".into(),
        keep_ended: KEEP,
        uploads: crate::uploads::tests::resolving_markers(),
    };
    Servers::with_port_check(
        options,
        Registries::new(vec!["registry.test/games".into()]).unwrap(),
        Store::open(root).unwrap(),
        containers.clone(),
        consoles.clone(),
        port_free,
    )
    .await
}

/// The name of the server whose record an earlier run of the agent left.
const STORED: &str = "stored-1";
const STORED_PASSWORD: &str = "Pa55wordPa55wordPa55word";

/// The record an earlier run of the agent left for a server spawned with `spec(name)`.
fn stored(name: &str, state: ServerState, container_id: Option<&str>) -> Record {
    Record {
        server: Server {
            spec: spec(name).spec(),
            status: ServerStatus {
                state,
                address: Some("192.0.2.10".into()),
                port: Some(27960),
                reason: None,
                message: None,
                exit_code: None,
                log_tail: None,
                container_id: None,
            },
        },
        spec_digest: spec_digest(&spec(name)),
        password: STORED_PASSWORD.into(),
        container_id: container_id.map(Into::into),
        stop_asked: None,
        deadline: None,
        package: Some(packaged()),
        config: None,
    }
}

/// `stored`, with a container and the package's `definition` in place of the one it started with.
fn stored_with_definition(
    name: &str,
    state: ServerState,
    container_id: &str,
    definition: &str,
) -> Record {
    let mut record = stored(name, state, Some(container_id));
    if let Some(package) = &mut record.package {
        package.definition = definition.into();
    }
    record
}

/// What the record of a server keeps of the package `arena:1` once the server has left `fetching`.
fn packaged() -> Packaged {
    Packaged {
        image: IMAGE.into(),
        image_id: IMAGE_ID.into(),
        definition: GAME.into(),
    }
}

/// `record` with a definition this agent cannot parse, as after an upgrade that changed the contract.
fn unreadable(mut record: Record) -> Record {
    if let Some(package) = &mut record.package {
        package.definition = "nonsense".into();
    }
    record
}

/// What the agent lists for a running container it has no record for.
fn unmanaged(name: &str, container_id: &str) -> Server {
    Server {
        spec: ServerSpec {
            name: name.into(),
            package: String::new(),
            settings: BTreeMap::new(),
            max_lifetime_secs: None,
            port: None,
        },
        status: ServerStatus {
            state: ServerState::Unmanaged,
            address: None,
            port: None,
            reason: None,
            message: None,
            exit_code: None,
            log_tail: None,
            container_id: Some(container_id.into()),
        },
    }
}

/// A spawn of the server `name` with the package `arena:1` and `CONFIG`.
fn spec(name: &str) -> Spawn {
    Spawn {
        name: name.into(),
        package: "arena:1".into(),
        settings: BTreeMap::new(),
        config: CONFIG.into(),
        max_lifetime_secs: None,
        port: None,
    }
}

fn error_code<T: std::fmt::Debug>(result: Result<T, ProtocolError>) -> ErrorCode {
    result.expect_err("an error").code
}

/// Lets the other tasks run until `done` holds. Needs no timer, so a paused clock stays put.
async fn settle(done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the condition never held");
}

fn is_start(call: &Call) -> bool {
    matches!(call, Call::Start(_))
}

fn is_kill(call: &Call) -> bool {
    matches!(call, Call::Kill(_))
}

fn is_remove(call: &Call) -> bool {
    matches!(call, Call::Remove(_))
}

fn is_pull(call: &Call) -> bool {
    matches!(call, Call::Pull(..))
}

fn ended(state: &ServerState) -> bool {
    matches!(
        state,
        ServerState::Stopped | ServerState::Crashed | ServerState::Failed
    )
}

#[tokio::test(start_paused = true)]
async fn a_spawn_walks_from_fetching_to_ready() {
    let mut rig = Rig::new().await;
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    assert_eq!(name, "k1");
    for (state, port) in [
        (ServerState::Fetching, None),
        (ServerState::Starting, Some(27960)),
        (ServerState::Ready, Some(27960)),
    ] {
        let server = rig.next().await;
        assert_eq!(server.spec.name, name);
        assert_eq!(server.status.state, state);
        assert_eq!(server.spec.package, "arena:1");
        assert_eq!(server.status.address.as_deref(), Some("192.0.2.10"));
        assert_eq!(server.status.port, port);
    }
}

#[tokio::test(start_paused = true)]
async fn a_spawn_is_accepted_before_the_image_is_known() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    let fetching = rig.next().await;
    assert_eq!(fetching.spec.name, name);
    assert_eq!(fetching.status.state, ServerState::Fetching);
    assert_eq!(fetching.status.address.as_deref(), Some("192.0.2.10"));
    assert_eq!(fetching.status.port, None);
    settle(|| !rig.calls(is_pull).is_empty()).await;
    assert!(rig.quiet(), "the server waits for the pull");
    assert!(rig.consoles.opened().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_port_arrives_with_starting() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(rig.next().await.status.port, None);
    let starting = rig.next().await;
    assert_eq!(starting.status.state, ServerState::Starting);
    assert_eq!(starting.status.port, Some(27960));
    let ready = rig.next().await;
    assert_eq!(ready.status.state, ServerState::Ready);
    assert_eq!(ready.status.port, Some(27960));
}

#[tokio::test(start_paused = true)]
async fn an_unknown_package_ends_in_failed() {
    let mut rig = Rig::new().await;
    let mut spawn = spec("k1");
    spawn.package = "nope:1".into();
    rig.servers.spawn(spawn).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::ImagePullFailed));
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_image_without_a_definition_ends_in_failed() {
    let mut rig = Rig::new().await;
    rig.containers.add_image(IMAGE, IMAGE_ID, None);
    rig.servers.spawn(spec("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::NoDefinition));
    assert_eq!(
        failed.status.message.as_deref(),
        Some("the image has no definition label")
    );
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_full_port_range_ends_in_failed() {
    let mut rig = Rig::with(4, |_| false).await;
    rig.servers.spawn(spec("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::NoFreePort));
    assert_eq!(
        failed.status.message.as_deref(),
        Some("every port from 27960 to 27999 is taken")
    );
    assert_eq!(failed.status.port, None);
    assert!(rig.calls(is_start).is_empty());
    assert!(rig.consoles.opened().is_empty());
}

#[tokio::test(start_paused = true)]
async fn two_servers_do_not_share_the_last_port() {
    let mut rig = Rig::new().await;
    let one_port = GAME.replace("last = 27999", "last = 27960");
    rig.containers.remove_image(IMAGE);
    rig.containers.offer(IMAGE, IMAGE_ID, Some(&one_port));
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.servers.spawn(spec("k2")).await.unwrap();
    settle(|| rig.calls(is_pull).len() == 2).await;
    rig.containers.hold_pull(false);
    let (mut ready, mut failed) = (Vec::new(), Vec::new());
    while ready.len() + failed.len() < 2 {
        let server = rig.next().await;
        match server.status.state {
            ServerState::Ready => ready.push(server),
            ServerState::Failed => failed.push(server),
            _ => {}
        }
    }
    assert_eq!(ready.len(), 1, "{failed:?}");
    assert_eq!(ready[0].status.port, Some(27960));
    assert_eq!(failed[0].status.reason, Some(EndReason::NoFreePort));
    assert_eq!(rig.calls(is_start).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stop_while_the_pull_runs_ends_stopped_and_holds_no_port() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    settle(|| !rig.calls(is_pull).is_empty()).await;
    rig.servers.stop(&name).await.unwrap();
    let stopped = rig.until(ServerState::Stopped).await;
    assert_eq!(stopped.status.port, None);
    assert!(rig.calls(is_start).is_empty());
    assert!(rig.consoles.opened().is_empty());
    assert_eq!(rig.record(&name).server, stopped);
}

#[tokio::test(start_paused = true)]
async fn the_container_starts_from_the_image_id() {
    let mut rig = Rig::new().await;
    rig.ready("k1").await;
    assert_eq!(rig.containers.started()[0].image, IMAGE_ID);
}

#[tokio::test(start_paused = true)]
async fn the_record_keeps_the_definition_it_started_with() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    assert_eq!(rig.record(&name).package, Some(packaged()));
}

#[tokio::test(start_paused = true)]
async fn the_container_gets_the_port_the_labels_and_both_mounts_and_no_password() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let password = rig.record(&name).password;
    assert_eq!(password.len(), 24);
    assert!(password.bytes().all(|b| b.is_ascii_alphanumeric()));

    let started = rig.containers.started();
    assert_eq!(started.len(), 1);
    let spec = &started[0];
    assert_eq!(spec.name, format!("gspawn-{name}"));
    assert_eq!(spec.image, IMAGE_ID);
    assert_eq!(
        spec.command,
        [
            "/bin/arena",
            "--port",
            "27960",
            "--mode",
            "ffa",
            "--mod",
            "base"
        ]
    );
    assert!(
        spec.labels
            .contains(&(LABEL_AGENT.into(), "agent-1".into()))
    );
    assert!(spec.labels.contains(&(LABEL_SERVER.into(), name.clone())));
    let root = rig.root.path();
    let secret = root.join("secrets").join(format!("{name}.cfg"));
    assert_eq!(
        spec.mounts,
        [
            (root.join("servers").join(&name), "/data".into(), false),
            (secret.clone(), "/opt/gspawn.cfg".into(), true),
        ]
    );
    for text in spec.strings() {
        assert!(!text.contains(&password), "{text}");
    }
    assert_eq!(
        std::fs::read_to_string(secret).unwrap(),
        format!("pw {password}\n")
    );
    assert_eq!(rig.consoles.opened(), [(27960, password)]);
}

#[tokio::test(start_paused = true)]
async fn the_broker_config_lands_in_the_server_directory() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let path: PathBuf = rig
        .root
        .path()
        .join("servers")
        .join(&name)
        .join("cfg/server.cfg");
    assert_eq!(std::fs::read_to_string(path).unwrap(), CONFIG);
}

#[tokio::test(start_paused = true)]
async fn two_servers_get_two_ports() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.servers.spawn(spec("k2")).await.unwrap();
    let first = rig.until(ServerState::Starting).await;
    let second = rig.until(ServerState::Starting).await;
    assert_eq!(
        (first.status.port, second.status.port),
        (Some(27960), Some(27961))
    );
}

/// `spec(name)` on the port `port`.
fn with_port(name: &str, port: u16) -> Spawn {
    Spawn {
        port: Some(port),
        ..spec(name)
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_gets_the_port_its_spawn_names() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(with_port("k1", 27965)).await.unwrap();
    let starting = rig.until(ServerState::Starting).await;
    assert_eq!(starting.status.port, Some(27965));
    assert_eq!(starting.spec.port, Some(27965));
}

#[tokio::test(start_paused = true)]
async fn a_named_port_outside_the_range_ends_in_failed() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(with_port("k1", 28000)).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::PortNotAllowed));
    assert_eq!(
        failed.status.message.as_deref(),
        Some("the package takes ports from 27960 to 27999, not 28000")
    );
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_named_port_in_use_on_the_box_ends_in_failed() {
    let mut rig = Rig::with(4, |port| port != 27965).await;
    rig.servers.spawn(with_port("k1", 27965)).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::PortTaken));
    assert_eq!(
        failed.status.message.as_deref(),
        Some("port 27965 is taken")
    );
    assert_eq!(failed.status.port, None);
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_named_port_is_taken_until_the_server_on_it_has_ended() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(with_port("k1", 27965)).await.unwrap();
    rig.until(ServerState::Ready).await;
    rig.containers.hold_save_log(true);
    let servers = Arc::clone(&rig.servers);
    let stop = tokio::spawn(async move { servers.stop("k1").await });
    rig.until(ServerState::Stopping).await;

    rig.servers.spawn(with_port("k2", 27965)).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.spec.name, "k2");
    assert_eq!(failed.status.reason, Some(EndReason::PortTaken));

    rig.containers.hold_save_log(false);
    stop.await.unwrap().unwrap();
    rig.servers.spawn(with_port("k2", 27965)).await.unwrap();
    assert_eq!(
        rig.until(ServerState::Starting).await.status.port,
        Some(27965)
    );
}

#[tokio::test(start_paused = true)]
async fn the_search_skips_a_named_port() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(with_port("k1", 27960)).await.unwrap();
    rig.until(ServerState::Ready).await;
    rig.servers.spawn(spec("k2")).await.unwrap();
    assert_eq!(
        rig.until(ServerState::Starting).await.status.port,
        Some(27961)
    );
}

#[tokio::test(start_paused = true)]
async fn the_search_skips_a_port_named_by_a_server_that_still_waits_for_its_image() {
    let mut rig = Rig::new().await;
    let slow = "registry.test/games/slow:1";
    rig.containers.offer(slow, IMAGE_ID, Some(GAME));
    rig.containers.hold_pull(true);
    let named = Spawn {
        package: "slow:1".into(),
        ..with_port("k1", 27960)
    };
    rig.servers.spawn(named).await.unwrap();
    settle(|| !rig.calls(is_pull).is_empty()).await;

    rig.servers.spawn(spec("k2")).await.unwrap();
    let other = rig.until(ServerState::Ready).await;
    assert_eq!(other.spec.name, "k2");
    assert_eq!(other.status.port, Some(27961));

    rig.containers.hold_pull(false);
    let named = rig.until(ServerState::Ready).await;
    assert_eq!(named.spec.name, "k1");
    assert_eq!(named.status.port, Some(27960));
}

#[tokio::test(start_paused = true)]
async fn the_digest_counts_the_port() {
    let rig = Rig::new().await;
    let first = rig.servers.spawn(with_port("k1", 27965)).await.unwrap();
    let again = rig.servers.spawn(with_port("k1", 27965)).await.unwrap();
    assert_eq!(again, first);
    for other in [with_port("k1", 27966), spec("k1")] {
        let refused = rig.servers.spawn(other).await;
        assert_eq!(error_code(refused), ErrorCode::NameConflict);
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_found_after_a_restart_keeps_its_port() {
    let mut rig = Rig::new().await;
    rig.ready("k1").await;
    rig.reopen().await;
    rig.servers.spawn(spec("k2")).await.unwrap();
    assert_eq!(
        rig.until(ServerState::Starting).await.status.port,
        Some(27961)
    );
}

#[tokio::test(start_paused = true)]
async fn a_port_taken_on_the_box_is_skipped() {
    let mut rig = Rig::with(4, |port| port != 27960).await;
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(
        rig.until(ServerState::Starting).await.status.port,
        Some(27961)
    );
}

#[tokio::test(start_paused = true)]
async fn spawn_refuses_past_the_server_limit() {
    let rig = Rig::with(1, |_| true).await;
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(
        error_code(rig.servers.spawn(spec("k2")).await),
        ErrorCode::ServerLimit
    );
}

#[tokio::test(start_paused = true)]
async fn the_same_spec_twice_is_one_server() {
    let mut rig = Rig::new().await;
    let first = rig.servers.spawn(spec("match-1")).await.unwrap();
    assert_eq!(first.spec.name, "match-1");
    assert_eq!(first.status.state, ServerState::Fetching);
    rig.until(ServerState::Ready).await;
    let again = rig.servers.spawn(spec("match-1")).await.unwrap();
    assert_eq!(again.status.state, ServerState::Ready);
    assert_eq!(again.status.port, Some(27960));
    assert_eq!(rig.servers.attach().0.len(), 1);
    assert_eq!(rig.calls(is_start).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn another_spec_under_a_taken_name_is_a_conflict() {
    let mut rig = Rig::new().await;
    rig.ready("match-1").await;
    for other in [
        Spawn {
            config: "map other\n".into(),
            ..spec("match-1")
        },
        Spawn {
            package: "zone:2".into(),
            ..spec("match-1")
        },
        Spawn {
            settings: BTreeMap::from([("dedicated".into(), "2".into())]),
            ..spec("match-1")
        },
    ] {
        let refused = rig.servers.spawn(other).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::NameConflict);
        assert_eq!(
            refused.message,
            "the name is taken by a server with another spec"
        );
    }
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_stopped_server_answers_its_own_spec() {
    let mut rig = Rig::new().await;
    rig.ready("match-1").await;
    rig.servers.stop("match-1").await.unwrap();
    let again = rig.servers.spawn(spec("match-1")).await.unwrap();
    assert_eq!(again.status.state, ServerState::Stopped);
    assert_eq!(rig.calls(is_start).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_failed_name_is_free_again() {
    let mut rig = Rig::new().await;
    rig.containers.fail_start(Some("boom"));
    rig.servers.spawn(spec("match-1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    rig.containers.fail_start(None);
    let fresh = rig
        .servers
        .spawn(Spawn {
            config: "map other\n".into(),
            ..spec("match-1")
        })
        .await
        .unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    assert_eq!(rig.until(ServerState::Ready).await.spec.name, "match-1");
    assert_eq!(rig.servers.attach().0.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_failed_server_that_cannot_be_dropped_refuses_the_spawn() {
    // The failed server left a container, and Docker refuses the removal.
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    rig.containers.fail_removes(usize::MAX);
    let refused = rig.servers.spawn(spec("match-1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Internal);
    assert_eq!(
        refused.message,
        "cannot drop the failed server of that name"
    );
    let (servers, _) = rig.servers.attach();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].status.state, ServerState::Failed);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_failed_server_whose_files_cannot_be_removed_refuses_the_spawn() {
    // The container goes, but a directory stands where the secret file would be.
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    let secret = rig.root.path().join("secrets/match-1.cfg");
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(secret.join("keep"), "").unwrap();
    let refused = rig.servers.spawn(spec("match-1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Internal);
    assert_eq!(
        refused.message,
        "cannot drop the failed server of that name"
    );
    let (servers, _) = rig.servers.attach();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].status.state, ServerState::Failed);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_failed_server_is_dropped_with_its_container_and_its_files() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    let container = rig.record("match-1").container_id.unwrap();
    let secret = rig.root.path().join("secrets/match-1.cfg");
    std::fs::write(&secret, "rcon_password x").unwrap();
    leave_config_file(&rig, "match-1");
    let other = Spawn {
        config: "map other\n".into(),
        ..spec("match-1")
    };
    rig.servers.spawn(other).await.unwrap();
    assert!(rig.calls(is_remove).ends_with(&[Call::Remove(container)]));
    assert!(!secret.exists());
    assert!(!rig.config_file("match-1").exists());
    assert_eq!(
        rig.record("match-1").server.status.state,
        ServerState::Fetching
    );
    assert_eq!(rig.next().await.status.state, ServerState::Fetching);
    rig.until(ServerState::Ready).await;
    let config = std::fs::read_to_string(rig.config_file("match-1")).unwrap();
    assert_eq!(config, "map other\n");
}

#[tokio::test(start_paused = true)]
async fn a_spawn_does_not_take_over_a_directory_left_under_its_name() {
    // An unmanaged server without a record leaves its directory when it is dropped.
    let mut rig = Rig::new().await;
    let left = rig.root.path().join("servers/match-1/cfg/left");
    std::fs::create_dir_all(left.parent().unwrap()).unwrap();
    std::fs::write(&left, "").unwrap();
    rig.servers.spawn(spec("match-1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::StartFailed));
    assert_eq!(
        failed.status.message.as_deref(),
        Some("cannot create the server directory: entity already exists")
    );
    assert!(left.exists() && !rig.config_file("match-1").exists());
    assert!(rig.calls(is_start).is_empty());
    // The failed server is dropped with the directory, so the name works again.
    rig.ready("match-1").await;
    assert!(!left.exists());
}

/// Spawns `spec(name)` and lets its container exit before the server is ready, while the
/// removal of the container is held, so the server's task is not over when it is `failed`.
async fn fail_with_the_removal_held(rig: &mut Rig, name: &str) {
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(spec(name)).await.unwrap();
    rig.until(ServerState::Starting).await;
    settle(|| rig.record(name).container_id.is_some()).await;
    rig.containers.hold_remove(true);
    rig.containers.exit("c1", 1);
    rig.until(ServerState::Failed).await;
    settle(|| rig.calls(is_remove).len() == 1).await;
    rig.consoles.fail_next(0);
}

#[tokio::test(start_paused = true)]
async fn a_spawn_on_the_failed_event_waits_until_the_task_removed_its_container() {
    let mut rig = Rig::new().await;
    fail_with_the_removal_held(&mut rig, "match-1").await;
    let servers = rig.servers.clone();
    let again = tokio::spawn(async move { servers.spawn(spec("match-1")).await });
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!again.is_finished());
    assert_eq!(
        rig.calls(is_remove).len(),
        1,
        "no second removal while the first runs"
    );
    rig.containers.hold_remove(false);
    let fresh = again.await.unwrap().unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    assert_eq!(
        rig.calls(is_remove),
        [Call::Remove("c1".into()), Call::Remove("c1".into())]
    );
}

/// Starts a spawn of `spec(name)` in its own task.
fn spawn_task(rig: &Rig, name: &str) -> tokio::task::JoinHandle<Result<Server, ProtocolError>> {
    let (servers, spawn) = (rig.servers.clone(), spec(name));
    tokio::spawn(async move { servers.spawn(spawn).await })
}

/// Lets every other task run until it waits.
async fn let_others_run() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_spawn_of_a_failed_name_waits_while_the_sweep_removes_its_container() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    rig.containers.hold_remove(true);
    tokio::time::sleep(SWEEP_EVERY).await;
    // The task's own removal, then the sweep's, which is held.
    settle(|| rig.calls(is_remove).len() == 2).await;
    let again = spawn_task(&rig, "match-1");
    let_others_run().await;
    assert!(!again.is_finished());
    assert_eq!(
        rig.calls(is_remove).len(),
        2,
        "no removal by the spawn while the sweep's runs"
    );
    rig.containers.hold_remove(false);
    let fresh = again.await.unwrap().unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    assert_eq!(rig.servers.attach().0.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn two_spawns_of_a_failed_name_drop_it_once() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    let container = rig.record("match-1").container_id.unwrap();
    rig.containers.hold_remove(true);
    let first = spawn_task(&rig, "match-1");
    settle(|| rig.calls(is_remove).len() == 2).await;
    let second = spawn_task(&rig, "match-1");
    let_others_run().await;
    rig.containers.hold_remove(false);
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    assert_eq!(first.status.state, ServerState::Fetching);
    assert_eq!(second, first);
    assert_eq!(rig.servers.attach().0.len(), 1);
    // The task's own removal, then one by the drop.
    assert_eq!(
        rig.calls(is_remove),
        [Call::Remove(container.clone()), Call::Remove(container)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_spawn_that_waits_on_a_failed_drop_drops_the_server_itself() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    rig.containers.hold_remove(true);
    // The first drop's removal fails once it is let go.
    rig.containers.fail_removes(1);
    let first = spawn_task(&rig, "match-1");
    settle(|| rig.calls(is_remove).len() == 2).await;
    let second = spawn_task(&rig, "match-1");
    let_others_run().await;
    rig.containers.hold_remove(false);
    let refused = first.await.unwrap().unwrap_err();
    assert_eq!(refused.code, ErrorCode::Internal);
    assert_eq!(
        refused.message,
        "cannot drop the failed server of that name"
    );
    let fresh = second.await.unwrap().unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    let (servers, _) = rig.servers.attach();
    assert_eq!(servers.len(), 1);
    assert_ne!(servers[0].status.state, ServerState::Failed);
}

#[tokio::test(start_paused = true)]
async fn a_failed_server_whose_task_is_not_over_in_time_refuses_the_spawn() {
    let mut rig = Rig::new().await;
    fail_with_the_removal_held(&mut rig, "match-1").await;
    let asked = Instant::now();
    let refused = rig.servers.spawn(spec("match-1")).await.unwrap_err();
    assert_eq!(asked.elapsed(), STOP_TIMEOUT);
    assert_eq!(refused.code, ErrorCode::Internal);
    assert_eq!(
        refused.message,
        "cannot drop the failed server of that name"
    );
    let (servers, _) = rig.servers.attach();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].status.state, ServerState::Failed);
}

#[tokio::test(start_paused = true)]
async fn a_spawn_past_the_limit_leaves_the_failed_server_of_that_name() {
    let mut rig = Rig::with(1, |_| true).await;
    rig.containers.fail_start(Some("boom"));
    rig.servers.spawn(spec("match-1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    rig.containers.fail_start(None);
    rig.ready("match-2").await;
    let refused = rig.servers.spawn(spec("match-1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::ServerLimit);
    let (servers, _) = rig.servers.attach();
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].spec.name, "match-1");
    assert_eq!(servers[0].status.state, ServerState::Failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_spawns_of_one_name_at_once_make_one_server() {
    let mut rig = Rig::new().await;
    let spawn =
        |servers: Arc<TestServers>| tokio::spawn(async move { servers.spawn(spec("m")).await });
    let (a, b) = tokio::join!(spawn(rig.servers.clone()), spawn(rig.servers.clone()));
    assert_eq!(a.unwrap().unwrap().spec.name, "m");
    assert_eq!(b.unwrap().unwrap().spec.name, "m");
    assert_eq!(rig.servers.attach().0.len(), 1);
    rig.until(ServerState::Ready).await;
    assert_eq!(rig.calls(is_start).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_name_held_by_an_unmanaged_server_is_taken() {
    // A record whose definition does not parse, with a running container, is unmanaged
    // under its own name.
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("match-1"));
    rig.save(&stored_with_definition(
        "match-1",
        ServerState::Ready,
        &container,
        "nope",
    ));
    let listed = rig.reopen().await;
    assert_eq!(listed[0].spec.name, "match-1");
    assert_eq!(listed[0].status.state, ServerState::Unmanaged);
    let refused = rig.servers.spawn(spec("match-1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NameConflict);
    assert_eq!(refused.message, "the name is taken by an unmanaged server");
}

#[tokio::test(start_paused = true)]
async fn a_container_without_a_record_keeps_the_name_of_its_label() {
    let mut rig = Rig::new().await;
    rig.containers.place(Some("match-1"));
    let listed = rig.reopen().await;
    assert_eq!(listed[0].spec.name, "match-1");
    assert_eq!(listed[0].status.state, ServerState::Unmanaged);
    let refused = rig.servers.spawn(spec("match-1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NameConflict);
    assert_eq!(refused.message, "the name is taken by an unmanaged server");
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_container_without_a_record_gets_a_name_no_broker_can_pick() {
    let mut rig = Rig::new().await;
    rig.containers.place_as("0123abcdef456789", None);
    let listed = rig.reopen().await;
    assert_eq!(listed[0].spec.name, "unmanaged.0123abcdef45");
    assert_eq!(listed[0].spec.package, "");
    rig.servers.stop("unmanaged.0123abcdef45").await.unwrap();
    assert_eq!(rig.calls(is_kill), [Call::Kill("0123abcdef456789".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_record_of_the_old_format_is_skipped() {
    let rig = Rig::new().await;
    std::fs::write(
        rig.root.path().join("meta/s-old.json"),
        r#"{"summary":{"server_id":"s-old","label":"","game":"arena:1","state":"ready"},
            "request_key":"k","request_digest":"","password":"p","container_id":null,
            "stop_requested":false}"#,
    )
    .unwrap();
    let mut rig = rig;
    assert!(rig.reopen().await.is_empty());
    rig.ready("match-1").await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_pull_ends_in_failed() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.fail_pull(Some("pull access denied"));
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Fetching);
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::ImagePullFailed));
    assert!(
        failed
            .status
            .message
            .as_deref()
            .is_some_and(|m| m.contains("pull access denied")),
        "{failed:?}"
    );
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_ends_in_failed() {
    let mut rig = Rig::new().await;
    rig.containers.fail_start(Some("port is already allocated"));
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Fetching);
    assert_eq!(rig.next().await.status.state, ServerState::Starting);
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::StartFailed));
    assert!(
        failed
            .status
            .message
            .as_deref()
            .is_some_and(|m| m.contains("port is already allocated")),
        "{failed:?}"
    );
    assert_eq!(failed.status.exit_code, None);
}

#[tokio::test(start_paused = true)]
async fn no_console_answer_for_60_seconds_kills_and_fails() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let started = Instant::now();
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::StartTimeout));
    assert_eq!(started.elapsed(), START_TIMEOUT);
    assert_eq!(failed.status.exit_code, Some(137));
    assert!(failed.status.log_tail.is_some());
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    settle(|| !rig.calls(is_remove).is_empty()).await;
    // One probe a second.
    assert!(rig.consoles.commands().len() <= 61);
}

#[tokio::test(start_paused = true)]
async fn an_exit_before_ready_fails_with_code_and_log() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.containers.set_log(vec!["Sys_Error: no map".into()]);
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    rig.containers.exit("c1", 1);
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::ExitedBeforeReady));
    assert_eq!(failed.status.exit_code, Some(1));
    assert_eq!(
        failed.status.log_tail,
        Some(vec!["Sys_Error: no map".into()])
    );
    assert!(failed.status.message.is_some());
    assert!(rig.calls(is_kill).is_empty());
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

#[tokio::test(start_paused = true)]
async fn an_exit_while_ready_is_a_crash_with_code_and_log() {
    let mut rig = Rig::new().await;
    let lines: Vec<String> = (0..80).map(|n| format!("line {n}")).collect();
    rig.containers.set_log(lines);
    let name = rig.ready("k1").await;
    rig.containers.exit("c1", 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.spec.name, name);
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.reason, None);
    assert_eq!(crashed.status.exit_code, Some(139));
    let tail = crashed.status.log_tail.unwrap();
    assert_eq!(tail.len(), LOG_TAIL_LINES);
    assert_eq!(tail.last().unwrap(), "line 79");
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

#[tokio::test(start_paused = true)]
async fn stop_while_ready_asks_to_quit_then_waits() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let servers = rig.servers.clone();
    let stop = tokio::spawn({
        let name = name.clone();
        async move { servers.stop(&name).await }
    });
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    settle(|| rig.consoles.commands().contains(&"quit".to_string())).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!stop.is_finished());
    rig.containers.exit("c1", 0);
    stop.await.unwrap().unwrap();
    let stopped = rig.next().await;
    assert_eq!(stopped.status.state, ServerState::Stopped);
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert_eq!(stopped.status.exit_code, None);
    assert!(rig.calls(is_kill).is_empty());
    assert_eq!(rig.calls(is_remove), [Call::Remove("c1".into())]);
    assert_eq!(rig.record(&name).stop_asked, Some(StopReason::Requested));
}

#[tokio::test(start_paused = true)]
async fn stop_kills_after_10_seconds() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let asked = Instant::now();
    rig.servers.stop(&name).await.unwrap();
    assert_eq!(asked.elapsed(), STOP_GRACE);
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    assert_eq!(rig.next().await.status.state, ServerState::Stopped);
}

#[tokio::test(start_paused = true)]
async fn stop_while_fetching_cancels_without_a_container() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    assert_eq!(rig.next().await.status.state, ServerState::Fetching);
    rig.servers.stop(&name).await.unwrap();
    let stopped = rig.next().await;
    assert_eq!(stopped.status.state, ServerState::Stopped);
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert!(rig.calls(is_start).is_empty());
    let record = rig.record(&name);
    assert_eq!(record.stop_asked, Some(StopReason::Requested));
    assert_eq!(record.server, stopped);
}

#[tokio::test(start_paused = true)]
async fn stop_while_starting_kills() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    rig.servers.stop(&name).await.unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    let stopped = rig.next().await;
    assert_eq!(stopped.status.state, ServerState::Stopped);
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    assert_eq!(rig.calls(is_remove), [Call::Remove("c1".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_container_start_kills_the_new_container() {
    let mut rig = Rig::new().await;
    rig.containers.hold_start(true);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    let servers = rig.servers.clone();
    let stop = tokio::spawn(async move { servers.stop(&name).await });
    settle(|| !rig.calls(is_start).is_empty()).await;
    assert!(!stop.is_finished());
    rig.containers.hold_start(false);
    stop.await.unwrap().unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    assert_eq!(rig.next().await.status.state, ServerState::Stopped);
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    assert_eq!(rig.calls(is_remove), [Call::Remove("c1".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_kill_that_fails_is_sent_again_when_stopping() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.fail_kills(2);
    let asked = Instant::now();
    rig.servers.stop(&name).await.unwrap();
    // The grace, then a kill every 5 seconds until one takes.
    assert_eq!(asked.elapsed(), STOP_GRACE + 2 * WAIT_RETRY);
    assert_eq!(rig.calls(is_kill).len(), 3);
    assert_eq!(rig.until(ServerState::Stopped).await.spec.name, name);
}

#[tokio::test(start_paused = true)]
async fn a_kill_that_fails_is_sent_again_after_the_start_timeout() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.containers.fail_kills(1);
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let started = Instant::now();
    let failed = rig.next().await;
    assert_eq!(failed.status.reason, Some(EndReason::StartTimeout));
    assert_eq!(started.elapsed(), START_TIMEOUT + WAIT_RETRY);
    assert_eq!(rig.calls(is_kill).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_task_that_panics_before_ready_ends_its_server_as_failed() {
    let mut rig = Rig::with(1, |_| true).await;
    rig.containers.panic_on("start");
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::StartFailed));
    let message = failed.status.message.clone().unwrap();
    assert!(!message.contains("fake"), "{message}");
    assert_eq!(rig.record(&name).server, failed);
    rig.servers.stop(&name).await.unwrap();
    assert!(rig.quiet(), "one terminal event");
    // The lock works, and the slot and the port are free again.
    assert_eq!(rig.servers.attach().0, [failed]);
    rig.containers.fail_start(None);
    rig.containers.panic_on("nothing");
    rig.servers.spawn(spec("k2")).await.unwrap();
    assert_eq!(
        rig.until(ServerState::Starting).await.status.port,
        Some(27960)
    );
}

#[tokio::test(start_paused = true)]
async fn a_task_that_panics_after_ready_ends_its_server_as_crashed() {
    let mut rig = Rig::new().await;
    rig.containers.panic_on("log_tail");
    let name = rig.ready("k1").await;
    rig.containers.exit("c1", 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert!(crashed.status.message.is_some());
    rig.servers.stop(&name).await.unwrap();
    assert!(rig.quiet(), "one terminal event");
    // The exited container is not removed here. The sweep does that.
    assert!(rig.calls(is_remove).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_task_that_panics_while_its_container_runs_has_the_container_killed() {
    let mut rig = Rig::new().await;
    rig.consoles.panic_next();
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    // A stop of the ended server has nothing left to stop.
    rig.servers.stop(&name).await.unwrap();
    assert!(rig.quiet(), "one terminal event");
}

#[tokio::test(start_paused = true)]
async fn stop_twice_succeeds_twice() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.servers.stop(&name).await.unwrap();
    rig.servers.stop(&name).await.unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    assert_eq!(rig.next().await.status.state, ServerState::Stopped);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn stop_on_an_unknown_server_is_unknown_server() {
    let rig = Rig::new().await;
    assert_eq!(
        error_code(rig.servers.stop("s-000000000000").await),
        ErrorCode::UnknownServer
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_meets_a_crash_ends_in_one_final_state() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let containers = rig.containers.clone();
    let (_, stopped) = tokio::join!(
        async move { containers.exit("c1", 139) },
        rig.servers.stop(&name)
    );
    stopped.unwrap();
    let mut ends = 0;
    while let Ok(Event::ServerState { server }) = rig.events.try_recv() {
        if ended(&server.status.state) {
            ends += 1;
        }
    }
    assert_eq!(ends, 1);
    assert_eq!(rig.calls(is_remove).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn command_returns_the_output() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.consoles
        .script("map oa_dm2", Ok("loading oa_dm2\n".into()));
    let output = rig.servers.command(&name, "map oa_dm2").await;
    assert_eq!(output.unwrap(), "loading oa_dm2\n");
    assert_eq!(
        error_code(rig.servers.command("s-000000000000", "map oa_dm2").await),
        ErrorCode::UnknownServer
    );
}

#[tokio::test(start_paused = true)]
async fn command_on_a_starting_server_is_not_ready() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    let refused = rig.servers.command(&name, "status").await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotReady);
    assert!(refused.message.contains("starting"), "{}", refused.message);
    let refused = rig.servers.status(&name).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotReady);
}

#[tokio::test(start_paused = true)]
async fn a_console_timeout_is_timeout() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.consoles.script("say hi", Err(gcon::Error::Timeout));
    assert_eq!(
        error_code(rig.servers.command(&name, "say hi").await),
        ErrorCode::Timeout
    );
}

#[tokio::test(start_paused = true)]
async fn a_rejected_password_is_console_locked() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.consoles.script("say hi", Err(gcon::Error::Auth));
    assert_eq!(
        error_code(rig.servers.command(&name, "say hi").await),
        ErrorCode::ConsoleLocked
    );
}

#[tokio::test(start_paused = true)]
async fn status_returns_name_map_and_players() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let status = GameStatus {
        name: Some("Final".into()),
        map: Some("oa_dm1".into()),
        max_players: Some(12),
        players: vec![Player {
            name: "Alice".into(),
            score: Some(7),
            ping: Some(33),
        }],
    };
    rig.consoles.set_status(Ok(status.clone()));
    assert_eq!(rig.servers.status(&name).await.unwrap(), status);
    assert_eq!(
        error_code(rig.servers.status("s-000000000000").await),
        ErrorCode::UnknownServer
    );
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_frees_its_port_and_its_slot() {
    let mut rig = Rig::with(1, |_| true).await;
    let first = rig.ready("k1").await;
    rig.containers.exit("c1", 0);
    rig.until(ServerState::Crashed).await;
    rig.servers.spawn(spec("k2")).await.unwrap();
    let second = rig.until(ServerState::Starting).await;
    assert_ne!(second.spec.name, first);
    assert_eq!(second.status.port, Some(27960));
}

#[tokio::test(start_paused = true)]
async fn the_container_id_is_saved_as_soon_as_the_container_starts() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    settle(|| rig.record(&name).container_id.is_some()).await;
    let record = rig.record(&name);
    assert_eq!(record.container_id.as_deref(), Some("c1"));
    assert_eq!(record.server.status.state, ServerState::Starting);
    assert_eq!(record.server.status.container_id, None);
    // Saving the ID is not a state change, so nothing is published.
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_failed_save_of_the_container_id_kills_the_container() {
    let mut rig = Rig::new().await;
    // A silent console keeps the server from `ready`, so only the ID's save can fail it.
    rig.consoles.fail_next(usize::MAX);
    rig.containers.hold_start(true);
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    settle(|| !rig.calls(is_start).is_empty()).await;
    let meta = rig.root.path().join("meta");
    std::fs::remove_dir_all(&meta).unwrap();
    std::fs::write(&meta, "").unwrap();
    rig.containers.hold_start(false);
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::StartFailed));
    assert_eq!(failed.status.exit_code, Some(137));
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

impl Rig {
    /// Puts a file where the records directory was, which refuses every save, even for root.
    fn break_saves(&self) {
        let meta = self.root.path().join("meta");
        std::fs::remove_dir_all(&meta).unwrap();
        std::fs::write(&meta, "").unwrap();
    }
}

// A state change is saved before it is published: these tests break the save of
// `fetching`, `ready` and `stopping` and see that the state is never published.

#[tokio::test(start_paused = true)]
async fn a_failed_first_save_answers_internal_and_creates_nothing() {
    let mut rig = Rig::new().await;
    rig.break_saves();
    let refused = rig.servers.spawn(spec("k1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Internal);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(rig.quiet());
    assert!(rig.servers.attach().0.is_empty());
    assert!(rig.calls(|c| !matches!(c, Call::List)).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_failed_save_of_starting_ends_failed_without_a_port() {
    let mut rig = Rig::new().await;
    rig.containers.remove_image(IMAGE);
    rig.containers.offer(IMAGE, IMAGE_ID, Some(GAME));
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Fetching);
    settle(|| rig.calls(is_pull).len() == 1).await;
    rig.break_saves();
    rig.containers.hold_pull(false);
    let failed = rig.next().await;
    assert_eq!(
        failed.status.state,
        ServerState::Failed,
        "no starting event"
    );
    assert_eq!(failed.status.reason, Some(EndReason::StartFailed));
    assert_eq!(failed.status.port, None);
}

#[tokio::test(start_paused = true)]
async fn a_failed_save_while_stopping_still_ends_stopped() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.break_saves();
    rig.servers.stop(&name).await.unwrap();
    let stopped = rig.next().await;
    assert_eq!(
        stopped.status.state,
        ServerState::Stopped,
        "no stopping event"
    );
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_save_fails_the_server() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    // A file where the records directory was refuses every save, even for root.
    let meta = rig.root.path().join("meta");
    std::fs::remove_dir_all(&meta).unwrap();
    std::fs::write(&meta, "").unwrap();
    rig.consoles.fail_next(0);
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::StartFailed));
    assert_eq!(failed.status.exit_code, Some(137));
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

#[tokio::test(start_paused = true)]
async fn the_log_says_why_a_server_failed() {
    let logs = Logs::global();
    let mut rig = Rig::new().await;
    rig.containers
        .fail_start(Some("the disk under the log test is full"));
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    assert!(logs.text().contains("the disk under the log test is full"));
}

#[tokio::test(start_paused = true)]
async fn a_docker_failure_leaves_the_agent_serving() {
    let mut rig = Rig::new().await;
    rig.containers.fail_start(Some("no space left on device"));
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    rig.containers.fail_start(None);
    rig.ready("k2").await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_wait_is_not_an_exit() {
    let mut rig = Rig::new().await;
    rig.containers.fail_waits(2);
    rig.ready("k1").await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(rig.quiet());
    let waits = rig.calls(|c| matches!(c, Call::Wait(_)));
    assert_eq!(waits.len(), 3);
    rig.containers.exit("c1", 139);
    assert_eq!(rig.next().await.status.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_vanished_container_is_a_crash_without_code_or_log() {
    let mut rig = Rig::new().await;
    rig.ready("k1").await;
    rig.containers.vanish("c1");
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.exit_code, None);
    assert_eq!(crashed.status.log_tail, None);
}

#[tokio::test(start_paused = true)]
async fn attach_sees_each_change_once() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    let (servers, mut events) = rig.servers.attach();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].spec.name, name);
    assert_eq!(servers[0].status.state, ServerState::Starting);
    rig.consoles.fail_next(0);
    let Event::ServerState { server } = events.recv().await.unwrap() else {
        panic!("expected a server_state event");
    };
    assert_eq!(server.status.state, ServerState::Ready);
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_keeps_no_password() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let secret = rig.root.path().join(format!("secrets/{name}.cfg"));
    assert!(secret.exists());
    assert!(!rig.record(&name).password.is_empty());
    rig.servers.stop(&name).await.unwrap();
    assert!(!secret.exists());
    assert_eq!(rig.record(&name).password, "");
    let server_dir = rig.root.path().join(format!("servers/{name}"));
    assert!(server_dir.exists());
}

#[tokio::test(start_paused = true)]
async fn an_ended_record_found_at_start_loses_its_password() {
    let mut rig = Rig::new().await;
    rig.save(&stored(STORED, ServerState::Stopped, None));
    let secret = rig.root.path().join(format!("secrets/{STORED}.cfg"));
    std::fs::write(&secret, "rcon_password x").unwrap();
    assert_eq!(rig.reopen().await.len(), 1);
    assert!(!secret.exists());
    assert_eq!(rig.record(STORED).password, "");
}

#[tokio::test(start_paused = true)]
async fn a_server_that_ended_while_the_agent_was_away_loses_its_password() {
    let mut rig = Rig::new().await;
    rig.save(&stored(STORED, ServerState::Ready, None));
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Crashed);
    assert_eq!(rig.record(STORED).password, "");
}

#[tokio::test(start_paused = true)]
async fn a_live_server_found_at_start_keeps_its_password() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    rig.reopen().await;
    assert_eq!(rig.record(STORED).password, STORED_PASSWORD);
}

/// The record and the directory of `name` in the state directory.
fn files(rig: &Rig, name: &str) -> (PathBuf, PathBuf) {
    (
        rig.root.path().join(format!("meta/{name}.json")),
        rig.root.path().join(format!("servers/{name}")),
    )
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_is_dropped_after_the_retention_time() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.servers.stop(&name).await.unwrap();
    let (record, dir) = files(&rig, &name);
    tokio::time::sleep(KEEP - SWEEP_EVERY).await;
    assert_eq!(rig.servers.attach().0.len(), 1);
    assert!(record.exists() && dir.exists());
    tokio::time::sleep(3 * SWEEP_EVERY).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(!record.exists() && !dir.exists());
}

#[tokio::test(start_paused = true)]
async fn a_dropped_server_is_unknown_and_its_name_is_free() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.servers.stop(&name).await.unwrap();
    tokio::time::sleep(PAST_KEEP).await;
    let stop = rig.servers.stop(&name).await;
    assert_eq!(error_code(stop), ErrorCode::UnknownServer);
    let again = rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(again.spec.name, name);
    assert_eq!(again.status.state, ServerState::Fetching);
}

#[tokio::test(start_paused = true)]
async fn dropping_a_server_sends_no_event() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.servers.stop(&name).await.unwrap();
    rig.until(ServerState::Stopped).await;
    tokio::time::sleep(PAST_KEEP).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_live_server_is_never_dropped() {
    let mut rig = Rig::new().await;
    // The longest lifetime, so the server is still live after the sleep.
    rig.servers
        .spawn(with_lifetime("k1", 604_800))
        .await
        .unwrap();
    let name = rig.until(ServerState::Ready).await.spec.name;
    tokio::time::sleep(3 * KEEP).await;
    assert_eq!(rig.servers.attach().0[0].status.state, ServerState::Ready);
    assert!(files(&rig, &name).1.exists());
    let secret = rig.root.path().join(format!("secrets/{name}.cfg"));
    assert!(secret.exists());
}

#[tokio::test(start_paused = true)]
async fn a_restart_starts_the_retention_time_over() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.servers.stop(&name).await.unwrap();
    tokio::time::sleep(KEEP - SWEEP_EVERY).await;
    assert_eq!(rig.reopen().await.len(), 1);
    tokio::time::sleep(KEEP - SWEEP_EVERY).await;
    assert_eq!(rig.servers.attach().0.len(), 1);
    tokio::time::sleep(3 * SWEEP_EVERY).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(!files(&rig, &name).0.exists());
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_is_kept_while_its_container_runs_and_for_the_full_time_after() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Crashed, Some(&container)));
    let (record, dir) = files(&rig, STORED);
    std::fs::create_dir(&dir).unwrap();
    // The ended server and its running container, listed as unmanaged.
    assert_eq!(rig.reopen().await.len(), 2);
    tokio::time::sleep(3 * KEEP).await;
    assert!(record.exists() && dir.exists());
    rig.containers.exit(&container, 0);
    tokio::time::sleep(KEEP - 2 * SWEEP_EVERY).await;
    assert!(record.exists() && dir.exists());
    tokio::time::sleep(4 * SWEEP_EVERY).await;
    assert!(!record.exists() && !dir.exists());
    assert!(rig.servers.attach().0.is_empty());
    assert!(rig.calls(is_remove).contains(&Call::Remove(container)));
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_is_kept_while_a_container_with_its_name_runs() {
    let mut rig = Rig::new().await;
    // The task fails inside the container start, so the record names no container.
    rig.containers.panic_on("start");
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Failed).await;
    assert_eq!(rig.record(&name).container_id, None);
    // Docker started the container all the same.
    let container = format!("gspawn-{name}");
    rig.containers.place_as(&container, Some(&name));
    let (record, dir) = files(&rig, &name);
    tokio::time::sleep(3 * KEEP).await;
    assert!(record.exists() && dir.exists());
    rig.containers.exit(&container, 0);
    tokio::time::sleep(KEEP - 2 * SWEEP_EVERY).await;
    assert!(record.exists() && dir.exists());
    tokio::time::sleep(4 * SWEEP_EVERY).await;
    assert!(!record.exists() && !dir.exists());
    assert!(rig.calls(is_remove).contains(&Call::Remove(container)));
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_is_kept_while_docker_cannot_remove_its_container() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.fail_removes(usize::MAX);
    rig.servers.stop(&name).await.unwrap();
    let (record, dir) = files(&rig, &name);
    tokio::time::sleep(3 * KEEP).await;
    assert!(record.exists() && dir.exists());
    rig.containers.fail_removes(0);
    tokio::time::sleep(KEEP - 2 * SWEEP_EVERY).await;
    assert!(record.exists() && dir.exists());
    tokio::time::sleep(4 * SWEEP_EVERY).await;
    assert!(!record.exists() && !dir.exists());
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_definition_is_unreadable_stays_listed_when_it_ends_and_is_dropped_later() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&unreadable(stored(
        STORED,
        ServerState::Ready,
        Some(&container),
    )));
    rig.reopen().await;
    rig.servers.stop(STORED).await.unwrap();
    let stopped = rig.next().await;
    assert_eq!(stopped.status.state, ServerState::Stopped);
    assert_eq!(rig.servers.attach().0, [stopped]);
    tokio::time::sleep(PAST_KEEP).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(!files(&rig, STORED).0.exists());
    assert!(rig.calls(is_remove).contains(&Call::Remove(container)));
}

#[tokio::test(start_paused = true)]
async fn ended_servers_are_listed_after_a_restart() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.fail_pull(Some("pull access denied"));
    rig.servers.spawn(spec("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    let fakes = (&rig.containers, &rig.consoles);
    let again = open(rig.root.path(), 4, |_| true, fakes).await;
    assert_eq!(again.attach().0, [failed]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_cannot_end_the_server_answers_timeout_after_30_seconds() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let name = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    rig.until(ServerState::Starting).await;
    settle(|| !rig.calls(is_start).is_empty()).await;
    rig.containers.fail_kills(usize::MAX);
    let asked = Instant::now();
    let refused = rig.servers.stop(&name).await.unwrap_err();
    assert_eq!(asked.elapsed(), Duration::from_secs(30));
    assert_eq!(refused.code, ErrorCode::Timeout);
    assert_eq!(
        refused.message,
        "the server has not ended yet, the stop continues"
    );
    // The stop carries on.
    rig.containers.fail_kills(0);
    assert_eq!(rig.until(ServerState::Stopped).await.spec.name, name);
    rig.servers.stop(&name).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_stop_of_a_ready_server_waits_30_seconds_past_the_grace() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.fail_kills(usize::MAX);
    let asked = Instant::now();
    let refused = rig.servers.stop(&name).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Timeout);
    assert_eq!(asked.elapsed(), STOP_GRACE + Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn a_spawn_keeps_the_config_in_its_record_while_it_fetches() {
    let rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("match-1")).await.unwrap();
    settle(|| rig.calls(is_pull).len() == 1).await;
    assert_eq!(rig.record("match-1").config.as_deref(), Some(CONFIG));
}

#[tokio::test(start_paused = true)]
async fn a_fetching_server_carries_on_after_a_restart() {
    // Review Focus 4. The record is what an agent leaves that went away during the pull.
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    let mut record = stored("match-1", ServerState::Fetching, None);
    record.server.status.port = None;
    record.package = None;
    record.config = Some(CONFIG.into());
    // The agent ran with another `--advertise-addr` before.
    record.server.status.address = Some("198.51.100.7".into());
    rig.save(&record);
    let listed = rig.reopen().await;
    assert_eq!(listed[0].status.state, ServerState::Fetching);
    assert_eq!(listed[0].status.address.as_deref(), Some("192.0.2.10"));
    assert!(rig.quiet());
    settle(|| rig.calls(is_pull).len() == 1).await;
    rig.containers.hold_pull(false);
    let ready = rig.until(ServerState::Ready).await;
    assert_eq!(ready.spec.name, "match-1");
    assert_eq!(ready.status.address.as_deref(), Some("192.0.2.10"));
    let written = std::fs::read_to_string(rig.config_file("match-1")).unwrap();
    assert_eq!(written, CONFIG);
    assert_eq!(rig.record("match-1").config, None);
    assert_eq!(rig.calls(is_start).len(), 1);
}

/// The user name of `registry_login`.
const LOGIN_USER: &str = "puller";

/// A login for the host of `IMAGE` with `password`.
fn registry_login(password: &str) -> RegistryLogin {
    RegistryLogin {
        registry: "registry.test".into(),
        username: LOGIN_USER.into(),
        password: password.into(),
    }
}

/// A pull of `image` that sent `registry_login`.
fn pull_with_login(image: &str) -> Call {
    Call::Pull(image.into(), Some(LOGIN_USER.into()))
}

/// The record an earlier run left for `match-1` during its pull, with `spawn`'s spec.
fn fetching_record(spawn: &Spawn) -> Record {
    let mut record = stored("match-1", ServerState::Fetching, None);
    record.server.spec = spawn.spec();
    record.spec_digest = spec_digest(spawn);
    record.server.status.port = None;
    record.package = None;
    record.config = Some(CONFIG.into());
    record
}

/// A rig whose agent started again with `record` in `fetching` on disk and has had no
/// welcome yet. The package's image is not on the box.
async fn fetching_before_the_first_welcome(record: &Record) -> Rig {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.save(record);
    let listed = rig.reopen_unwelcomed().await;
    assert_eq!(listed[0].status.state, ServerState::Fetching);
    rig
}

#[tokio::test(start_paused = true)]
async fn a_fetching_server_of_an_earlier_run_pulls_after_the_first_welcome() {
    let mut rig = fetching_before_the_first_welcome(&fetching_record(&spec("match-1"))).await;
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.calls(is_pull).is_empty());
    assert_eq!(
        rig.servers.attach().0[0].status.state,
        ServerState::Fetching
    );
    rig.servers.welcomed(vec![registry_login("p")]);
    assert_eq!(rig.until(ServerState::Starting).await.spec.name, "match-1");
    assert_eq!(rig.calls(is_pull), [pull_with_login(IMAGE)]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_a_server_that_waits_for_the_first_welcome() {
    // The wait for a welcome has no end of its own, so a stop must end it.
    let mut rig = fetching_before_the_first_welcome(&fetching_record(&spec("match-1"))).await;
    rig.servers.stop("match-1").await.unwrap();
    let stopped = rig.until(ServerState::Stopped).await;
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert!(rig.calls(is_pull).is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_lifetime_ends_a_server_that_waits_for_the_first_welcome() {
    let mut record = fetching_record(&with_lifetime("match-1", 60));
    record.deadline = Some(unix_now() + 60);
    let mut rig = fetching_before_the_first_welcome(&record).await;
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert_lifetime_end(&mut rig, "match-1").await;
    assert!(rig.calls(is_pull).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_dropped_link_keeps_the_logins() {
    let mut rig = Rig::new().await;
    rig.servers.welcomed(vec![registry_login("p")]);
    rig.pull_needed();
    rig.ready("k1").await;
    assert_eq!(rig.calls(is_pull), [pull_with_login(IMAGE)]);
    // No second welcome comes before the next spawn.
    let zone = "registry.test/games/zone:1";
    rig.containers.offer(zone, "sha256:zone1", Some(GAME));
    let mut spawn = spec("k2");
    spawn.package = "zone:1".into();
    rig.servers.spawn(spawn).await.unwrap();
    rig.until(ServerState::Ready).await;
    assert_eq!(
        rig.calls(is_pull),
        [pull_with_login(IMAGE), pull_with_login(zone)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_pull_names_no_password() {
    let logs = Logs::global();
    let mut rig = Rig::new().await;
    rig.servers
        .welcomed(vec![registry_login("marker-password")]);
    rig.pull_needed();
    rig.containers.fail_pull(Some("unauthorized"));
    rig.servers.spawn(spec("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::ImagePullFailed));
    assert_eq!(rig.calls(is_pull), [pull_with_login(IMAGE)]);
    let message = failed.status.message.unwrap_or_default();
    assert!(!message.contains("marker-password"), "{message}");
    let saved = std::fs::read_to_string(rig.root.path().join("meta/k1.json")).unwrap();
    assert!(!saved.contains("marker-password"), "{saved}");
    let logged = logs.text();
    // Docker's error is in the log, so the capture hears this pull.
    assert!(logged.contains("unauthorized"), "{logged}");
    assert!(!logged.contains("marker-password"), "{logged}");
}

#[tokio::test(start_paused = true)]
async fn a_server_that_ends_in_fetching_keeps_no_config() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.fail_pull(Some("pull access denied"));
    rig.servers.spawn(spec("match-1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    assert_eq!(rig.record("match-1").config, None);
}

#[tokio::test(start_paused = true)]
async fn an_ended_record_that_still_holds_a_config_loses_it_at_start() {
    let mut rig = Rig::new().await;
    let mut record = stored("match-1", ServerState::Failed, None);
    // No password, so the config alone is what the start must clear.
    record.password.clear();
    record.config = Some(CONFIG.into());
    rig.save(&record);
    assert!(rig.record("match-1").config.is_some());
    let listed = rig.reopen().await;
    assert_eq!(listed[0].status.state, ServerState::Failed);
    assert_eq!(rig.record("match-1").config, None);
}

#[tokio::test(start_paused = true)]
async fn a_fetching_server_with_a_stop_asked_for_ends_stopped_at_a_restart() {
    let mut rig = Rig::new().await;
    let mut record = stored("match-1", ServerState::Fetching, None);
    record.config = Some(CONFIG.into());
    record.stop_asked = Some(StopReason::Requested);
    rig.save(&record);
    let listed = rig.reopen().await;
    assert_eq!(listed[0].status.state, ServerState::Stopped);
    assert_eq!(listed[0].status.reason, Some(EndReason::Requested));
    assert_eq!(rig.record("match-1").config, None);
    assert!(rig.calls(is_pull).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_fetching_record_with_an_exited_container_of_its_name_is_not_pulled_again() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("match-1"));
    rig.containers.exit(&container, 1);
    let mut record = stored("match-1", ServerState::Fetching, None);
    record.config = Some(CONFIG.into());
    rig.save(&record);
    let listed = rig.reopen().await;
    assert_eq!(listed[0].status.state, ServerState::Failed);
    assert_eq!(listed[0].status.reason, Some(EndReason::AgentRestarted));
    assert_eq!(rig.record("match-1").config, None);
    assert!(rig.calls(is_pull).is_empty());
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn a_fetching_record_without_a_config_ends_as_agent_restarted() {
    let mut rig = Rig::new().await;
    let mut record = stored(STORED, ServerState::Fetching, None);
    record.server.status.port = None;
    record.package = None;
    rig.save(&record);
    let listed = rig.reopen().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status.state, ServerState::Failed);
    assert_eq!(listed[0].status.reason, Some(EndReason::AgentRestarted));
    assert!(listed[0].status.message.is_some());
    assert_eq!(rig.record(STORED).server, listed[0]);
    assert!(rig.quiet());
}

#[test]
fn the_debug_form_of_a_record_hides_the_config() {
    let mut record = stored("match-1", ServerState::Fetching, None);
    record.config = Some("set g_password \"secret\"\n".into());
    assert!(!format!("{record:?}").contains("secret"));
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_without_its_container_fails_with_agent_restarted() {
    let mut rig = Rig::new().await;
    rig.save(&stored(STORED, ServerState::Starting, None));
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Failed);
    assert_eq!(list[0].status.reason, Some(EndReason::AgentRestarted));
    assert_eq!(rig.record(STORED).server, list[0]);
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_with_its_container_is_probed_again() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Starting, Some(&container)));
    rig.consoles.fail_next(usize::MAX);
    let opened = Instant::now();
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Starting);
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::StartTimeout));
    assert_eq!(opened.elapsed(), START_TIMEOUT);
    assert_eq!(rig.calls(is_kill), [Call::Kill(container)]);
    assert_eq!(
        rig.consoles.opened(),
        [(27960, STORED_PASSWORD.to_string())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_that_answers_after_a_restart_becomes_ready() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Starting, Some(&container)));
    rig.reopen().await;
    assert_eq!(rig.next().await.status.state, ServerState::Ready);
}

#[tokio::test(start_paused = true)]
async fn a_ready_server_with_its_container_is_watched_again() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let record = stored(STORED, ServerState::Ready, Some(&container));
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, [record.server]);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.quiet());
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.exit_code, Some(139));
    assert!(crashed.status.log_tail.is_some());
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn an_exited_container_of_a_ready_server_is_a_crash() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 1);
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Ready);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.exit_code, Some(1));
    assert!(crashed.status.log_tail.is_some());
}

#[tokio::test(start_paused = true)]
async fn a_ready_server_without_its_container_is_crashed() {
    let mut rig = Rig::new().await;
    rig.save(&stored(STORED, ServerState::Ready, None));
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Crashed);
    assert_eq!(list[0].status.reason, None);
    assert_eq!(list[0].status.exit_code, None);
    assert_eq!(list[0].status.log_tail, None);
    assert_eq!(rig.record(STORED).server, list[0]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_stopping_server_with_its_container_finishes_the_stop() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let mut record = stored(STORED, ServerState::Stopping, Some(&container));
    record.stop_asked = Some(StopReason::Requested);
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Stopping);
    let stopped = rig.next().await;
    assert_eq!(stopped.status.state, ServerState::Stopped);
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert_eq!(rig.calls(is_kill), [Call::Kill(container.clone())]);
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn a_stopping_server_without_its_container_is_stopped() {
    let mut rig = Rig::new().await;
    // A stop asked for while the server was ready, before its state changed.
    let mut record = stored(STORED, ServerState::Ready, None);
    record.stop_asked = Some(StopReason::Requested);
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Stopped);
    assert_eq!(list[0].status.reason, Some(EndReason::Requested));
    assert_eq!(rig.record(STORED).server, list[0]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_with_its_container_has_the_container_removed() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 139);
    let mut record = stored(STORED, ServerState::Crashed, Some(&container));
    record.server.status.exit_code = Some(139);
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, [record.server]);
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
    assert!(rig.calls(is_kill).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_running_container_without_a_record_is_listed_as_unmanaged() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("s-lost00000001"));
    let list = rig.reopen().await;
    assert_eq!(list, [unmanaged("s-lost00000001", &container)]);
}

#[tokio::test(start_paused = true)]
async fn a_running_container_with_an_unreadable_record_is_listed_as_unmanaged() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let file = rig.root.path().join("meta").join(format!("{STORED}.json"));
    std::fs::write(file, "{ not json").unwrap();
    let list = rig.reopen().await;
    assert_eq!(list, [unmanaged(STORED, &container)]);
}

#[tokio::test(start_paused = true)]
async fn a_label_that_is_no_server_name_is_listed_under_the_container_id() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("../../etc\n"));
    let list = rig.reopen().await;
    assert_eq!(
        list,
        [unmanaged(&format!("unmanaged.{container}"), &container)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_label_too_long_for_a_request_is_listed_under_the_container_id() {
    let mut rig = Rig::new().await;
    // A server name is at most 63 characters.
    let longest = "a".repeat(63);
    let too_long = "b".repeat(64);
    let kept = rig.containers.place(Some(&longest));
    let renamed = rig.containers.place(Some(&too_long));
    let list = rig.reopen().await;
    let expected = [
        unmanaged(&longest, &kept),
        unmanaged(&format!("unmanaged.{renamed}"), &renamed),
    ];
    assert_eq!(list, expected);
    let stop = serde_json::json!({"type": "stop", "id": 1, "name": longest});
    assert!(gspawn_protocol::BrokerMessage::parse(&stop.to_string()).is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_container_is_matched_by_its_label_when_the_record_has_no_container_id() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Ready, None));
    let list = rig.reopen().await;
    assert_eq!(list.len(), 1, "no unmanaged entry: {list:?}");
    assert_eq!(list[0].status.state, ServerState::Ready);
    rig.containers.exit(&container, 139);
    assert_eq!(rig.next().await.status.exit_code, Some(139));
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn a_server_found_at_start_gets_the_current_address() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let mut record = stored(STORED, ServerState::Ready, Some(&container));
    record.server.status.address = Some("198.51.100.7".into());
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list[0].status.address.as_deref(), Some("192.0.2.10"));
    assert_eq!(rig.record(STORED).server, list[0]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_command_works_on_a_server_found_after_a_restart() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    rig.reopen().await;
    rig.consoles.script("status", Ok("map oa_dm1\n".into()));
    let output = rig.servers.command(STORED, "status").await;
    assert_eq!(output.unwrap(), "map oa_dm1\n");
    assert_eq!(
        rig.consoles.opened(),
        [(27960, STORED_PASSWORD.to_string())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_name_stays_taken_after_a_restart() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    rig.reopen().await;
    let again = rig.servers.spawn(spec(STORED)).await.unwrap();
    assert_eq!(again.spec.name, STORED);
    assert_eq!(again.status.state, ServerState::Ready);
    let mut other = spec(STORED);
    other.config = "map other\n".into();
    assert_eq!(
        error_code(rig.servers.spawn(other).await),
        ErrorCode::NameConflict
    );
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_unmanaged_container_can_only_be_stopped() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("s-lost00000001"));
    rig.reopen().await;
    let refused = rig.servers.command("s-lost00000001", "status").await;
    assert_eq!(error_code(refused), ErrorCode::NotReady);
    let refused = rig.servers.status("s-lost00000001").await;
    assert_eq!(error_code(refused), ErrorCode::NotReady);
    rig.servers.stop("s-lost00000001").await.unwrap();
    assert_eq!(rig.calls(is_kill), [Call::Kill(container)]);
    // The container and its files stay for the box owner.
    assert!(rig.calls(is_remove).is_empty());
}

#[tokio::test(start_paused = true)]
async fn stopping_an_unmanaged_server_publishes_stopped_and_drops_it() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("s-lost00000001"));
    rig.reopen().await;
    rig.servers.stop("s-lost00000001").await.unwrap();
    let stopped = rig.next().await;
    let mut expected = unmanaged("s-lost00000001", &container);
    expected.status.state = ServerState::Stopped;
    expected.status.reason = Some(EndReason::Requested);
    assert_eq!(stopped, expected);
    assert!(rig.quiet(), "one event");
    assert!(rig.servers.attach().0.is_empty());
    assert_eq!(
        error_code(rig.servers.stop("s-lost00000001").await),
        ErrorCode::UnknownServer
    );
}

#[tokio::test(start_paused = true)]
async fn an_unmanaged_server_counts_toward_the_limit() {
    let mut rig = Rig::with(1, |_| true).await;
    rig.containers.place(Some("s-lost00000001"));
    rig.reopen().await;
    assert_eq!(
        error_code(rig.servers.spawn(spec("k1")).await),
        ErrorCode::ServerLimit
    );
}

#[tokio::test(start_paused = true)]
async fn a_docker_outage_at_start_does_not_crash_a_ready_server() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let record = stored(STORED, ServerState::Ready, Some(&container));
    rig.save(&record);
    rig.containers.fail_lists(usize::MAX);
    rig.containers.fail_waits(3);
    let list = rig.reopen().await;
    assert_eq!(list, std::slice::from_ref(&record.server));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(rig.quiet());
    assert_eq!(rig.record(STORED).server, record.server);
    // Docker is back: the server is watched as before.
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_server_without_a_container_id_waits_for_docker_at_start() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Starting, None));
    rig.save(&stored("stored-2", ServerState::Ready, None));
    rig.containers.fail_lists(3);
    let opened = Instant::now();
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Starting);
    assert_eq!(list[1].status.state, ServerState::Ready);
    tokio::time::sleep(Duration::from_secs(9)).await;
    assert!(rig.quiet(), "nothing is decided while Docker cannot list");
    // The listing works again: the starting server has its container, the ready one has none.
    let mut seen = [rig.next().await, rig.next().await];
    seen.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
    assert!(opened.elapsed() >= Duration::from_secs(10));
    assert_eq!(seen[0].status.state, ServerState::Ready);
    assert_eq!(seen[1].status.state, ServerState::Crashed);
    assert_eq!(rig.record(STORED).container_id, Some(container));
}

#[tokio::test(start_paused = true)]
async fn an_unmanaged_container_that_exits_is_dropped_with_one_event() {
    let mut rig = Rig::with(1, |_| true).await;
    let container = rig.containers.place(Some("s-lost00000001"));
    rig.reopen().await;
    rig.containers.exit(&container, 2);
    let crashed = rig.next().await;
    let mut expected = unmanaged("s-lost00000001", &container);
    expected.status.state = ServerState::Crashed;
    expected.status.exit_code = Some(2);
    assert_eq!(crashed, expected);
    assert!(rig.quiet(), "one event");
    assert!(rig.servers.attach().0.is_empty());
    assert!(
        rig.calls(|c| matches!(c, Call::Kill(_) | Call::Remove(_)))
            .is_empty()
    );
    // The slot is free again.
    rig.servers.spawn(spec("k1")).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_running_container_of_an_ended_record_is_listed_as_unmanaged() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let mut record = stored(STORED, ServerState::Crashed, Some(&container));
    record.server.status.message = Some("the agent failed while it ran the server".into());
    rig.save(&record);
    let list = rig.reopen().await;
    let derived = format!("unmanaged.{container}");
    assert_eq!(
        list,
        [record.server.clone(), unmanaged(&derived, &container)]
    );
    assert!(rig.calls(is_remove).is_empty());
    rig.servers.stop(&derived).await.unwrap();
    assert_eq!(rig.calls(is_kill), [Call::Kill(container)]);
    assert!(rig.calls(is_remove).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_running_container_wins_over_an_exited_one_with_the_same_label() {
    let mut rig = Rig::new().await;
    let named = rig.containers.place(Some(STORED));
    rig.containers.exit(&named, 0);
    let running = rig.containers.place(Some(STORED));
    let record = stored(STORED, ServerState::Ready, Some(&named));
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, [record.server], "no unmanaged entry");
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(rig.quiet(), "the running container is watched");
    rig.containers.exit(&running, 139);
    assert_eq!(rig.next().await.status.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_stop_in_progress_waits_for_docker_after_an_outage_at_start() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let mut record = stored(STORED, ServerState::Stopping, Some(&container));
    record.stop_asked = Some(StopReason::Requested);
    rig.save(&record);
    rig.containers.fail_lists(usize::MAX);
    rig.containers.fail_waits(4);
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Stopping);
    // Four failed waits, 5 seconds apart: no answer from Docker for 20 seconds.
    tokio::time::sleep(Duration::from_secs(19)).await;
    assert!(rig.quiet(), "not stopped before Docker answers");
    assert_eq!(
        rig.record(STORED).server.status.state,
        ServerState::Stopping
    );
    let stopped = rig.next().await;
    assert_eq!(stopped.status.state, ServerState::Stopped);
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
}

#[tokio::test(start_paused = true)]
async fn a_container_without_an_id_is_not_listed() {
    let mut rig = Rig::new().await;
    rig.containers.place_as("", Some("../x"));
    assert!(rig.reopen().await.is_empty());
}

/// What the agent lists for the stored server while it cannot read its definition.
fn orphaned(container_id: &str) -> Server {
    let mut server = unmanaged(STORED, container_id);
    server.spec = spec(STORED).spec();
    server
}

#[tokio::test(start_paused = true)]
async fn a_record_whose_definition_no_longer_parses_is_unmanaged() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let unparsed = unreadable(stored(STORED, ServerState::Ready, Some(&container)));
    let mut without = stored(STORED, ServerState::Ready, Some(&container));
    without.package = None;
    for record in [unparsed, without] {
        rig.save(&record);
        let list = rig.reopen().await;
        assert_eq!(list, [orphaned(&container)]);
        assert!(rig.record(STORED) == record, "the record is untouched");
    }
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.quiet());
    assert!(
        rig.calls(|c| matches!(c, Call::Kill(_) | Call::Remove(_)))
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn a_record_whose_definition_parses_again_brings_the_server_back() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let record = stored(STORED, ServerState::Ready, Some(&container));
    rig.save(&unreadable(record.clone()));
    rig.reopen().await;
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, std::slice::from_ref(&record.server));
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_definition_is_unreadable_is_kept_while_docker_cannot_list() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let record = unreadable(stored(STORED, ServerState::Ready, Some(&container)));
    rig.save(&record);
    rig.containers.fail_lists(usize::MAX);
    let list = rig.reopen().await;
    assert_eq!(list, [orphaned(&container)]);
    assert!(rig.record(STORED) == record, "the record is untouched");
}

#[tokio::test(start_paused = true)]
async fn stopping_a_server_whose_definition_is_unreadable_saves_it_as_stopped() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&unreadable(stored(
        STORED,
        ServerState::Ready,
        Some(&container),
    )));
    rig.reopen().await;
    rig.servers.stop(STORED).await.unwrap();
    let saved = rig.record(STORED).server;
    assert_eq!(saved.status.state, ServerState::Stopped);
    assert_eq!(saved.status.reason, Some(EndReason::Requested));
    assert_eq!(
        saved.status.port,
        Some(27960),
        "the server as it was spawned"
    );
    assert_eq!(rig.next().await, saved);
    assert_eq!(rig.servers.attach().0, std::slice::from_ref(&saved));
    // The next start finds an ended server and its exited container.
    let list = rig.reopen().await;
    assert_eq!(list, [saved]);
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_definition_is_unreadable_and_whose_container_exited_is_crashed() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 1);
    rig.save(&unreadable(stored(
        STORED,
        ServerState::Ready,
        Some(&container),
    )));
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Crashed);
    assert_eq!(
        list[0].status.message.as_deref(),
        Some("the agent cannot read the server's definition")
    );
    assert_eq!(rig.record(STORED).server, list[0]);
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_record_finds_its_container_by_id_after_a_new_enrollment() {
    let mut rig = Rig::new().await;
    // The container carries the agent ID of an earlier enrollment.
    let container = rig.containers.place_for("agent-0", Some(STORED));
    let record = stored(STORED, ServerState::Ready, Some(&container));
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, std::slice::from_ref(&record.server));
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.quiet(), "the container is watched");
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.exit_code, Some(139));
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn a_ready_server_whose_container_is_gone_crashes_once_docker_says_so() {
    let mut rig = Rig::new().await;
    rig.save(&stored(STORED, ServerState::Ready, Some("c9")));
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Ready);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(crashed.status.exit_code, None);
    assert_eq!(crashed.status.log_tail, None);
    assert_eq!(
        rig.calls(|c| matches!(c, Call::Wait(_))),
        [Call::Wait("c9".into())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_whose_container_is_gone_fails_once_docker_says_so() {
    let mut rig = Rig::new().await;
    rig.save(&stored(STORED, ServerState::Starting, Some("c9")));
    rig.reopen().await;
    let failed = rig.next().await;
    assert_eq!(failed.status.state, ServerState::Failed);
    assert_eq!(failed.status.reason, Some(EndReason::ExitedBeforeReady));
    assert_eq!(failed.status.exit_code, None);
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_definition_is_unreadable_and_whose_container_is_gone_is_saved_as_crashed() {
    let mut rig = Rig::new().await;
    rig.save(&unreadable(stored(STORED, ServerState::Ready, Some("c9"))));
    assert_eq!(rig.reopen().await, [orphaned("c9")]);
    let crashed = rig.next().await;
    assert_eq!(crashed.status.state, ServerState::Crashed);
    assert_eq!(rig.record(STORED).server, crashed);
    assert_eq!(rig.servers.attach().0, [crashed]);
}

#[test]
fn a_spawn_without_settings_keeps_its_digest() {
    // Pinned, so a change to how a spec is hashed is seen. After a release such a
    // change would make a repeated spawn of a saved server a conflict.
    assert_eq!(
        spec_digest(&spec("k1")),
        "7ecbd50dcd13dd79efb8bb3535de7034b34bf3b9156c6c7d1bf5e9e0419e8011"
    );
    // The name is not part of the digest.
    assert_eq!(spec_digest(&spec("k2")), spec_digest(&spec("k1")));
}

fn with_setting(key: &str, name: &str, value: &str) -> Spawn {
    let mut spawn = spec(key);
    spawn.settings.insert(name.into(), value.into());
    spawn
}

#[tokio::test(start_paused = true)]
async fn the_container_starts_with_the_settings_of_the_spawn() {
    let mut rig = Rig::new().await;
    rig.servers
        .spawn(with_setting("k1", "mode", "duel"))
        .await
        .unwrap();
    rig.until(ServerState::Ready).await;
    let started = rig.containers.started();
    assert_eq!(
        started[0].command,
        [
            "/bin/arena",
            "--port",
            "27960",
            "--mode",
            "duel",
            "--mod",
            "base"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_setting_the_package_does_not_take_ends_in_failed() {
    let mut rig = Rig::new().await;
    let spawned = rig.servers.spawn(with_setting("k1", "nosuch", "1")).await;
    assert!(spawned.is_ok(), "{spawned:?}");
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::SettingNotAllowed));
    assert_eq!(
        failed.status.message.as_deref(),
        Some("the game has no setting nosuch")
    );
    assert_eq!(failed.status.port, None);
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_setting_value_the_package_does_not_admit_ends_in_failed() {
    let mut rig = Rig::new().await;
    let cases = [
        ("k1", "mode", "+quit"),
        ("k2", "mode", "ctf"),
        ("k3", "mod", "a+b"),
    ];
    for (key, name, value) in cases {
        rig.servers
            .spawn(with_setting(key, name, value))
            .await
            .unwrap();
        let failed = rig.until(ServerState::Failed).await;
        assert_eq!(failed.status.reason, Some(EndReason::SettingNotAllowed));
        assert_eq!(
            failed.status.message,
            Some(format!(
                "the game does not admit that value for the setting {name}"
            ))
        );
    }
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_retry_with_the_same_settings_finds_its_server() {
    let rig = Rig::new().await;
    let first = rig.servers.spawn(with_setting("k1", "mode", "duel")).await;
    let retry = rig.servers.spawn(with_setting("k1", "mode", "duel")).await;
    assert_eq!(first.unwrap(), retry.unwrap());
    assert_eq!(rig.servers.attach().0.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_retry_with_other_settings_is_a_conflict() {
    let rig = Rig::new().await;
    rig.servers
        .spawn(with_setting("k1", "mode", "duel"))
        .await
        .unwrap();
    for other in [
        with_setting("k1", "mode", "ffa"),
        with_setting("k1", "mod", "duel"),
        spec("k1"),
    ] {
        assert_eq!(
            error_code(rig.servers.spawn(other).await),
            ErrorCode::NameConflict
        );
    }
}

#[test]
fn a_spawn_with_a_setting_keeps_its_digest() {
    // Pinned, so a change to how settings are hashed is seen. After a release
    // such a change would make a repeated spawn of a saved server a conflict.
    let spawn = with_setting("k1", "mode", "duel");
    assert_eq!(
        spec_digest(&spawn),
        "467ebc147c678d8c733ec04e05d4cafe0e33c245d13db6108b3aeaaec7344bfd"
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_needs_no_image_to_handle_a_ready_server() {
    let mut rig = Rig::new().await;
    rig.containers.remove_image(IMAGE);
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Ready);
    rig.consoles.script("status", Ok("map oa_dm1\n".into()));
    let output = rig.servers.command(STORED, "status").await;
    assert_eq!(output.unwrap(), "map oa_dm1\n");
    assert!(
        rig.calls(|c| matches!(c, Call::Image(_) | Call::Pull(..)))
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_while_docker_is_down_keeps_a_ready_server() {
    let mut rig = Rig::new().await;
    rig.containers.remove_image(IMAGE);
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    rig.containers.fail_lists(1);
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Ready);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(rig.quiet());
    rig.consoles.script("status", Ok("map oa_dm1\n".into()));
    let output = rig.servers.command(STORED, "status").await;
    assert_eq!(output.unwrap(), "map oa_dm1\n");
}

#[tokio::test(start_paused = true)]
async fn a_moved_tag_does_not_change_a_running_server() {
    let mut rig = Rig::new().await;
    let moved = GAME.replace("quit_command = \"quit\"", "quit_command = \"killserver\"");
    assert_ne!(moved, GAME);
    rig.containers
        .add_image(IMAGE, "sha256:moved", Some(&moved));
    let container = rig.containers.place(Some(STORED));
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    rig.reopen().await;
    rig.servers.stop(STORED).await.unwrap();
    let commands = rig.consoles.commands();
    assert!(commands.contains(&"quit".to_string()), "{commands:?}");
    assert!(
        !commands.contains(&"killserver".to_string()),
        "{commands:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn packages_lists_what_the_box_holds_below_a_trusted_prefix() {
    let rig = Rig::new().await;
    let containers = &rig.containers;
    containers.add_image("registry.test/games/broken:1", "sha256:b", Some("nonsense"));
    containers.add_image("other.test/x/arena:1", "sha256:o", Some(GAME));
    containers.add_image("<none>:<none>", "sha256:n", Some(GAME));
    assert_eq!(rig.servers.packages().await, ["arena:1"]);
}

#[tokio::test(start_paused = true)]
async fn packages_is_empty_when_docker_does_not_answer() {
    let rig = Rig::new().await;
    rig.containers.fail_images(1);
    assert!(rig.servers.packages().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn packages_is_empty_when_docker_takes_longer_than_5_seconds() {
    let rig = Rig::new().await;
    rig.containers.hold_packaged(true);
    let asked = Instant::now();
    assert!(rig.servers.packages().await.is_empty());
    assert_eq!(asked.elapsed(), Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn a_claimed_port_stays_out_of_the_record_and_from_other_servers() {
    let rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    let first = rig.servers.spawn(spec("k1")).await.unwrap().spec.name;
    let second = rig.servers.spawn(spec("k2")).await.unwrap().spec.name;
    settle(|| rig.calls(is_pull).len() == 2).await;
    let one_port = GAME.replace("last = 27999", "last = 27960");
    let definition = Definition::parse(&one_port).unwrap();
    let shared = &rig.servers.shared;
    let record_of = |name: &str| shared.lock()[name].record.clone();
    let claimed = shared.claim_port(&record_of(&first), &definition);
    assert_eq!(claimed.ok().map(|(port, _)| port), Some(27960));
    // Until the commit to `starting`, nothing shows the port.
    assert_eq!(record_of(&first).server.status.port, None);
    let listed = rig.servers.attach().0;
    assert!(listed.iter().all(|s| s.status.port.is_none()), "{listed:?}");
    assert!(shared.claim_port(&record_of(&second), &definition).is_err());
}

#[tokio::test(start_paused = true)]
async fn a_stop_answers_success_when_a_spawn_takes_the_name_before_its_reply() {
    let mut rig = Rig::new().await;
    fail_with_the_removal_held(&mut rig, "match-1").await;
    // The spawn asks first, so it wakes first when the server's task is over. It drops
    // the failed server and puts a live one under the name before the stop looks again.
    let again = spawn_task(&rig, "match-1");
    let_others_run().await;
    let servers = rig.servers.clone();
    let stop = tokio::spawn(async move { servers.stop("match-1").await });
    let_others_run().await;
    assert!(!again.is_finished() && !stop.is_finished());
    rig.containers.hold_remove(false);
    let fresh = again.await.unwrap().unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    stop.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_sweep_leaves_a_failed_server_that_a_spawn_drops() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    rig.containers.hold_remove(true);
    let again = spawn_task(&rig, "match-1");
    // The task's own removal, then the spawn's, which is held.
    settle(|| rig.calls(is_remove).len() == 2).await;
    tokio::time::sleep(SWEEP_EVERY).await;
    let_others_run().await;
    assert_eq!(
        rig.calls(is_remove).len(),
        2,
        "the sweep asks for no removal"
    );
    assert!(!again.is_finished());
    assert_eq!(rig.servers.attach().0.len(), 1);
    rig.containers.hold_remove(false);
    let fresh = again.await.unwrap().unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    assert_eq!(rig.servers.attach().0.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_sweep_does_not_drop_a_failed_server_that_a_spawn_drops() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("match-1").await;
    // The sweep removes the container, so the server is due once `KEEP` has passed.
    tokio::time::sleep(SWEEP_EVERY).await;
    settle(|| rig.calls(is_remove).len() == 2).await;
    rig.containers.hold_remove(true);
    let again = spawn_task(&rig, "match-1");
    settle(|| rig.calls(is_remove).len() == 3).await;
    tokio::time::sleep(KEEP + SWEEP_EVERY).await;
    let_others_run().await;
    assert_eq!(
        rig.servers.attach().0.len(),
        1,
        "the failed server is still listed"
    );
    assert!(rig.servers.attach().0[0].status.state == ServerState::Failed);
    rig.containers.hold_remove(false);
    let fresh = again.await.unwrap().unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
}

/// The server log the agent saved for the server `name`, `None` when it saved none.
fn server_log(rig: &Rig, name: &str) -> Option<String> {
    let path = Store::open(rig.root.path()).unwrap().log_path(name);
    std::fs::read_to_string(path).ok()
}

fn is_save_log_or_remove(call: &Call) -> bool {
    matches!(call, Call::SaveLog(_) | Call::Remove(_))
}

fn is_save_log(call: &Call) -> bool {
    matches!(call, Call::SaveLog(_))
}

#[tokio::test(start_paused = true)]
async fn a_stopped_server_leaves_its_log() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.set_log(vec!["one".into(), "two".into()]);
    rig.servers.stop(&name).await.unwrap();
    assert_eq!(server_log(&rig, &name).as_deref(), Some("one\ntwo\n"));
    settle(|| rig.calls(is_remove).len() == 1).await;
    assert_eq!(
        rig.calls(is_save_log_or_remove),
        [Call::SaveLog("c1".into()), Call::Remove("c1".into())]
    );
}

#[tokio::test(start_paused = true)]
async fn the_log_is_written_before_the_end_is_published() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.hold_save_log(true);
    let servers = Arc::clone(&rig.servers);
    let stop = tokio::spawn(async move { servers.stop("k1").await });
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    // The fake's quit does not end the server, so the container is killed after the grace.
    tokio::time::sleep(STOP_GRACE).await;
    let_others_run().await;
    assert_eq!(rig.calls(is_save_log), [Call::SaveLog("c1".into())]);
    assert!(rig.quiet(), "no end while the log is copied");
    rig.containers.hold_save_log(false);
    assert_eq!(rig.next().await.status.state, ServerState::Stopped);
    assert!(server_log(&rig, &name).is_some());
    stop.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_crashed_server_leaves_its_log() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.exit("c1", 139);
    rig.until(ServerState::Crashed).await;
    assert_eq!(server_log(&rig, &name).as_deref(), Some("log line\n"));
}

#[tokio::test(start_paused = true)]
async fn a_server_that_did_not_answer_in_time_leaves_its_log() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(spec("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::StartTimeout));
    assert_eq!(server_log(&rig, "k1").as_deref(), Some("log line\n"));
}

#[tokio::test(start_paused = true)]
async fn an_abandoned_server_leaves_its_log() {
    let mut rig = Rig::new().await;
    rig.consoles.panic_next();
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    assert_eq!(server_log(&rig, "k1").as_deref(), Some("log line\n"));
}

#[tokio::test(start_paused = true)]
async fn a_log_copy_that_panics_still_ends_the_server() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    // In the end of the server's task, then again in the end of the abandoned server.
    rig.containers.panic_on("save_log");
    rig.servers.stop(&name).await.unwrap();
    let state = rig.servers.attach().0[0].status.state.clone();
    assert!(ended(&state), "{state:?}");
    assert_eq!(server_log(&rig, &name), None);
}

#[tokio::test(start_paused = true)]
async fn a_server_that_ended_in_fetching_has_no_log() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("k1")).await.unwrap();
    rig.servers.stop("k1").await.unwrap();
    rig.until(ServerState::Stopped).await;
    assert_eq!(server_log(&rig, "k1"), None);
    assert!(rig.calls(is_save_log).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_failed_log_copy_does_not_change_the_end() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    // The copy before the end, and the one again before the removal.
    rig.containers.fail_save_log(2);
    rig.servers.stop(&name).await.unwrap();
    let stopped = rig.until(ServerState::Stopped).await;
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert_eq!(server_log(&rig, &name), None);
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

#[tokio::test(start_paused = true)]
async fn the_sweep_keeps_the_log_before_it_removes_the_container() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    // Both copies at the end fail, and so does the removal, as in a Docker hiccup.
    rig.containers.fail_save_log(2);
    rig.containers.fail_removes(1);
    rig.servers.stop(&name).await.unwrap();
    settle(|| rig.calls(is_remove).len() == 1).await;
    assert_eq!(server_log(&rig, &name), None);
    tokio::time::sleep(SWEEP_EVERY).await;
    settle(|| rig.calls(is_remove).len() == 2).await;
    assert_eq!(server_log(&rig, &name).as_deref(), Some("log line\n"));
    let calls = rig.calls(is_save_log_or_remove);
    assert_eq!(
        calls[calls.len() - 2..],
        [Call::SaveLog("c1".into()), Call::Remove("c1".into())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_keeps_the_log_of_a_server_that_exited_meanwhile() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 1);
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    rig.reopen().await;
    rig.until(ServerState::Crashed).await;
    assert_eq!(server_log(&rig, STORED).as_deref(), Some("log line\n"));
    settle(|| rig.calls(is_remove).len() == 1).await;
    assert_eq!(
        rig.calls(is_save_log_or_remove),
        [Call::SaveLog(container.clone()), Call::Remove(container)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_keeps_the_log_of_an_ended_server_whose_container_is_left() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 139);
    rig.save(&stored(STORED, ServerState::Crashed, Some(&container)));
    rig.reopen().await;
    assert_eq!(server_log(&rig, STORED).as_deref(), Some("log line\n"));
    assert_eq!(
        rig.calls(is_save_log_or_remove),
        [Call::SaveLog(container.clone()), Call::Remove(container)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_does_not_write_a_log_twice() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 139);
    rig.save(&stored(STORED, ServerState::Crashed, Some(&container)));
    let log = Store::open(rig.root.path()).unwrap().log_path(STORED);
    std::fs::write(&log, "old").unwrap();
    rig.reopen().await;
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
    assert_eq!(server_log(&rig, STORED).as_deref(), Some("old"));
    assert!(rig.calls(is_save_log).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_unmanaged_server_with_a_kept_record_leaves_its_log_when_it_ends() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&unreadable(stored(
        STORED,
        ServerState::Ready,
        Some(&container),
    )));
    rig.reopen().await;
    rig.servers.stop(STORED).await.unwrap();
    assert_eq!(rig.record(STORED).server.status.state, ServerState::Stopped);
    assert_eq!(server_log(&rig, STORED).as_deref(), Some("log line\n"));
}

#[tokio::test(start_paused = true)]
async fn a_log_file_left_under_a_free_name_is_not_taken_over() {
    let mut rig = Rig::new().await;
    // As when the record of an ended server became unreadable and its log stayed.
    let log = Store::open(rig.root.path()).unwrap().log_path("k1");
    std::fs::write(&log, "an earlier server\n").unwrap();
    let name = rig.ready("k1").await;
    rig.containers.set_log(vec!["the new server".into()]);
    rig.servers.stop(&name).await.unwrap();
    assert_eq!(server_log(&rig, &name).as_deref(), Some("the new server\n"));
    assert_eq!(
        rig.servers.logs(&name, 50).await.unwrap(),
        ["the new server"]
    );
}

#[tokio::test(start_paused = true)]
async fn logs_of_a_ready_server_come_from_docker() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let lines: Vec<String> = (0..5).map(|n| format!("line {n}")).collect();
    rig.containers.set_log(lines);
    let logs = rig.servers.logs(&name, 3).await.unwrap();
    assert_eq!(logs, ["line 2", "line 3", "line 4"]);
    assert!(rig.calls(|c| *c == Call::LogTail("c1".into())).len() == 1);
}

#[tokio::test(start_paused = true)]
async fn logs_from_docker_keep_to_256_kib_of_the_newest_lines() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    // 1000 lines of 1 KiB each.
    let lines: Vec<String> = (0..1000)
        .map(|n| format!("{n:04}{}", "x".repeat(1020)))
        .collect();
    rig.containers.set_log(lines.clone());
    let logs = rig.servers.logs(&name, 1000).await.unwrap();
    assert_eq!(logs.iter().map(String::len).sum::<usize>(), 256 << 10);
    assert_eq!(logs, lines[1000 - 256..]);
}

#[tokio::test(start_paused = true)]
async fn logs_of_an_ended_server_come_from_its_server_log() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.set_log(vec!["one".into(), "two".into()]);
    rig.servers.stop(&name).await.unwrap();
    settle(|| rig.calls(is_remove).len() == 1).await;
    rig.containers.set_log(vec!["not the server log".into()]);
    assert_eq!(rig.servers.logs(&name, 50).await.unwrap(), ["one", "two"]);
}

#[tokio::test(start_paused = true)]
async fn logs_from_the_server_log_keep_to_256_kib_of_the_newest_lines() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    // Lines of 4 digits and 196 euro signs, 592 bytes each.
    let log: String = (0..1000)
        .map(|i| format!("{i:04}{}\n", "€".repeat(196)))
        .collect();
    let path = Store::open(rig.root.path()).unwrap().log_path("k1");
    std::fs::write(path, log).unwrap();
    let logs = rig.servers.logs("k1", 1000).await.unwrap();
    assert_eq!(logs.len(), (256 << 10) / 592);
    assert!(logs[0].starts_with(&format!("{:04}", 1000 - logs.len())));
    assert!(logs.last().unwrap().starts_with("0999"));
}

#[tokio::test(start_paused = true)]
async fn logs_of_a_fetching_server_are_empty() {
    let rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(
        rig.servers.logs("k1", 50).await.unwrap(),
        Vec::<String>::new()
    );
}

#[tokio::test(start_paused = true)]
async fn logs_of_an_unknown_server_is_unknown_server() {
    let rig = Rig::new().await;
    let refused = rig.servers.logs("k1", 50).await;
    assert_eq!(error_code(refused), ErrorCode::UnknownServer);
}

#[tokio::test(start_paused = true)]
async fn logs_of_an_unmanaged_server_come_from_docker() {
    let mut rig = Rig::new().await;
    rig.containers.place(Some("s-lost00000001"));
    rig.reopen().await;
    rig.containers.set_log(vec!["lost".into()]);
    let logs = rig.servers.logs("s-lost00000001", 50).await.unwrap();
    assert_eq!(logs, ["lost"]);
}

#[tokio::test(start_paused = true)]
async fn logs_answers_internal_when_docker_fails() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.fail_log_tails(1);
    let refused = rig.servers.logs(&name, 50).await;
    assert_eq!(error_code(refused), ErrorCode::Internal);
}

#[tokio::test(start_paused = true)]
async fn a_respawned_name_does_not_show_the_old_log() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("k1").await;
    assert!(server_log(&rig, "k1").is_some());
    rig.pull_needed();
    rig.containers.hold_pull(true);
    let fresh = rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    assert_eq!(
        rig.servers.logs("k1", 50).await.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(server_log(&rig, "k1"), None);
}

#[tokio::test(start_paused = true)]
async fn logs_of_a_fetching_server_do_not_show_a_leftover_container() {
    let rig = Rig::new().await;
    rig.containers.place_as("gspawn-k1", Some("k1"));
    rig.containers.set_log(vec!["an earlier server".into()]);
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(
        rig.servers.logs("k1", 50).await.unwrap(),
        Vec::<String>::new()
    );
    assert!(rig.calls(|c| matches!(c, Call::LogTail(_))).is_empty());
}

#[tokio::test(start_paused = true)]
async fn logs_of_a_server_whose_container_is_gone_come_from_its_server_log() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    let log = Store::open(rig.root.path()).unwrap().log_path(&name);
    std::fs::write(&log, "saved\n").unwrap();
    // The server's task has not seen the container go yet, so the server is still ready.
    rig.containers.vanish("c1");
    assert_eq!(rig.servers.logs(&name, 50).await.unwrap(), ["saved"]);
}

/// The names in the listing of the ended server `name`.
async fn artifact_names(rig: &Rig, name: &str) -> Vec<String> {
    let (listed, more) = rig.servers.artifacts(name).await.unwrap();
    assert!(!more);
    listed.into_iter().map(|a| a.name).collect()
}

/// Writes the game's log below the directory of `name`, as the game would.
fn write_games_log(rig: &Rig, name: &str) {
    let dir = files(rig, name).1.join("baseoa");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("games.log"), "Kill: 1 2 3\n").unwrap();
}

#[tokio::test(start_paused = true)]
async fn artifacts_of_an_unknown_server_and_of_a_live_one_are_refused() {
    let mut rig = Rig::new().await;
    let refused = rig.servers.artifacts("k1").await;
    assert_eq!(error_code(refused), ErrorCode::UnknownServer);

    rig.ready("ready-1").await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(spec("starting-1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    rig.consoles.fail_next(0);
    rig.ready("stopping-1").await;
    let servers = rig.servers.clone();
    tokio::spawn(async move { servers.stop("stopping-1").await });
    rig.until(ServerState::Stopping).await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("fetching-1")).await.unwrap();
    for (name, state) in [
        ("fetching-1", "fetching"),
        ("starting-1", "starting"),
        ("ready-1", "ready"),
        ("stopping-1", "stopping"),
    ] {
        let refused = rig.servers.artifacts(name).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::NotReady, "{name}");
        assert_eq!(refused.message, format!("the server is {state}"));
    }
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_lists_its_game_log_and_its_server_log() {
    for state in [
        ServerState::Stopped,
        ServerState::Crashed,
        ServerState::Failed,
    ] {
        // A rig each, because each way to the end counts the removals from the start.
        let mut rig = Rig::new().await;
        match state {
            ServerState::Stopped => stopped_server(&mut rig, "k1").await,
            ServerState::Crashed => {
                rig.ready("k1").await;
                rig.containers.exit("c1", 1);
                rig.until(ServerState::Crashed).await;
                settle(|| rig.calls(is_remove).len() == 1).await;
            }
            _ => rig.fail_before_ready("k1").await,
        }
        assert_eq!(rig.servers.attach().0[0].status.state, state);
        assert!(server_log(&rig, "k1").is_some(), "{state:?}");
        write_games_log(&rig, "k1");
        let (listed, more) = rig.servers.artifacts("k1").await.unwrap();
        assert!(!more);
        let names: Vec<&str> = listed.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["baseoa/games.log", "server.log"], "{state:?}");
        assert_eq!(listed[0].size_bytes, 12);
        assert_eq!(listed[0].sha256.len(), 64);
    }
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_lists_its_artifacts_after_a_restart() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    write_games_log(&rig, "k1");
    rig.containers.remove_image(IMAGE);
    rig.reopen().await;
    assert_eq!(
        artifact_names(&rig, "k1").await,
        ["baseoa/games.log", "server.log"]
    );
}

#[tokio::test(start_paused = true)]
async fn the_config_file_is_no_artifact() {
    let mut rig = Rig::new().await;
    let every_file = GAME.replace(
        r#"artifacts = ["baseoa/games.log"]"#,
        r#"artifacts = ["**"]"#,
    );
    rig.containers.add_image(IMAGE, IMAGE_ID, Some(&every_file));
    rig.ready("k1").await;
    assert!(rig.config_file("k1").exists());
    write_games_log(&rig, "k1");
    rig.servers.stop("k1").await.unwrap();
    rig.until(ServerState::Stopped).await;
    assert_eq!(
        artifact_names(&rig, "k1").await,
        ["baseoa/games.log", "server.log"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_record_without_a_readable_definition_lists_only_the_server_log() {
    let mut rig = Rig::new().await;
    let mut unpackaged = stored("bare-1", ServerState::Failed, None);
    unpackaged.package = None;
    rig.save(&unpackaged);
    rig.save(&unreadable(stored("unread-1", ServerState::Stopped, None)));
    rig.reopen().await;
    let store = Store::open(rig.root.path()).unwrap();
    for name in ["bare-1", "unread-1"] {
        write_games_log(&rig, name);
        std::fs::write(store.log_path(name), "saved\n").unwrap();
        assert_eq!(artifact_names(&rig, name).await, ["server.log"], "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_directory_too_deep_to_walk_answers_internal() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    let deep: PathBuf = (0..17).map(|level| format!("d{level}")).collect();
    std::fs::create_dir_all(files(&rig, "k1").1.join(deep)).unwrap();
    let refused = rig.servers.artifacts("k1").await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Internal);
    assert_eq!(
        refused.message,
        format!("cannot list the artifacts: {WALK_TOO_LARGE}")
    );
}

/// Takes the files of the ended server `k1` in hand, then purges it and spawns `k1` again, as
/// can happen while those files are walked. Leaves the new server live, or `ended` when asked.
async fn files_of_k1_then_a_new_k1(rig: &mut Rig, ended: bool) -> EndedFiles {
    stopped_server(rig, "k1").await;
    let files = rig.servers.shared.ended_files("k1").unwrap();
    rig.servers.purge("k1").await.unwrap();
    rig.ready("k1").await;
    if ended {
        rig.servers.stop("k1").await.unwrap();
        rig.until(ServerState::Stopped).await;
    }
    write_games_log(rig, "k1");
    files
}

#[tokio::test(start_paused = true)]
async fn a_read_that_meets_a_new_server_of_its_name_is_unknown_server() {
    for ended in [false, true] {
        let mut rig = Rig::new().await;
        let files = files_of_k1_then_a_new_k1(&mut rig, ended).await;
        let read = rig.servers.shared.read_ended("k1", files, Artifacts::list);
        assert_eq!(error_code(read.await), ErrorCode::UnknownServer, "{ended}");
        // The open of an upload reads the same way.
        let mut rig = Rig::new().await;
        let files = files_of_k1_then_a_new_k1(&mut rig, ended).await;
        let open = |artifacts: &Artifacts| Ok(artifacts.open("baseoa/games.log")?.is_some());
        let read = rig.servers.shared.read_ended("k1", files, open);
        assert_eq!(error_code(read.await), ErrorCode::UnknownServer, "{ended}");
    }
}

/// Starts a purge of `name` in its own task.
fn purge_task(rig: &Rig, name: &str) -> tokio::task::JoinHandle<Result<(), ProtocolError>> {
    let (servers, name) = (rig.servers.clone(), name.to_owned());
    tokio::spawn(async move { servers.purge(&name).await })
}

/// The record, the directory, the secret and the server log of `name`.
fn purged_files(rig: &Rig, name: &str) -> [PathBuf; 4] {
    let (record, dir) = files(rig, name);
    let secret = rig.root.path().join(format!("secrets/{name}.cfg"));
    let log = Store::open(rig.root.path()).unwrap().log_path(name);
    [record, dir, secret, log]
}

/// Purges the ended server `name`, which left the `container`, and checks that it is gone
/// with its container and its files and that no event was sent.
async fn purge_drops(rig: &mut Rig, name: &str, container: &str) {
    let secret = rig.root.path().join(format!("secrets/{name}.cfg"));
    std::fs::write(&secret, "rcon_password x").unwrap();
    let files = purged_files(rig, name);
    for file in &files {
        assert!(file.exists(), "{}", file.display());
    }
    rig.servers.purge(name).await.unwrap();
    assert!(rig.servers.attach().0.iter().all(|s| s.spec.name != name));
    for file in &files {
        assert!(!file.exists(), "{}", file.display());
    }
    assert!(
        rig.calls(is_remove)
            .ends_with(&[Call::Remove(container.into())])
    );
    assert!(rig.quiet());
}

/// Spawns `spec(name)`, stops it once it is ready and waits until its task has removed its
/// container. The events up to `stopped` are taken.
async fn stopped_server(rig: &mut Rig, name: &str) {
    rig.ready(name).await;
    rig.servers.stop(name).await.unwrap();
    rig.until(ServerState::Stopped).await;
    settle(|| rig.calls(is_remove).len() == 1).await;
}

#[tokio::test(start_paused = true)]
async fn purge_drops_a_stopped_server() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    purge_drops(&mut rig, "k1", "c1").await;
}

#[tokio::test(start_paused = true)]
async fn purge_drops_a_crashed_server() {
    let mut rig = Rig::new().await;
    rig.ready("k1").await;
    rig.containers.exit("c1", 1);
    rig.until(ServerState::Crashed).await;
    settle(|| rig.calls(is_remove).len() == 1).await;
    purge_drops(&mut rig, "k1", "c1").await;
}

#[tokio::test(start_paused = true)]
async fn purge_drops_a_failed_server() {
    let mut rig = Rig::new().await;
    // Its container stays, because the task's removal fails.
    rig.fail_before_ready("k1").await;
    purge_drops(&mut rig, "k1", "c1").await;
    assert_eq!(rig.calls(is_remove).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn purge_of_a_live_server_is_not_ready() {
    let mut rig = Rig::new().await;
    rig.ready("ready-1").await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(spec("starting-1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(spec("fetching-1")).await.unwrap();
    rig.containers.place(Some("s-lost00000001"));
    rig.reopen().await;
    let removals = rig.calls(is_remove).len();
    for (name, state) in [
        ("fetching-1", "fetching"),
        ("starting-1", "starting"),
        ("ready-1", "ready"),
        ("s-lost00000001", "unmanaged"),
    ] {
        let refused = rig.servers.purge(name).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::NotReady, "{name}");
        assert_eq!(refused.message, format!("the server is {state}"));
    }
    assert_eq!(rig.servers.attach().0.len(), 4);
    assert_eq!(rig.calls(is_remove).len(), removals);
    for name in ["starting-1", "ready-1"] {
        assert!(files(&rig, name).1.exists(), "{name}");
    }
    assert!(files(&rig, "fetching-1").0.exists());
}

#[tokio::test(start_paused = true)]
async fn purge_of_an_unknown_name_is_unknown_server() {
    let rig = Rig::new().await;
    let refused = rig.servers.purge("k1").await;
    assert_eq!(error_code(refused), ErrorCode::UnknownServer);
}

#[tokio::test(start_paused = true)]
async fn purge_fails_when_docker_keeps_the_container() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    let secret = rig.root.path().join("secrets/k1.cfg");
    std::fs::write(&secret, "rcon_password x").unwrap();
    rig.containers.fail_removes(1);
    let refused = rig.servers.purge("k1").await;
    assert_eq!(error_code(refused), ErrorCode::Internal);
    let (servers, _) = rig.servers.attach();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].status.state, ServerState::Stopped);
    let files = purged_files(&rig, "k1");
    for file in &files {
        assert!(file.exists(), "{}", file.display());
    }
    // The failed purge left no mark, so a second one does not wait.
    rig.servers.purge("k1").await.unwrap();
    assert!(rig.servers.attach().0.is_empty());
    for file in &files {
        assert!(!file.exists(), "{}", file.display());
    }
}

#[tokio::test(start_paused = true)]
async fn purge_waits_for_the_sweep() {
    let mut rig = Rig::new().await;
    // The task's removal fails, so the sweep removes the container.
    rig.fail_before_ready("k1").await;
    rig.containers.hold_remove(true);
    tokio::time::sleep(SWEEP_EVERY).await;
    settle(|| rig.calls(is_remove).len() == 2).await;
    let purge = purge_task(&rig, "k1");
    let_others_run().await;
    assert!(!purge.is_finished());
    assert_eq!(
        rig.calls(is_remove).len(),
        2,
        "no removal by the purge while the sweep's runs"
    );
    rig.containers.hold_remove(false);
    purge.await.unwrap().unwrap();
    assert!(rig.servers.attach().0.is_empty());
    assert!(!files(&rig, "k1").0.exists());
}

#[tokio::test(start_paused = true)]
async fn purge_waits_for_the_removal_by_the_server_task() {
    let mut rig = Rig::new().await;
    let name = rig.ready("k1").await;
    rig.containers.hold_remove(true);
    let servers = Arc::clone(&rig.servers);
    let stop = tokio::spawn(async move { servers.stop("k1").await });
    rig.until(ServerState::Stopped).await;
    settle(|| rig.calls(is_remove).len() == 1).await;
    let files = purged_files(&rig, &name);
    let purge = purge_task(&rig, &name);
    let_others_run().await;
    assert!(!purge.is_finished());
    assert_eq!(
        rig.calls(is_remove).len(),
        1,
        "no removal while the task's runs"
    );
    rig.containers.hold_remove(false);
    purge.await.unwrap().unwrap();
    stop.await.unwrap().unwrap();
    assert!(rig.servers.attach().0.is_empty());
    for file in &files {
        assert!(!file.exists(), "{}", file.display());
    }
    // The task's removal, then one by the purge.
    assert_eq!(
        rig.calls(is_remove),
        [Call::Remove("c1".into()), Call::Remove("c1".into())]
    );
}

#[tokio::test(start_paused = true)]
async fn purge_after_a_spawn_took_the_name() {
    let mut rig = Rig::new().await;
    rig.fail_before_ready("k1").await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.containers.hold_remove(true);
    let again = spawn_task(&rig, "k1");
    // The task's own removal, then the spawn's, which is held.
    settle(|| rig.calls(is_remove).len() == 2).await;
    let purge = purge_task(&rig, "k1");
    let_others_run().await;
    assert!(!purge.is_finished());
    rig.containers.hold_remove(false);
    let fresh = again.await.unwrap().unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    let refused = purge.await.unwrap().unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotReady);
    assert_eq!(refused.message, "the server is fetching");
    let (servers, _) = rig.servers.attach();
    assert_eq!(servers, [fresh]);
    assert_eq!(rig.record("k1").server.status.state, ServerState::Fetching);
    assert_eq!(rig.calls(is_remove).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn two_purges_of_one_name() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    rig.containers.hold_remove(true);
    let first = purge_task(&rig, "k1");
    settle(|| rig.calls(is_remove).len() == 2).await;
    let second = purge_task(&rig, "k1");
    let_others_run().await;
    rig.containers.hold_remove(false);
    first.await.unwrap().unwrap();
    if let Err(e) = second.await.unwrap() {
        assert_eq!(e.code, ErrorCode::UnknownServer);
    }
    assert!(rig.servers.attach().0.is_empty());
    assert!(!files(&rig, "k1").0.exists());
    // The task's removal, then one by the first purge.
    assert_eq!(rig.calls(is_remove).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_purged_name_takes_a_new_spawn() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    rig.servers.purge("k1").await.unwrap();
    let other = Spawn {
        config: "map other\n".into(),
        ..spec("k1")
    };
    let fresh = rig.servers.spawn(other).await.unwrap();
    assert_eq!(fresh.status.state, ServerState::Fetching);
    rig.until(ServerState::Ready).await;
    let config = std::fs::read_to_string(rig.config_file("k1")).unwrap();
    assert_eq!(config, "map other\n");
}

/// `spec(name)` with a lifetime of `secs`.
fn with_lifetime(name: &str, secs: u32) -> Spawn {
    Spawn {
        max_lifetime_secs: Some(secs),
        ..spec(name)
    }
}

/// A server spawned with a lifetime of 60 seconds, once its lifetime stop has begun.
async fn lifetime_stopping(rig: &mut Rig, name: &str) {
    rig.servers.spawn(with_lifetime(name, 60)).await.unwrap();
    rig.until(ServerState::Ready).await;
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
}

/// Waits for the end of a server and checks that it stopped for its lifetime.
async fn assert_lifetime_end(rig: &mut Rig, name: &str) {
    let stopped = rig.until(ServerState::Stopped).await;
    assert_eq!(stopped.spec.name, name);
    assert_eq!(stopped.status.reason, Some(EndReason::Lifetime));
    assert_eq!(rig.record(name).stop_asked, Some(StopReason::Lifetime));
}

#[test]
fn the_digest_of_a_spec_without_a_port_is_the_one_of_0_3_0() {
    // Records on the boxes hold it. Another value makes a repeated spawn a `name_conflict`.
    assert_eq!(
        spec_digest(&spec("k1")),
        "7ecbd50dcd13dd79efb8bb3535de7034b34bf3b9156c6c7d1bf5e9e0419e8011"
    );
}

#[tokio::test(start_paused = true)]
async fn the_digest_counts_the_lifetime() {
    let rig = Rig::new().await;
    let first = rig.servers.spawn(spec("k1")).await.unwrap();
    assert_eq!(first.spec.max_lifetime_secs, Some(43200));
    let again = rig.servers.spawn(with_lifetime("k1", 43200)).await.unwrap();
    assert_eq!(again, first);
    let other = rig.servers.spawn(with_lifetime("k1", 3600)).await;
    assert_eq!(error_code(other), ErrorCode::NameConflict);
}

#[tokio::test(start_paused = true)]
async fn a_new_server_has_a_deadline() {
    let rig = Rig::new().await;
    rig.servers.spawn(with_lifetime("k1", 3600)).await.unwrap();
    rig.servers.spawn(spec("k2")).await.unwrap();
    for (name, secs) in [("k1", 3600), ("k2", 43200)] {
        let deadline = rig.record(name).deadline.expect("a deadline");
        let expected = unix_now() + secs;
        assert!(
            deadline.abs_diff(expected) <= 5,
            "{name}: {deadline} {expected}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_without_an_end_outlives_every_lifetime() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(with_lifetime("k1", 0)).await.unwrap();
    rig.until(ServerState::Ready).await;
    assert_eq!(rig.record("k1").deadline, None);
    tokio::time::sleep(Duration::from_secs(604_800 + 60)).await;
    assert!(rig.quiet(), "the server still runs");
}

#[tokio::test(start_paused = true)]
async fn a_server_without_an_end_has_none_after_a_restart() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(with_lifetime("k1", 0)).await.unwrap();
    rig.until(ServerState::Ready).await;
    let list = rig.reopen().await;
    assert_eq!(list[0].spec.max_lifetime_secs, Some(0));
    tokio::time::sleep(Duration::from_secs(604_800 + 60)).await;
    assert!(rig.quiet(), "the server still runs");
}

#[tokio::test(start_paused = true)]
async fn a_ready_server_ends_at_its_lifetime() {
    let mut rig = Rig::new().await;
    lifetime_stopping(&mut rig, "k1").await;
    settle(|| rig.consoles.commands().contains(&"quit".to_string())).await;
    assert_lifetime_end(&mut rig, "k1").await;
}

#[tokio::test(start_paused = true)]
async fn a_fetching_server_ends_at_its_lifetime() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(with_lifetime("k1", 60)).await.unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Fetching);
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert_lifetime_end(&mut rig, "k1").await;
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_ends_at_its_lifetime() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(with_lifetime("k1", 60)).await.unwrap();
    rig.until(ServerState::Starting).await;
    // The lifetime counts from the spawn, so it ends before the start timeout.
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    assert_lifetime_end(&mut rig, "k1").await;
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_before_the_deadline_keeps_its_reason() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(with_lifetime("k1", 60)).await.unwrap();
    rig.until(ServerState::Ready).await;
    rig.servers.stop("k1").await.unwrap();
    let stopped = rig.until(ServerState::Stopped).await;
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert_eq!(rig.record("k1").stop_asked, Some(StopReason::Requested));
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_lifetime_stop_does_not_change_the_reason() {
    let mut rig = Rig::new().await;
    rig.containers.hold_save_log(true);
    lifetime_stopping(&mut rig, "k1").await;
    let servers = Arc::clone(&rig.servers);
    let stop = tokio::spawn(async move { servers.stop("k1").await });
    // The fake's quit does not end the server, so the container is killed after the grace.
    tokio::time::sleep(STOP_GRACE).await;
    let_others_run().await;
    assert_eq!(rig.calls(is_save_log), [Call::SaveLog("c1".into())]);
    assert!(rig.quiet(), "no end while the log is copied");
    rig.containers.hold_save_log(false);
    stop.await.unwrap().unwrap();
    assert_lifetime_end(&mut rig, "k1").await;
}

#[tokio::test(start_paused = true)]
async fn a_deadline_that_passed_while_the_agent_was_down() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let mut record = stored(STORED, ServerState::Ready, Some(&container));
    record.deadline = Some(1);
    rig.save(&record);
    assert_eq!(rig.reopen().await[0].status.state, ServerState::Ready);
    assert_eq!(rig.next().await.status.state, ServerState::Stopping);
    assert_lifetime_end(&mut rig, STORED).await;
    assert_eq!(rig.calls(is_kill), [Call::Kill(container)]);
}

#[tokio::test(start_paused = true)]
async fn a_restart_in_a_lifetime_stop_keeps_the_reason() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let mut record = stored(STORED, ServerState::Stopping, Some(&container));
    record.stop_asked = Some(StopReason::Lifetime);
    rig.save(&record);
    assert_eq!(rig.reopen().await[0].status.state, ServerState::Stopping);
    assert_lifetime_end(&mut rig, STORED).await;
    assert_eq!(rig.calls(is_kill), [Call::Kill(container)]);

    let mut rig = Rig::new().await;
    let mut record = stored(STORED, ServerState::Stopping, None);
    record.stop_asked = Some(StopReason::Lifetime);
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list[0].status.state, ServerState::Stopped);
    assert_eq!(list[0].status.reason, Some(EndReason::Lifetime));
    assert_eq!(rig.record(STORED).server, list[0]);
}

#[tokio::test(start_paused = true)]
async fn an_unmanaged_server_has_no_deadline() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let mut record = unreadable(stored(STORED, ServerState::Ready, Some(&container)));
    record.deadline = Some(1);
    rig.save(&record);
    assert_eq!(rig.reopen().await, [orphaned(&container)]);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.quiet());
    assert!(rig.calls(is_kill).is_empty());
    assert!(rig.record(STORED) == record, "the record is untouched");
}

#[tokio::test(start_paused = true)]
async fn a_record_without_a_deadline_has_no_limit() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    let record = stored(STORED, ServerState::Ready, Some(&container));
    assert_eq!(record.deadline, None);
    rig.save(&record);
    assert_eq!(rig.reopen().await[0].status.state, ServerState::Ready);
    // Past the longest lifetime a spawn can ask for.
    tokio::time::sleep(Duration::from_secs(604_800 + 60)).await;
    assert!(rig.quiet());
    assert!(rig.calls(is_kill).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_lifetime_that_ends_during_the_pull_starts_no_container() {
    let mut rig = Rig::new().await;
    rig.pull_needed();
    rig.containers.hold_pull(true);
    rig.servers.spawn(with_lifetime("k1", 60)).await.unwrap();
    assert_eq!(rig.next().await.status.state, ServerState::Fetching);
    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.containers.hold_pull(false);
    assert_lifetime_end(&mut rig, "k1").await;
    let_others_run().await;
    assert!(rig.calls(is_start).is_empty());
    assert_eq!(rig.record("k1").server.status.port, None);
}

#[tokio::test(start_paused = true)]
async fn a_fetching_record_with_a_stop_asked_for_and_an_exited_container_fails() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("match-1"));
    rig.containers.exit(&container, 1);
    // As a spawn leaves it in `fetching`: no package and no port yet.
    let mut record = stored("match-1", ServerState::Fetching, None);
    record.package = None;
    record.server.status.port = None;
    record.config = Some(CONFIG.into());
    record.stop_asked = Some(StopReason::Requested);
    rig.save(&record);
    let listed = rig.reopen().await;
    assert_eq!(listed[0].status.state, ServerState::Failed);
    assert_eq!(listed[0].status.reason, Some(EndReason::StartFailed));
    assert_eq!(
        listed[0].status.message.as_deref(),
        Some("the agent cannot read the server's definition")
    );
    assert_eq!(rig.record("match-1").config, None);
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
    assert!(rig.calls(is_pull).is_empty());
}

/// Writes a config file for the server `name` where `prepare` puts one, as an earlier run of
/// the agent left it, with a log beside it.
fn leave_config_file(rig: &Rig, name: &str) {
    let config = rig.config_file(name);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, CONFIG).unwrap();
    std::fs::write(config.with_file_name("qconsole.log"), "log").unwrap();
}

/// The config file of `name` is gone, and the rest of its server directory is there.
fn assert_config_file_gone(rig: &Rig, name: &str) {
    let config = rig.config_file(name);
    assert!(!config.exists(), "{name}");
    assert!(config.parent().unwrap().is_dir(), "{name}");
}

#[tokio::test(start_paused = true)]
async fn the_config_file_is_gone_after_each_end() {
    let mut rig = Rig::new().await;
    // A stop.
    let name = rig.ready("k1").await;
    assert!(rig.config_file(&name).exists());
    rig.servers.stop(&name).await.unwrap();
    assert_config_file_gone(&rig, &name);
    // A crash.
    let name = rig.ready("k2").await;
    let container = rig.record(&name).container_id.unwrap();
    rig.containers.exit(&container, 139);
    rig.until(ServerState::Crashed).await;
    assert_config_file_gone(&rig, &name);
    // A start timeout.
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(spec("k3")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::StartTimeout));
    assert_config_file_gone(&rig, "k3");
    rig.consoles.fail_next(0);
    // A task that panics, which `end_abandoned` ends.
    rig.consoles.panic_next();
    rig.servers.spawn(spec("k4")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.status.reason, Some(EndReason::StartFailed));
    assert_config_file_gone(&rig, "k4");
}

#[tokio::test(start_paused = true)]
async fn a_server_found_ended_at_restart_loses_its_config_file() {
    let mut rig = Rig::new().await;
    // Its container exited while the agent was away.
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 1);
    rig.save(&stored(STORED, ServerState::Ready, Some(&container)));
    leave_config_file(&rig, STORED);
    // Its container is gone, and an earlier agent forgot the password already.
    let mut gone = stored("stored-2", ServerState::Ready, None);
    gone.password.clear();
    rig.save(&gone);
    leave_config_file(&rig, "stored-2");
    rig.reopen().await;
    assert_config_file_gone(&rig, "stored-2");
    rig.until(ServerState::Crashed).await;
    assert_config_file_gone(&rig, STORED);
}

#[tokio::test(start_paused = true)]
async fn an_end_without_a_readable_definition_keeps_going() {
    let logs = Logs::global();
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.save(&unreadable(stored(
        STORED,
        ServerState::Ready,
        Some(&container),
    )));
    leave_config_file(&rig, STORED);
    rig.reopen().await;
    rig.servers.stop(STORED).await.unwrap();
    let saved = rig.record(STORED);
    assert_eq!(saved.server.status.state, ServerState::Stopped);
    assert_eq!(saved.password, "");
    assert!(rig.config_file(STORED).exists(), "nothing names the file");
    // The log is shared with every test, and others warn about their own config files.
    let text = logs.text();
    let warning = text
        .lines()
        .find(|line| line.contains("the config file stays") && line.contains(STORED))
        .expect("a warning");
    assert!(
        warning.contains("WARN") && warning.contains(STORED),
        "{warning}"
    );
}

/// A container of this agent in Docker's listing.
fn labelled(
    container_id: &str,
    server: Option<&str>,
    running: bool,
) -> crate::containers::Labelled {
    crate::containers::Labelled {
        container_id: container_id.into(),
        server: server.map(Into::into),
        running,
    }
}

/// The strays `reconcile::plan` returns for `records` and `listing`.
fn strays(
    records: Vec<Record>,
    listing: Option<&[crate::containers::Labelled]>,
    unreadable: &[String],
) -> Vec<String> {
    reconcile::plan(records, listing, unreadable).1
}

#[test]
fn an_exited_container_without_a_record_is_a_stray() {
    let listing = [labelled("c1", Some("s-lost"), false)];
    assert_eq!(strays(vec![], Some(&listing), &[]), ["c1"]);
}

#[test]
fn an_exited_container_without_a_server_label_is_a_stray() {
    let listing = [labelled("c1", None, false)];
    assert_eq!(strays(vec![], Some(&listing), &[]), ["c1"]);
}

#[test]
fn an_exited_container_of_an_ended_record_is_removed_with_it_and_no_stray() {
    let listing = [labelled("c1", Some(STORED), false)];
    let record = stored(STORED, ServerState::Crashed, Some("c1"));
    let (plans, strays) = reconcile::plan(vec![record], Some(&listing), &[]);
    assert!(strays.is_empty());
    assert!(matches!(
        &plans[..],
        [Plan::Ended { remove: Some(c), .. }] if c == "c1"
    ));
}

#[test]
fn an_exited_container_of_an_unreadable_record_is_no_stray() {
    let listing = [labelled("c1", Some(STORED), false)];
    assert!(strays(vec![], Some(&listing), &[STORED.into()]).is_empty());
}

#[test]
fn a_running_container_without_a_record_is_unmanaged_and_no_stray() {
    let listing = [labelled("c1", Some("s-lost"), true)];
    let (plans, strays) = reconcile::plan(vec![], Some(&listing), &[]);
    assert!(strays.is_empty());
    assert!(matches!(&plans[..], [Plan::Unmanaged { container, .. }] if container == "c1"));
}

#[test]
fn without_a_listing_there_are_no_strays() {
    let record = stored(STORED, ServerState::Crashed, Some("c1"));
    assert!(strays(vec![record], None, &[]).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_exited_container_without_a_record_is_removed_at_start() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("s-lost00000001"));
    rig.containers.exit(&container, 0);
    let running = rig.containers.place(Some("s-live00000001"));
    let list = rig.reopen().await;
    assert_eq!(list, [unmanaged("s-live00000001", &running)]);
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
    assert!(rig.calls(is_kill).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_stray_that_docker_cannot_remove_leaves_the_agent_serving() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(None);
    rig.containers.exit(&container, 0);
    rig.containers.fail_removes(1);
    assert!(rig.reopen().await.is_empty());
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
    rig.ready("k1").await;
}

#[tokio::test(start_paused = true)]
async fn an_exited_container_of_an_unreadable_record_stays() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED));
    rig.containers.exit(&container, 1);
    let file = rig.root.path().join("meta").join(format!("{STORED}.json"));
    std::fs::write(file, "{ not json").unwrap();
    assert!(rig.reopen().await.is_empty());
    assert!(rig.calls(is_remove).is_empty());
}

#[test]
fn the_config_file_that_prepare_writes_is_the_one_its_end_deletes() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path()).unwrap();
    let dir = store.create_server_dir("k1", None).unwrap();
    for relative in ["baseoa/server.cfg", "./baseoa/server.cfg", "server.cfg"] {
        let relative = Path::new(relative);
        write_config(&dir, relative, CONFIG, None).unwrap();
        assert!(dir.join(relative).exists(), "{}", relative.display());
        store.remove_config("k1", relative).unwrap();
        assert!(!dir.join(relative).exists(), "{}", relative.display());
    }
}

#[tokio::test(start_paused = true)]
async fn a_restart_does_not_keep_the_log_of_a_leftover_container() {
    let mut rig = Rig::new().await;
    // A server in `fetching` has started no container, so this one is an earlier server's.
    let container = rig.containers.place(Some("match-1"));
    rig.containers.exit(&container, 1);
    let mut record = stored("match-1", ServerState::Fetching, None);
    record.config = Some(CONFIG.into());
    rig.save(&record);
    // An ended server whose record names no container did not start this one either.
    let other = rig.containers.place(Some(STORED));
    rig.containers.exit(&other, 1);
    rig.save(&stored(STORED, ServerState::Failed, None));
    rig.reopen().await;
    settle(|| rig.calls(is_remove).len() == 2).await;
    assert!(rig.calls(is_save_log).is_empty());
    for name in ["match-1", STORED] {
        assert_eq!(server_log(&rig, name), None, "{name}");
        assert_eq!(rig.record(name).container_id, None, "{name}");
        assert_eq!(
            rig.servers.logs(name, 50).await.unwrap(),
            Vec::<String>::new(),
            "{name}"
        );
    }
}

/// A store for uploads on a port of its own: it takes one connection, waits until `answer`
/// is sent or dropped, then reads the request and answers `code`. Its task ends with what it
/// read. Returns the URL to it, which holds the markers.
async fn store(code: u16, answer: oneshot::Receiver<()>) -> (UploadUrl, JoinHandle<Received>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = answer.await;
        let received = read_request(&mut socket).await;
        let reply = format!("HTTP/1.1 {code} X\r\ncontent-length: 0\r\n\r\n");
        socket.write_all(reply.as_bytes()).await.unwrap();
        received
    });
    (UploadUrl::new(url(port).as_str()), task)
}

/// A store that answers `code` at once.
async fn answering_store(code: u16) -> (UploadUrl, JoinHandle<Received>) {
    let (go, answer) = oneshot::channel();
    drop(go);
    store(code, answer).await
}

/// The next `upload_done` event, past any `server_state` events.
async fn upload_done(rig: &mut Rig) -> Event {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), rig.events.recv())
            .await
            .expect("an upload_done within 30 seconds")
            .expect("the receiver keeps up");
        if let Event::UploadDone { .. } = event {
            return event;
        }
    }
}

/// The ended server `k1` with its game log, and its listing.
async fn ended_with_games_log(rig: &mut Rig) -> Vec<Artifact> {
    stopped_server(rig, "k1").await;
    write_games_log(rig, "k1");
    rig.servers.artifacts("k1").await.unwrap().0
}

fn upload_of(listed: &Artifact) -> Event {
    Event::UploadDone {
        name: "k1".into(),
        artifact: listed.name.clone(),
        outcome: UploadOutcome::Sent {
            size_bytes: listed.size_bytes,
            sha256: listed.sha256.clone(),
        },
    }
}

// The uploads below run on a clock that is not paused. A paused clock would move on while
// the real sockets wait, and fire the connect timeout and the stall watchdog.

#[tokio::test]
async fn an_upload_answers_at_once_and_reports_once() {
    let mut rig = Rig::new().await;
    let listed = ended_with_games_log(&mut rig).await;
    let (go, answer) = oneshot::channel();
    let (url, received) = store(200, answer).await;
    rig.servers
        .upload("k1", "baseoa/games.log", &url)
        .await
        .unwrap();
    assert!(rig.quiet(), "an event before the store answered");
    go.send(()).unwrap();
    assert_eq!(upload_done(&mut rig).await, upload_of(&listed[0]));
    assert_eq!(received.await.unwrap().body, b"Kill: 1 2 3\n");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rig.quiet(), "a second event");
}

#[tokio::test]
async fn upload_checks_in_the_documented_order() {
    let mut rig = Rig::new().await;
    let (url, _) = answering_store(200).await;
    let refused = rig.servers.upload("k1", "server.log", &url).await;
    assert_eq!(error_code(refused), ErrorCode::UnknownServer);

    rig.ready("live-1").await;
    let bad_url = UploadUrl::new("http://[::1");
    let refused = rig.servers.upload("live-1", "none.log", &bad_url).await;
    assert_eq!(error_code(refused), ErrorCode::NotReady);

    ended_with_games_log(&mut rig).await;
    let refused = rig.servers.upload("k1", "none.log", &bad_url).await;
    assert_eq!(error_code(refused), ErrorCode::BadRequest);

    // Four uploads to stores that never answer hold every slot.
    let mut holds = Vec::new();
    for _ in 0..crate::uploads::MAX_UPLOADS {
        let (hold, answer) = oneshot::channel::<()>();
        let (url, _) = store(200, answer).await;
        rig.servers.upload("k1", "server.log", &url).await.unwrap();
        holds.push(hold);
    }
    let refused = rig.servers.upload("k1", "none.log", &url).await;
    assert_eq!(error_code(refused), ErrorCode::UnknownArtifact);
    let refused = rig.servers.upload("k1", "server.log", &url).await;
    assert_eq!(error_code(refused), ErrorCode::Busy);
}

#[tokio::test]
async fn a_failed_upload_reports_its_error_and_nothing_else() {
    let logs = Logs::global();
    let mut rig = Rig::new().await;
    ended_with_games_log(&mut rig).await;
    let (url, _) = answering_store(403).await;
    rig.servers
        .upload("k1", "baseoa/games.log", &url)
        .await
        .unwrap();
    let event = upload_done(&mut rig).await;
    let failed = Event::UploadDone {
        name: "k1".into(),
        artifact: "baseoa/games.log".into(),
        outcome: UploadOutcome::Failed {
            error: "the server answered 403".into(),
        },
    };
    assert_eq!(event, failed);
    let wire = serde_json::to_string(&event).unwrap();
    for word in ["size_bytes", "sha256"].iter().chain(&MARKERS) {
        assert!(!wire.contains(word), "{wire}");
    }
    let logged = logs.text();
    assert!(logged.contains("the server answered 403"), "{logged}");
    for marker in MARKERS {
        assert!(!logged.contains(marker), "{logged}");
    }
}

#[tokio::test]
async fn a_purge_during_an_upload_does_not_cut_it() {
    let mut rig = Rig::new().await;
    stopped_server(&mut rig, "k1").await;
    // Larger than the socket buffers, so most of it is read after the purge.
    let content = vec![b'k'; 32 << 20];
    let dir = files(&rig, "k1").1.join("baseoa");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("games.log"), &content).unwrap();
    let listed = rig.servers.artifacts("k1").await.unwrap().0;
    let (go, answer) = oneshot::channel();
    let (url, received) = store(200, answer).await;
    rig.servers
        .upload("k1", "baseoa/games.log", &url)
        .await
        .unwrap();
    rig.servers.purge("k1").await.unwrap();
    assert!(!dir.exists());
    go.send(()).unwrap();
    assert_eq!(upload_done(&mut rig).await, upload_of(&listed[0]));
    assert!(received.await.unwrap().body == content);
}

#[tokio::test]
async fn the_server_log_uploads_as_server_log() {
    let mut rig = Rig::new().await;
    let listed = ended_with_games_log(&mut rig).await;
    assert_eq!(listed[1].name, "server.log");
    let (url, received) = answering_store(200).await;
    rig.servers.upload("k1", "server.log", &url).await.unwrap();
    assert_eq!(upload_done(&mut rig).await, upload_of(&listed[1]));
    let log = Store::open(rig.root.path()).unwrap().log_path("k1");
    assert_eq!(received.await.unwrap().body, std::fs::read(log).unwrap());
}
