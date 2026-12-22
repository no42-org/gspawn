/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use super::fakes::{
    Call, FakeConsoles, FakeContainers, FakeSource, GAME, GAME_WITH_A_REQUIRED_FILE, sha256_hex,
};
use super::retention::SWEEP_EVERY;
use super::*;
use crate::containers::{LABEL_AGENT, LABEL_SERVER};
use crate::content::{Cache, FetchFailure};
use crate::store::Record;
use gspawn_protocol::SpawnFile;
use gspawn_protocol::{EndReason, ErrorCode, Player, ServerState};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::time::Instant;

const KEEP: Duration = Duration::from_secs(4 * 60 * 60);
/// Long enough after an end for the sweep to have dropped the server.
const PAST_KEEP: Duration = Duration::from_secs(4 * 60 * 60 + 2 * 60);
const CONFIG: &str = "seta sv_hostname \"Final\"\n";

type TestServers = Servers<FakeContainers, FakeConsoles>;

/// An agent with fakes, a state directory and a receiver attached before the first spawn.
struct Rig {
    servers: Arc<TestServers>,
    containers: FakeContainers,
    consoles: FakeConsoles,
    source: FakeSource,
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
        let games_dir = root.path().join("games");
        std::fs::create_dir(&games_dir).unwrap();
        std::fs::write(games_dir.join("arena.toml"), GAME).unwrap();
        std::fs::write(games_dir.join("quake.toml"), GAME_WITH_A_REQUIRED_FILE).unwrap();
        let containers = FakeContainers::new();
        let consoles = FakeConsoles::new();
        let source = FakeSource::new();
        let fakes = (&containers, &consoles, &source);
        let servers = open(root.path(), max_servers, port_free, fakes).await;
        let (_, events) = servers.attach();
        Rig {
            servers: Arc::new(servers),
            containers,
            consoles,
            source,
            events,
            root,
            max_servers,
            port_free,
        }
    }

    /// Starts the agent again over the same state directory and Docker, and attaches.
    /// Returns the server list of the first attach.
    async fn reopen(&mut self) -> Vec<ServerSummary> {
        let servers = open(
            self.root.path(),
            self.max_servers,
            self.port_free,
            (&self.containers, &self.consoles, &self.source),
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

    /// The next event, as the summary it carries.
    async fn next(&mut self) -> ServerSummary {
        let event = tokio::time::timeout(Duration::from_secs(600), self.events.recv())
            .await
            .expect("an event within 10 minutes")
            .expect("the receiver keeps up");
        let Event::ServerState { server } = event;
        server
    }

    /// Skips events until one reaches `state`.
    async fn until(&mut self, state: ServerState) -> ServerSummary {
        loop {
            let summary = self.next().await;
            if summary.state == state {
                return summary;
            }
        }
    }

    /// Spawns with `key` and waits for `ready`.
    async fn ready(&mut self, key: &str) -> String {
        let server_id = self.servers.spawn(request(key)).await.unwrap();
        assert_eq!(self.until(ServerState::Ready).await.server_id, server_id);
        server_id
    }

    /// The stored record of `server_id`.
    fn record(&self, server_id: &str) -> Record {
        let (records, _) = Store::open(self.root.path()).unwrap().load();
        records
            .into_iter()
            .find(|r| r.summary.server_id == server_id)
            .expect("a stored record")
    }

    fn calls(&self, pick: fn(&Call) -> bool) -> Vec<Call> {
        self.containers.calls().into_iter().filter(pick).collect()
    }

    /// No event is waiting.
    fn quiet(&mut self) -> bool {
        matches!(self.events.try_recv(), Err(TryRecvError::Empty))
    }
}

async fn open(
    root: &Path,
    max_servers: u32,
    port_free: fn(u16) -> bool,
    (containers, consoles, source): (&FakeContainers, &FakeConsoles, &FakeSource),
) -> TestServers {
    let options = ServersOptions {
        agent_id: "agent-1".into(),
        max_servers,
        address: "192.0.2.10".into(),
        keep_ended: KEEP,
    };
    Servers::with_port_check(
        options,
        Games::load(&root.join("games")),
        Store::open(root).unwrap(),
        Cache::open(&root.join("cache"), Arc::new(source.clone())).unwrap(),
        containers.clone(),
        consoles.clone(),
        port_free,
    )
    .await
}

const STORED_ID: &str = "s-stored000001";
const STORED_PASSWORD: &str = "Pa55wordPa55wordPa55word";

/// The record an earlier run of the agent left for a server spawned with key `k1`.
fn stored(state: ServerState, container_id: Option<&str>) -> Record {
    Record {
        summary: ServerSummary {
            server_id: STORED_ID.into(),
            label: "match-7".into(),
            game: "arena".into(),
            state,
            address: Some("192.0.2.10".into()),
            port: Some(27960),
            reason: None,
            message: None,
            exit_code: None,
            log_tail: None,
            container_id: None,
        },
        request_key: "k1".into(),
        request_digest: request_digest(&request("k1")),
        password: STORED_PASSWORD.into(),
        container_id: container_id.map(Into::into),
        stop_requested: false,
    }
}

/// What the agent lists for a running container it has no record for.
fn unmanaged(server_id: &str, container_id: &str) -> ServerSummary {
    ServerSummary {
        server_id: server_id.into(),
        label: String::new(),
        game: String::new(),
        state: ServerState::Unmanaged,
        address: None,
        port: None,
        reason: None,
        message: None,
        exit_code: None,
        log_tail: None,
        container_id: Some(container_id.into()),
    }
}

fn request(key: &str) -> Spawn {
    Spawn {
        request_key: key.into(),
        label: "match-7".into(),
        game: "arena".into(),
        config: CONFIG.into(),
        files: Vec::new(),
        settings: BTreeMap::new(),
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

fn ended(state: &ServerState) -> bool {
    matches!(
        state,
        ServerState::Stopped | ServerState::Crashed | ServerState::Failed
    )
}

#[tokio::test(start_paused = true)]
async fn a_spawn_walks_from_fetching_to_ready() {
    let mut rig = Rig::new().await;
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    assert!(
        server_id.starts_with("s-") && server_id.len() == 14,
        "{server_id}"
    );
    assert!(
        server_id[2..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    );
    for state in [
        ServerState::Fetching,
        ServerState::Starting,
        ServerState::Ready,
    ] {
        let summary = rig.next().await;
        assert_eq!(summary.server_id, server_id);
        assert_eq!(summary.state, state);
        assert_eq!(summary.label, "match-7");
        assert_eq!(summary.address.as_deref(), Some("192.0.2.10"));
        assert_eq!(summary.port, Some(27960));
    }
}

#[tokio::test(start_paused = true)]
async fn the_container_gets_the_port_the_labels_and_both_mounts_and_no_password() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    let password = rig.record(&server_id).password;
    assert_eq!(password.len(), 24);
    assert!(password.bytes().all(|b| b.is_ascii_alphanumeric()));

    let started = rig.containers.started();
    assert_eq!(started.len(), 1);
    let spec = &started[0];
    assert_eq!(spec.name, format!("gspawn-{server_id}"));
    assert_eq!(spec.image, "example/arena:2");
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
    assert!(
        spec.labels
            .contains(&(LABEL_SERVER.into(), server_id.clone()))
    );
    let root = rig.root.path();
    let secret = root.join("secrets").join(format!("{server_id}.cfg"));
    assert_eq!(
        spec.mounts,
        [
            (root.join("servers").join(&server_id), "/data".into(), false),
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
    let server_id = rig.ready("k1").await;
    let path: PathBuf = rig
        .root
        .path()
        .join("servers")
        .join(&server_id)
        .join("cfg/server.cfg");
    assert_eq!(std::fs::read_to_string(path).unwrap(), CONFIG);
}

#[tokio::test(start_paused = true)]
async fn two_servers_get_two_ports() {
    let mut rig = Rig::new().await;
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.servers.spawn(request("k2")).await.unwrap();
    let first = rig.until(ServerState::Fetching).await;
    let second = rig.until(ServerState::Fetching).await;
    assert_eq!((first.port, second.port), (Some(27960), Some(27961)));
}

#[tokio::test(start_paused = true)]
async fn a_port_taken_on_the_box_is_skipped() {
    let mut rig = Rig::with(4, |port| port != 27960).await;
    rig.servers.spawn(request("k1")).await.unwrap();
    assert_eq!(rig.next().await.port, Some(27961));
}

#[tokio::test(start_paused = true)]
async fn spawn_refuses_an_unknown_game() {
    let rig = Rig::new().await;
    let mut spawn = request("k1");
    spawn.game = "doom".into();
    assert_eq!(
        error_code(rig.servers.spawn(spawn).await),
        ErrorCode::UnknownGame
    );
}

#[tokio::test(start_paused = true)]
async fn spawn_refuses_past_the_server_limit() {
    let rig = Rig::with(1, |_| true).await;
    rig.servers.spawn(request("k1")).await.unwrap();
    assert_eq!(
        error_code(rig.servers.spawn(request("k2")).await),
        ErrorCode::ServerLimit
    );
}

#[tokio::test(start_paused = true)]
async fn spawn_refuses_when_no_port_is_free() {
    let rig = Rig::new().await;
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.servers.spawn(request("k2")).await.unwrap();
    assert_eq!(
        error_code(rig.servers.spawn(request("k3")).await),
        ErrorCode::NoFreePort
    );
    let busy_box = Rig::with(4, |_| false).await;
    assert_eq!(
        error_code(busy_box.servers.spawn(request("k1")).await),
        ErrorCode::NoFreePort
    );
}

#[tokio::test(start_paused = true)]
async fn the_same_key_and_parameters_return_the_same_server() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    assert_eq!(rig.servers.spawn(request("k1")).await.unwrap(), server_id);
    assert_eq!(rig.calls(is_start).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_same_key_with_other_parameters_is_a_conflict() {
    let rig = Rig::new().await;
    rig.servers.spawn(request("k1")).await.unwrap();
    for change in [
        |s: &mut Spawn| s.label = "match-8".into(),
        |s: &mut Spawn| s.config = "seta other 1".into(),
    ] {
        let mut spawn = request("k1");
        change(&mut spawn);
        assert_eq!(
            error_code(rig.servers.spawn(spawn).await),
            ErrorCode::RequestKeyConflict
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_key_whose_server_failed_is_free_again() {
    let mut rig = Rig::new().await;
    rig.containers.fail_pull(Some("pull access denied"));
    let failed = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    rig.containers.fail_pull(None);
    let retried = rig.ready("k1").await;
    assert_ne!(retried, failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_racing_spawns_with_one_key_make_one_server() {
    let mut rig = Rig::new().await;
    let spawn = |servers: Arc<TestServers>| {
        tokio::spawn(async move { servers.spawn(request("k1")).await.unwrap() })
    };
    let (a, b) = tokio::join!(spawn(rig.servers.clone()), spawn(rig.servers.clone()));
    assert_eq!(a.unwrap(), b.unwrap());
    rig.until(ServerState::Ready).await;
    assert_eq!(rig.calls(is_start).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_failed_pull_ends_in_failed() {
    let mut rig = Rig::new().await;
    rig.containers.fail_pull(Some("pull access denied"));
    rig.servers.spawn(request("k1")).await.unwrap();
    assert_eq!(rig.next().await.state, ServerState::Fetching);
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::ImagePullFailed));
    assert!(
        failed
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
    rig.servers.spawn(request("k1")).await.unwrap();
    assert_eq!(rig.next().await.state, ServerState::Fetching);
    assert_eq!(rig.next().await.state, ServerState::Starting);
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::StartFailed));
    assert!(
        failed
            .message
            .as_deref()
            .is_some_and(|m| m.contains("port is already allocated")),
        "{failed:?}"
    );
    assert_eq!(failed.exit_code, None);
}

#[tokio::test(start_paused = true)]
async fn no_console_answer_for_60_seconds_kills_and_fails() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let started = Instant::now();
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::StartTimeout));
    assert_eq!(started.elapsed(), START_TIMEOUT);
    assert_eq!(failed.exit_code, Some(137));
    assert!(failed.log_tail.is_some());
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
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    rig.containers.exit("c1", 1);
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::ExitedBeforeReady));
    assert_eq!(failed.exit_code, Some(1));
    assert_eq!(failed.log_tail, Some(vec!["Sys_Error: no map".into()]));
    assert!(failed.message.is_some());
    assert!(rig.calls(is_kill).is_empty());
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

#[tokio::test(start_paused = true)]
async fn an_exit_while_ready_is_a_crash_with_code_and_log() {
    let mut rig = Rig::new().await;
    let lines: Vec<String> = (0..80).map(|n| format!("line {n}")).collect();
    rig.containers.set_log(lines);
    let server_id = rig.ready("k1").await;
    rig.containers.exit("c1", 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.server_id, server_id);
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.reason, None);
    assert_eq!(crashed.exit_code, Some(139));
    let tail = crashed.log_tail.unwrap();
    assert_eq!(tail.len(), LOG_TAIL_LINES);
    assert_eq!(tail.last().unwrap(), "line 79");
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

#[tokio::test(start_paused = true)]
async fn stop_while_ready_asks_to_quit_then_waits() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    let servers = rig.servers.clone();
    let stop = tokio::spawn({
        let server_id = server_id.clone();
        async move { servers.stop(&server_id).await }
    });
    assert_eq!(rig.next().await.state, ServerState::Stopping);
    settle(|| rig.consoles.commands().contains(&"quit".to_string())).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!stop.is_finished());
    rig.containers.exit("c1", 0);
    stop.await.unwrap().unwrap();
    let stopped = rig.next().await;
    assert_eq!(stopped.state, ServerState::Stopped);
    assert_eq!(stopped.reason, Some(EndReason::Requested));
    assert_eq!(stopped.exit_code, None);
    assert!(rig.calls(is_kill).is_empty());
    assert_eq!(rig.calls(is_remove), [Call::Remove("c1".into())]);
    assert!(rig.record(&server_id).stop_requested);
}

#[tokio::test(start_paused = true)]
async fn stop_kills_after_10_seconds() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    let asked = Instant::now();
    rig.servers.stop(&server_id).await.unwrap();
    assert_eq!(asked.elapsed(), STOP_GRACE);
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    assert_eq!(rig.next().await.state, ServerState::Stopping);
    assert_eq!(rig.next().await.state, ServerState::Stopped);
}

#[tokio::test(start_paused = true)]
async fn stop_while_fetching_cancels_without_a_container() {
    let mut rig = Rig::new().await;
    rig.containers.hold_pull(true);
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    assert_eq!(rig.next().await.state, ServerState::Fetching);
    rig.servers.stop(&server_id).await.unwrap();
    let stopped = rig.next().await;
    assert_eq!(stopped.state, ServerState::Stopped);
    assert_eq!(stopped.reason, Some(EndReason::Requested));
    assert!(rig.calls(is_start).is_empty());
    let record = rig.record(&server_id);
    assert!(record.stop_requested);
    assert_eq!(record.summary, stopped);
}

#[tokio::test(start_paused = true)]
async fn stop_while_starting_kills() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    rig.servers.stop(&server_id).await.unwrap();
    assert_eq!(rig.next().await.state, ServerState::Stopping);
    let stopped = rig.next().await;
    assert_eq!(stopped.state, ServerState::Stopped);
    assert_eq!(stopped.reason, Some(EndReason::Requested));
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    assert_eq!(rig.calls(is_remove), [Call::Remove("c1".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_container_start_kills_the_new_container() {
    let mut rig = Rig::new().await;
    rig.containers.hold_start(true);
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let servers = rig.servers.clone();
    let stop = tokio::spawn(async move { servers.stop(&server_id).await });
    settle(|| !rig.calls(is_start).is_empty()).await;
    assert!(!stop.is_finished());
    rig.containers.hold_start(false);
    stop.await.unwrap().unwrap();
    assert_eq!(rig.next().await.state, ServerState::Stopping);
    assert_eq!(rig.next().await.state, ServerState::Stopped);
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    assert_eq!(rig.calls(is_remove), [Call::Remove("c1".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_kill_that_fails_is_sent_again_when_stopping() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.containers.fail_kills(2);
    let asked = Instant::now();
    rig.servers.stop(&server_id).await.unwrap();
    // The grace, then a kill every 5 seconds until one takes.
    assert_eq!(asked.elapsed(), STOP_GRACE + 2 * WAIT_RETRY);
    assert_eq!(rig.calls(is_kill).len(), 3);
    assert_eq!(rig.until(ServerState::Stopped).await.server_id, server_id);
}

#[tokio::test(start_paused = true)]
async fn a_kill_that_fails_is_sent_again_after_the_start_timeout() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.containers.fail_kills(1);
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let started = Instant::now();
    let failed = rig.next().await;
    assert_eq!(failed.reason, Some(EndReason::StartTimeout));
    assert_eq!(started.elapsed(), START_TIMEOUT + WAIT_RETRY);
    assert_eq!(rig.calls(is_kill).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_task_that_panics_before_ready_ends_its_server_as_failed() {
    let mut rig = Rig::with(1, |_| true).await;
    rig.containers.panic_on("start");
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::StartFailed));
    let message = failed.message.clone().unwrap();
    assert!(!message.contains("fake"), "{message}");
    assert_eq!(rig.record(&server_id).summary, failed);
    rig.servers.stop(&server_id).await.unwrap();
    assert!(rig.quiet(), "one terminal event");
    // The lock works, and the slot and the port are free again.
    assert_eq!(rig.servers.attach().0, [failed]);
    rig.containers.fail_start(None);
    rig.containers.panic_on("nothing");
    rig.servers.spawn(request("k2")).await.unwrap();
    assert_eq!(rig.next().await.port, Some(27960));
}

#[tokio::test(start_paused = true)]
async fn a_task_that_panics_after_ready_ends_its_server_as_crashed() {
    let mut rig = Rig::new().await;
    rig.containers.panic_on("log_tail");
    let server_id = rig.ready("k1").await;
    rig.containers.exit("c1", 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert!(crashed.message.is_some());
    rig.servers.stop(&server_id).await.unwrap();
    assert!(rig.quiet(), "one terminal event");
    // The exited container is not removed here. The sweep does that.
    assert!(rig.calls(is_remove).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_task_that_panics_while_its_container_runs_has_the_container_killed() {
    let mut rig = Rig::new().await;
    rig.consoles.panic_next();
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    // A stop of the ended server has nothing left to stop.
    rig.servers.stop(&server_id).await.unwrap();
    assert!(rig.quiet(), "one terminal event");
}

#[tokio::test(start_paused = true)]
async fn stop_twice_succeeds_twice() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.servers.stop(&server_id).await.unwrap();
    rig.servers.stop(&server_id).await.unwrap();
    assert_eq!(rig.next().await.state, ServerState::Stopping);
    assert_eq!(rig.next().await.state, ServerState::Stopped);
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
    let server_id = rig.ready("k1").await;
    let containers = rig.containers.clone();
    let (_, stopped) = tokio::join!(
        async move { containers.exit("c1", 139) },
        rig.servers.stop(&server_id)
    );
    stopped.unwrap();
    let mut ends = 0;
    while let Ok(Event::ServerState { server }) = rig.events.try_recv() {
        if ended(&server.state) {
            ends += 1;
        }
    }
    assert_eq!(ends, 1);
    assert_eq!(rig.calls(is_remove).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn command_returns_the_output() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.consoles
        .script("map oa_dm2", Ok("loading oa_dm2\n".into()));
    let output = rig.servers.command(&server_id, "map oa_dm2").await;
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
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let refused = rig.servers.command(&server_id, "status").await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotReady);
    assert!(refused.message.contains("starting"), "{}", refused.message);
    let refused = rig.servers.status(&server_id).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotReady);
}

#[tokio::test(start_paused = true)]
async fn a_console_timeout_is_timeout() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.consoles.script("say hi", Err(gcon::Error::Timeout));
    assert_eq!(
        error_code(rig.servers.command(&server_id, "say hi").await),
        ErrorCode::Timeout
    );
}

#[tokio::test(start_paused = true)]
async fn a_rejected_password_is_console_locked() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.consoles.script("say hi", Err(gcon::Error::Auth));
    assert_eq!(
        error_code(rig.servers.command(&server_id, "say hi").await),
        ErrorCode::ConsoleLocked
    );
}

#[tokio::test(start_paused = true)]
async fn status_returns_name_map_and_players() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    let status = ServerStatus {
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
    assert_eq!(rig.servers.status(&server_id).await.unwrap(), status);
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
    rig.servers.spawn(request("k2")).await.unwrap();
    let second = rig.next().await;
    assert_ne!(second.server_id, first);
    assert_eq!(second.port, Some(27960));
}

#[tokio::test(start_paused = true)]
async fn the_container_id_is_saved_as_soon_as_the_container_starts() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    settle(|| rig.record(&server_id).container_id.is_some()).await;
    let record = rig.record(&server_id);
    assert_eq!(record.container_id.as_deref(), Some("c1"));
    assert_eq!(record.summary.state, ServerState::Starting);
    assert_eq!(record.summary.container_id, None);
    // Saving the ID is not a state change, so nothing is published.
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_failed_save_of_the_container_id_kills_the_container() {
    let mut rig = Rig::new().await;
    // A silent console keeps the server from `ready`, so only the ID's save can fail it.
    rig.consoles.fail_next(usize::MAX);
    rig.containers.hold_start(true);
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    settle(|| !rig.calls(is_start).is_empty()).await;
    let meta = rig.root.path().join("meta");
    std::fs::remove_dir_all(&meta).unwrap();
    std::fs::write(&meta, "").unwrap();
    rig.containers.hold_start(false);
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::StartFailed));
    assert_eq!(failed.exit_code, Some(137));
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
    let refused = rig.servers.spawn(request("k1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Internal);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(rig.quiet());
    assert!(rig.servers.attach().0.is_empty());
    assert!(rig.calls(|c| !matches!(c, Call::List)).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_failed_save_while_stopping_still_ends_stopped() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.break_saves();
    rig.servers.stop(&server_id).await.unwrap();
    let stopped = rig.next().await;
    assert_eq!(stopped.state, ServerState::Stopped, "no stopping event");
    assert_eq!(stopped.reason, Some(EndReason::Requested));
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_save_fails_the_server() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    // A file where the records directory was refuses every save, even for root.
    let meta = rig.root.path().join("meta");
    std::fs::remove_dir_all(&meta).unwrap();
    std::fs::write(&meta, "").unwrap();
    rig.consoles.fail_next(0);
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::StartFailed));
    assert_eq!(failed.exit_code, Some(137));
    assert_eq!(rig.calls(is_kill), [Call::Kill("c1".into())]);
    settle(|| rig.calls(is_remove) == [Call::Remove("c1".into())]).await;
}

/// Everything the unit tests log, kept in memory.
#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// The logs of every test in this binary from the first call on.
    /// A global subscriber, because tracing caches per call site whether anyone listens,
    /// and a subscriber for one thread races with the tests on other threads.
    fn global() -> &'static Logs {
        static LOGS: std::sync::OnceLock<Logs> = std::sync::OnceLock::new();
        LOGS.get_or_init(|| {
            let logs = Logs::default();
            let writer = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
            logs
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test(start_paused = true)]
async fn the_log_says_why_a_server_failed() {
    let logs = Logs::global();
    let mut rig = Rig::new().await;
    rig.containers
        .fail_start(Some("the disk under the log test is full"));
    rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    assert!(logs.text().contains("the disk under the log test is full"));
}

#[tokio::test(start_paused = true)]
async fn a_docker_failure_leaves_the_agent_serving() {
    let mut rig = Rig::new().await;
    rig.containers.fail_start(Some("no space left on device"));
    rig.servers.spawn(request("k1")).await.unwrap();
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
    assert_eq!(rig.next().await.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_vanished_container_is_a_crash_without_code_or_log() {
    let mut rig = Rig::new().await;
    rig.ready("k1").await;
    rig.containers.vanish("c1");
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.exit_code, None);
    assert_eq!(crashed.log_tail, None);
}

#[tokio::test(start_paused = true)]
async fn attach_sees_each_change_once() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    let (servers, mut events) = rig.servers.attach();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].server_id, server_id);
    assert_eq!(servers[0].state, ServerState::Starting);
    rig.consoles.fail_next(0);
    let Event::ServerState { server } = events.recv().await.unwrap();
    assert_eq!(server.state, ServerState::Ready);
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_keeps_no_password() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    let secret = rig.root.path().join(format!("secrets/{server_id}.cfg"));
    assert!(secret.exists());
    assert!(!rig.record(&server_id).password.is_empty());
    rig.servers.stop(&server_id).await.unwrap();
    assert!(!secret.exists());
    assert_eq!(rig.record(&server_id).password, "");
    let server_dir = rig.root.path().join(format!("servers/{server_id}"));
    assert!(server_dir.exists());
}

#[tokio::test(start_paused = true)]
async fn an_ended_record_found_at_start_loses_its_password() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Stopped, None));
    let secret = rig.root.path().join(format!("secrets/{STORED_ID}.cfg"));
    std::fs::write(&secret, "rcon_password x").unwrap();
    assert_eq!(rig.reopen().await.len(), 1);
    assert!(!secret.exists());
    assert_eq!(rig.record(STORED_ID).password, "");
}

#[tokio::test(start_paused = true)]
async fn a_server_that_ended_while_the_agent_was_away_loses_its_password() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Ready, None));
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Crashed);
    assert_eq!(rig.record(STORED_ID).password, "");
}

#[tokio::test(start_paused = true)]
async fn a_live_server_found_at_start_keeps_its_password() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Ready, Some(&container)));
    rig.reopen().await;
    assert_eq!(rig.record(STORED_ID).password, STORED_PASSWORD);
}

/// The record and the directory of `server_id` in the state directory.
fn files(rig: &Rig, server_id: &str) -> (PathBuf, PathBuf) {
    (
        rig.root.path().join(format!("meta/{server_id}.json")),
        rig.root.path().join(format!("servers/{server_id}")),
    )
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_is_dropped_after_the_retention_time() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.servers.stop(&server_id).await.unwrap();
    let (record, dir) = files(&rig, &server_id);
    tokio::time::sleep(KEEP - SWEEP_EVERY).await;
    assert_eq!(rig.servers.attach().0.len(), 1);
    assert!(record.exists() && dir.exists());
    tokio::time::sleep(3 * SWEEP_EVERY).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(!record.exists() && !dir.exists());
}

#[tokio::test(start_paused = true)]
async fn a_dropped_server_is_unknown_and_its_key_is_free() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.servers.stop(&server_id).await.unwrap();
    tokio::time::sleep(PAST_KEEP).await;
    let stop = rig.servers.stop(&server_id).await;
    assert_eq!(error_code(stop), ErrorCode::UnknownServer);
    let again = rig.servers.spawn(request("k1")).await.unwrap();
    assert_ne!(again, server_id);
}

#[tokio::test(start_paused = true)]
async fn dropping_a_server_sends_no_event() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.servers.stop(&server_id).await.unwrap();
    rig.until(ServerState::Stopped).await;
    tokio::time::sleep(PAST_KEEP).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_live_server_is_never_dropped() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    tokio::time::sleep(3 * KEEP).await;
    assert_eq!(rig.servers.attach().0[0].state, ServerState::Ready);
    assert!(files(&rig, &server_id).1.exists());
    let secret = rig.root.path().join(format!("secrets/{server_id}.cfg"));
    assert!(secret.exists());
}

#[tokio::test(start_paused = true)]
async fn a_restart_starts_the_retention_time_over() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.servers.stop(&server_id).await.unwrap();
    tokio::time::sleep(KEEP - SWEEP_EVERY).await;
    assert_eq!(rig.reopen().await.len(), 1);
    tokio::time::sleep(KEEP - SWEEP_EVERY).await;
    assert_eq!(rig.servers.attach().0.len(), 1);
    tokio::time::sleep(3 * SWEEP_EVERY).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(!files(&rig, &server_id).0.exists());
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_is_kept_while_its_container_runs_and_for_the_full_time_after() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Crashed, Some(&container)));
    let (record, dir) = files(&rig, STORED_ID);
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
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Failed).await;
    assert_eq!(rig.record(&server_id).container_id, None);
    // Docker started the container all the same.
    let container = format!("gspawn-{server_id}");
    rig.containers.place_as(&container, Some(&server_id));
    let (record, dir) = files(&rig, &server_id);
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
    let server_id = rig.ready("k1").await;
    rig.containers.fail_removes(usize::MAX);
    rig.servers.stop(&server_id).await.unwrap();
    let (record, dir) = files(&rig, &server_id);
    tokio::time::sleep(3 * KEEP).await;
    assert!(record.exists() && dir.exists());
    rig.containers.fail_removes(0);
    tokio::time::sleep(KEEP - 2 * SWEEP_EVERY).await;
    assert!(record.exists() && dir.exists());
    tokio::time::sleep(4 * SWEEP_EVERY).await;
    assert!(!record.exists() && !dir.exists());
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_game_is_missing_stays_listed_when_it_ends_and_is_dropped_later() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Ready, Some(&container)));
    rig.uninstall();
    rig.reopen().await;
    rig.servers.stop(STORED_ID).await.unwrap();
    let stopped = rig.next().await;
    assert_eq!(stopped.state, ServerState::Stopped);
    assert_eq!(rig.servers.attach().0, [stopped]);
    tokio::time::sleep(PAST_KEEP).await;
    assert!(rig.servers.attach().0.is_empty());
    assert!(!files(&rig, STORED_ID).0.exists());
    assert!(rig.calls(is_remove).contains(&Call::Remove(container)));
}

#[tokio::test(start_paused = true)]
async fn ended_servers_are_listed_after_a_restart() {
    let mut rig = Rig::new().await;
    rig.containers.fail_pull(Some("pull access denied"));
    rig.servers.spawn(request("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    let fakes = (&rig.containers, &rig.consoles, &rig.source);
    let again = open(rig.root.path(), 4, |_| true, fakes).await;
    assert_eq!(again.attach().0, [failed]);
    assert_eq!(again.games()[0].name, "arena");
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_cannot_end_the_server_answers_timeout_after_30_seconds() {
    let mut rig = Rig::new().await;
    rig.consoles.fail_next(usize::MAX);
    let server_id = rig.servers.spawn(request("k1")).await.unwrap();
    rig.until(ServerState::Starting).await;
    settle(|| !rig.calls(is_start).is_empty()).await;
    rig.containers.fail_kills(usize::MAX);
    let asked = Instant::now();
    let refused = rig.servers.stop(&server_id).await.unwrap_err();
    assert_eq!(asked.elapsed(), Duration::from_secs(30));
    assert_eq!(refused.code, ErrorCode::Timeout);
    assert_eq!(
        refused.message,
        "the server has not ended yet, the stop continues"
    );
    // The stop carries on.
    rig.containers.fail_kills(0);
    assert_eq!(rig.until(ServerState::Stopped).await.server_id, server_id);
    rig.servers.stop(&server_id).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_stop_of_a_ready_server_waits_30_seconds_past_the_grace() {
    let mut rig = Rig::new().await;
    let server_id = rig.ready("k1").await;
    rig.containers.fail_kills(usize::MAX);
    let asked = Instant::now();
    let refused = rig.servers.stop(&server_id).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Timeout);
    assert_eq!(asked.elapsed(), STOP_GRACE + Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn a_fetching_server_fails_with_agent_restarted() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Fetching, None));
    let list = rig.reopen().await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].state, ServerState::Failed);
    assert_eq!(list[0].reason, Some(EndReason::AgentRestarted));
    assert!(list[0].message.is_some());
    assert_eq!(rig.record(STORED_ID).summary, list[0]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_without_its_container_fails_with_agent_restarted() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Starting, None));
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Failed);
    assert_eq!(list[0].reason, Some(EndReason::AgentRestarted));
    assert_eq!(rig.record(STORED_ID).summary, list[0]);
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_with_its_container_is_probed_again() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Starting, Some(&container)));
    rig.consoles.fail_next(usize::MAX);
    let opened = Instant::now();
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Starting);
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::StartTimeout));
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
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Starting, Some(&container)));
    rig.reopen().await;
    assert_eq!(rig.next().await.state, ServerState::Ready);
}

#[tokio::test(start_paused = true)]
async fn a_ready_server_with_its_container_is_watched_again() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let record = stored(ServerState::Ready, Some(&container));
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, [record.summary]);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.quiet());
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.exit_code, Some(139));
    assert!(crashed.log_tail.is_some());
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn an_exited_container_of_a_ready_server_is_a_crash() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.containers.exit(&container, 1);
    rig.save(&stored(ServerState::Ready, Some(&container)));
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Ready);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.exit_code, Some(1));
    assert!(crashed.log_tail.is_some());
}

#[tokio::test(start_paused = true)]
async fn a_ready_server_without_its_container_is_crashed() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Ready, None));
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Crashed);
    assert_eq!(list[0].reason, None);
    assert_eq!(list[0].exit_code, None);
    assert_eq!(list[0].log_tail, None);
    assert_eq!(rig.record(STORED_ID).summary, list[0]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_stopping_server_with_its_container_finishes_the_stop() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let mut record = stored(ServerState::Stopping, Some(&container));
    record.stop_requested = true;
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Stopping);
    let stopped = rig.next().await;
    assert_eq!(stopped.state, ServerState::Stopped);
    assert_eq!(stopped.reason, Some(EndReason::Requested));
    assert_eq!(rig.calls(is_kill), [Call::Kill(container.clone())]);
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn a_stopping_server_without_its_container_is_stopped() {
    let mut rig = Rig::new().await;
    // A stop asked for while the server was ready, before its state changed.
    let mut record = stored(ServerState::Ready, None);
    record.stop_requested = true;
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Stopped);
    assert_eq!(list[0].reason, Some(EndReason::Requested));
    assert_eq!(rig.record(STORED_ID).summary, list[0]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn an_ended_server_with_its_container_has_the_container_removed() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.containers.exit(&container, 139);
    let mut record = stored(ServerState::Crashed, Some(&container));
    record.summary.exit_code = Some(139);
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, [record.summary]);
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
    let container = rig.containers.place(Some(STORED_ID));
    let file = rig
        .root
        .path()
        .join("meta")
        .join(format!("{STORED_ID}.json"));
    std::fs::write(file, "{ not json").unwrap();
    let list = rig.reopen().await;
    assert_eq!(list, [unmanaged(STORED_ID, &container)]);
}

#[tokio::test(start_paused = true)]
async fn an_exited_container_without_a_record_is_left_alone() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("s-lost00000001"));
    rig.containers.exit(&container, 0);
    assert!(rig.reopen().await.is_empty());
    assert!(
        rig.calls(|c| matches!(c, Call::Kill(_) | Call::Remove(_)))
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn a_label_that_is_no_server_id_is_listed_under_the_container_id() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some("../../etc\n"));
    let list = rig.reopen().await;
    assert_eq!(list, [unmanaged(&format!("s-{container}"), &container)]);
}

#[tokio::test(start_paused = true)]
async fn a_label_too_long_for_a_request_is_listed_under_the_container_id() {
    let mut rig = Rig::new().await;
    // A request carries a server ID of at most 64 bytes.
    let longest = format!("s-{}", "a".repeat(62));
    let too_long = format!("s-{}", "b".repeat(63));
    let kept = rig.containers.place(Some(&longest));
    let renamed = rig.containers.place(Some(&too_long));
    let list = rig.reopen().await;
    let expected = [
        unmanaged(&longest, &kept),
        unmanaged(&format!("s-{renamed}"), &renamed),
    ];
    assert_eq!(list, expected);
    let stop = serde_json::json!({"type": "stop", "id": 1, "server_id": longest});
    assert!(gspawn_protocol::BrokerMessage::parse(&stop.to_string()).is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_container_is_matched_by_its_label_when_the_record_has_no_container_id() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Ready, None));
    let list = rig.reopen().await;
    assert_eq!(list.len(), 1, "no unmanaged entry: {list:?}");
    assert_eq!(list[0].state, ServerState::Ready);
    rig.containers.exit(&container, 139);
    assert_eq!(rig.next().await.exit_code, Some(139));
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn a_server_found_at_start_gets_the_current_address() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let mut record = stored(ServerState::Ready, Some(&container));
    record.summary.address = Some("198.51.100.7".into());
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list[0].address.as_deref(), Some("192.0.2.10"));
    assert_eq!(rig.record(STORED_ID).summary, list[0]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_command_works_on_a_server_found_after_a_restart() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Ready, Some(&container)));
    rig.reopen().await;
    rig.consoles.script("status", Ok("map oa_dm1\n".into()));
    let output = rig.servers.command(STORED_ID, "status").await;
    assert_eq!(output.unwrap(), "map oa_dm1\n");
    assert_eq!(
        rig.consoles.opened(),
        [(27960, STORED_PASSWORD.to_string())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_key_stays_bound_after_a_restart() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Ready, Some(&container)));
    rig.reopen().await;
    assert_eq!(rig.servers.spawn(request("k1")).await.unwrap(), STORED_ID);
    let mut other = request("k1");
    other.label = "match-8".into();
    assert_eq!(
        error_code(rig.servers.spawn(other).await),
        ErrorCode::RequestKeyConflict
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
    expected.state = ServerState::Stopped;
    expected.reason = Some(EndReason::Requested);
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
        error_code(rig.servers.spawn(request("k1")).await),
        ErrorCode::ServerLimit
    );
}

#[tokio::test(start_paused = true)]
async fn a_docker_outage_at_start_does_not_crash_a_ready_server() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let record = stored(ServerState::Ready, Some(&container));
    rig.save(&record);
    rig.containers.fail_lists(usize::MAX);
    rig.containers.fail_waits(3);
    let list = rig.reopen().await;
    assert_eq!(list, std::slice::from_ref(&record.summary));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(rig.quiet());
    assert_eq!(rig.record(STORED_ID).summary, record.summary);
    // Docker is back: the server is watched as before.
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_server_without_a_container_id_waits_for_docker_at_start() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Starting, None));
    rig.save(&{
        let mut ready = stored(ServerState::Ready, None);
        ready.summary.server_id = "s-stored000002".into();
        ready.request_key = "k2".into();
        ready
    });
    rig.containers.fail_lists(3);
    let opened = Instant::now();
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Starting);
    assert_eq!(list[1].state, ServerState::Ready);
    tokio::time::sleep(Duration::from_secs(9)).await;
    assert!(rig.quiet(), "nothing is decided while Docker cannot list");
    // The listing works again: the starting server has its container, the ready one has none.
    let mut seen = [rig.next().await, rig.next().await];
    seen.sort_by(|a, b| a.server_id.cmp(&b.server_id));
    assert!(opened.elapsed() >= Duration::from_secs(10));
    assert_eq!(seen[0].state, ServerState::Ready);
    assert_eq!(seen[1].state, ServerState::Crashed);
    assert_eq!(rig.record(STORED_ID).container_id, Some(container));
}

#[tokio::test(start_paused = true)]
async fn an_unmanaged_container_that_exits_is_dropped_with_one_event() {
    let mut rig = Rig::with(1, |_| true).await;
    let container = rig.containers.place(Some("s-lost00000001"));
    rig.reopen().await;
    rig.containers.exit(&container, 2);
    let crashed = rig.next().await;
    let mut expected = unmanaged("s-lost00000001", &container);
    expected.state = ServerState::Crashed;
    expected.exit_code = Some(2);
    assert_eq!(crashed, expected);
    assert!(rig.quiet(), "one event");
    assert!(rig.servers.attach().0.is_empty());
    assert!(
        rig.calls(|c| matches!(c, Call::Kill(_) | Call::Remove(_)))
            .is_empty()
    );
    // The slot is free again.
    rig.servers.spawn(request("k1")).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_running_container_of_an_ended_record_is_listed_as_unmanaged() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let mut record = stored(ServerState::Crashed, Some(&container));
    record.summary.message = Some("the agent failed while it ran the server".into());
    rig.save(&record);
    let list = rig.reopen().await;
    let derived = format!("s-{container}");
    assert_eq!(
        list,
        [unmanaged(&derived, &container), record.summary.clone()]
    );
    assert!(rig.calls(is_remove).is_empty());
    rig.servers.stop(&derived).await.unwrap();
    assert_eq!(rig.calls(is_kill), [Call::Kill(container)]);
    assert!(rig.calls(is_remove).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_running_container_wins_over_an_exited_one_with_the_same_label() {
    let mut rig = Rig::new().await;
    let named = rig.containers.place(Some(STORED_ID));
    rig.containers.exit(&named, 0);
    let running = rig.containers.place(Some(STORED_ID));
    let record = stored(ServerState::Ready, Some(&named));
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, [record.summary], "no unmanaged entry");
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(rig.quiet(), "the running container is watched");
    rig.containers.exit(&running, 139);
    assert_eq!(rig.next().await.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_stop_in_progress_waits_for_docker_after_an_outage_at_start() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let mut record = stored(ServerState::Stopping, Some(&container));
    record.stop_requested = true;
    rig.save(&record);
    rig.containers.fail_lists(usize::MAX);
    rig.containers.fail_waits(4);
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Stopping);
    // Four failed waits, 5 seconds apart: no answer from Docker for 20 seconds.
    tokio::time::sleep(Duration::from_secs(19)).await;
    assert!(rig.quiet(), "not stopped before Docker answers");
    assert_eq!(rig.record(STORED_ID).summary.state, ServerState::Stopping);
    let stopped = rig.next().await;
    assert_eq!(stopped.state, ServerState::Stopped);
    assert_eq!(stopped.reason, Some(EndReason::Requested));
}

#[tokio::test(start_paused = true)]
async fn a_container_without_an_id_is_not_listed() {
    let mut rig = Rig::new().await;
    rig.containers.place_as("", Some("../x"));
    assert!(rig.reopen().await.is_empty());
}

impl Rig {
    /// Removes the game definition, as an operator with a typo in it would.
    fn uninstall(&self) {
        std::fs::remove_file(self.root.path().join("games").join("arena.toml")).unwrap();
    }

    fn install(&self) {
        std::fs::write(self.root.path().join("games").join("arena.toml"), GAME).unwrap();
    }
}

/// What the agent lists for the stored server while its game definition is missing.
fn orphaned(container_id: &str) -> ServerSummary {
    let mut summary = unmanaged(STORED_ID, container_id);
    summary.label = "match-7".into();
    summary.game = "arena".into();
    summary
}

#[tokio::test(start_paused = true)]
async fn a_running_server_whose_game_is_missing_is_listed_as_unmanaged_under_its_own_id() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let record = stored(ServerState::Ready, Some(&container));
    rig.save(&record);
    rig.uninstall();
    let list = rig.reopen().await;
    assert_eq!(list, [orphaned(&container)]);
    assert!(rig.record(STORED_ID) == record, "the record is untouched");
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.quiet());
    assert!(
        rig.calls(|c| matches!(c, Call::Kill(_) | Call::Remove(_)))
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn a_restored_game_definition_brings_the_server_back() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let record = stored(ServerState::Ready, Some(&container));
    rig.save(&record);
    rig.uninstall();
    rig.reopen().await;
    rig.install();
    let list = rig.reopen().await;
    assert_eq!(list, std::slice::from_ref(&record.summary));
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.exit_code, Some(139));
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_game_is_missing_is_kept_while_docker_cannot_list() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    let record = stored(ServerState::Ready, Some(&container));
    rig.save(&record);
    rig.uninstall();
    rig.containers.fail_lists(usize::MAX);
    let list = rig.reopen().await;
    assert_eq!(list, [orphaned(&container)]);
    assert!(rig.record(STORED_ID) == record, "the record is untouched");
}

#[tokio::test(start_paused = true)]
async fn stopping_a_server_whose_game_is_missing_saves_it_as_stopped() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.save(&stored(ServerState::Ready, Some(&container)));
    rig.uninstall();
    rig.reopen().await;
    rig.servers.stop(STORED_ID).await.unwrap();
    let saved = rig.record(STORED_ID).summary;
    assert_eq!(saved.state, ServerState::Stopped);
    assert_eq!(saved.reason, Some(EndReason::Requested));
    assert_eq!(saved.port, Some(27960), "the server as it was spawned");
    assert_eq!(rig.next().await, saved);
    assert_eq!(rig.servers.attach().0, std::slice::from_ref(&saved));
    // The next start finds an ended server and its exited container.
    let list = rig.reopen().await;
    assert_eq!(list, [saved]);
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_game_is_missing_and_whose_container_exited_is_crashed() {
    let mut rig = Rig::new().await;
    let container = rig.containers.place(Some(STORED_ID));
    rig.containers.exit(&container, 1);
    rig.save(&stored(ServerState::Ready, Some(&container)));
    rig.uninstall();
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Crashed);
    assert_eq!(
        list[0].message.as_deref(),
        Some("the game is not installed")
    );
    assert_eq!(rig.record(STORED_ID).summary, list[0]);
    assert_eq!(rig.calls(is_remove), [Call::Remove(container)]);
    assert!(rig.quiet());
}

#[tokio::test(start_paused = true)]
async fn a_record_finds_its_container_by_id_after_a_new_enrollment() {
    let mut rig = Rig::new().await;
    // The container carries the agent ID of an earlier enrollment.
    let container = rig.containers.place_for("agent-0", Some(STORED_ID));
    let record = stored(ServerState::Ready, Some(&container));
    rig.save(&record);
    let list = rig.reopen().await;
    assert_eq!(list, std::slice::from_ref(&record.summary));
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(rig.quiet(), "the container is watched");
    rig.containers.exit(&container, 139);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.exit_code, Some(139));
    settle(|| rig.calls(is_remove) == [Call::Remove(container.clone())]).await;
}

#[tokio::test(start_paused = true)]
async fn a_ready_server_whose_container_is_gone_crashes_once_docker_says_so() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Ready, Some("c9")));
    let list = rig.reopen().await;
    assert_eq!(list[0].state, ServerState::Ready);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(crashed.exit_code, None);
    assert_eq!(crashed.log_tail, None);
    assert_eq!(
        rig.calls(|c| matches!(c, Call::Wait(_))),
        [Call::Wait("c9".into())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_starting_server_whose_container_is_gone_fails_once_docker_says_so() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Starting, Some("c9")));
    rig.reopen().await;
    let failed = rig.next().await;
    assert_eq!(failed.state, ServerState::Failed);
    assert_eq!(failed.reason, Some(EndReason::ExitedBeforeReady));
    assert_eq!(failed.exit_code, None);
}

#[tokio::test(start_paused = true)]
async fn a_server_whose_game_is_missing_and_whose_container_is_gone_is_saved_as_crashed() {
    let mut rig = Rig::new().await;
    rig.save(&stored(ServerState::Ready, Some("c9")));
    rig.uninstall();
    assert_eq!(rig.reopen().await, [orphaned("c9")]);
    let crashed = rig.next().await;
    assert_eq!(crashed.state, ServerState::Crashed);
    assert_eq!(rig.record(STORED_ID).summary, crashed);
    assert_eq!(rig.servers.attach().0, [crashed]);
}

const FILE_URL: &str = "https://files.example/s3cret/a.pk3";
const OTHER_FILE_URL: &str = "https://mirror.example/s3cret/a.pk3";
const FILE_BYTES: &[u8] = b"a small pk3";

/// `request(key)` with the one file `path`, which has the checksum of `bytes`.
fn request_with_file(key: &str, path: &str, url: &str, bytes: &[u8]) -> Spawn {
    let mut spawn = request(key);
    spawn.files = vec![SpawnFile {
        path: path.into(),
        url: url.into(),
        sha256: sha256_hex(bytes),
    }];
    spawn
}

fn with_file(key: &str) -> Spawn {
    request_with_file(key, "base/a.pk3", FILE_URL, FILE_BYTES)
}

/// The text of every record on disk.
fn records_text(rig: &Rig) -> String {
    std::fs::read_dir(rig.root.path().join("meta"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect()
}

#[test]
fn a_spawn_without_files_has_the_digest_it_had_before() {
    // What a 0.2 agent saved for this request. A saved key must still find its server.
    assert_eq!(
        request_digest(&request("k1")),
        "3ce08491a58da8a9943f1201f9081c398e58d97a0d17de2836b4a0e48190d236"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retry_with_another_url_returns_the_same_server() {
    let rig = Rig::new().await;
    rig.source.serve(FILE_URL, FILE_BYTES);
    let first = rig.servers.spawn(with_file("k1")).await.unwrap();
    let retry = request_with_file("k1", "base/a.pk3", OTHER_FILE_URL, FILE_BYTES);
    assert_eq!(rig.servers.spawn(retry).await.unwrap(), first);
}

#[tokio::test(start_paused = true)]
async fn a_retry_with_another_checksum_or_path_is_a_conflict() {
    let rig = Rig::new().await;
    rig.source.serve(FILE_URL, FILE_BYTES);
    rig.servers.spawn(with_file("k1")).await.unwrap();
    for other in [
        request_with_file("k1", "base/a.pk3", FILE_URL, b"other bytes"),
        request_with_file("k1", "base/b.pk3", FILE_URL, FILE_BYTES),
        request("k1"),
    ] {
        assert_eq!(
            error_code(rig.servers.spawn(other).await),
            ErrorCode::RequestKeyConflict
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_required_file_that_is_missing_refuses_the_spawn() {
    let mut rig = Rig::new().await;
    let mut spawn = request("k1");
    spawn.game = "quake".into();
    let refused = rig.servers.spawn(spawn).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::MissingFile);
    assert_eq!(refused.message, "the game requires the file base/pak0.pk3");
    assert!(rig.quiet() && rig.servers.attach().0.is_empty());
    assert!(records_text(&rig).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_path_the_game_does_not_admit_refuses_the_spawn() {
    let mut rig = Rig::new().await;
    for (path, message) in [
        (
            "base/lib.so",
            "the game does not admit the file base/lib.so",
        ),
        ("../a.pk3", "the game does not admit the file ../a.pk3"),
    ] {
        let spawn = request_with_file("k1", path, FILE_URL, FILE_BYTES);
        let refused = rig.servers.spawn(spawn).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::FileNotAllowed);
        assert_eq!(refused.message, message);
    }
    let mut twice = with_file("k1");
    twice.files.push(twice.files[0].clone());
    let refused = rig.servers.spawn(twice).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::FileNotAllowed);
    assert_eq!(refused.message, "the file base/a.pk3 is named twice");
    assert!(rig.quiet() && rig.servers.attach().0.is_empty());
    // No port was taken.
    rig.servers.spawn(request("k2")).await.unwrap();
    assert_eq!(rig.next().await.port, Some(27960));
}

#[tokio::test(start_paused = true)]
async fn a_fetched_file_is_mounted_read_only_at_its_path() {
    let mut rig = Rig::new().await;
    rig.source.serve(FILE_URL, FILE_BYTES);
    rig.servers.spawn(with_file("k1")).await.unwrap();
    rig.until(ServerState::Ready).await;
    let cached = rig.root.path().join("cache").join(sha256_hex(FILE_BYTES));
    assert_eq!(std::fs::read(&cached).unwrap(), FILE_BYTES);
    let started = rig.containers.started();
    assert_eq!(
        started[0].mounts.last(),
        Some(&(cached, "/content/base/a.pk3".into(), true))
    );
    assert_eq!(started[0].mounts.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_failed_download_fails_the_server() {
    let mut rig = Rig::new().await;
    rig.source.fail(FILE_URL, FetchFailure::Status(404));
    let server_id = rig.servers.spawn(with_file("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.reason, Some(EndReason::FetchFailed));
    assert_eq!(
        failed.message.as_deref(),
        Some("cannot fetch base/a.pk3: the server answered 404")
    );
    assert!(rig.calls(is_start).is_empty());
    assert_eq!(rig.record(&server_id).summary, failed);
    // The key is free again, as after every failed spawn.
    rig.source.serve(FILE_URL, FILE_BYTES);
    rig.servers.spawn(with_file("k1")).await.unwrap();
    rig.until(ServerState::Ready).await;
}

#[tokio::test(start_paused = true)]
async fn a_wrong_checksum_fails_the_server() {
    let mut rig = Rig::new().await;
    rig.source.serve(FILE_URL, b"other bytes");
    rig.servers.spawn(with_file("k1")).await.unwrap();
    let failed = rig.until(ServerState::Failed).await;
    assert_eq!(failed.reason, Some(EndReason::ChecksumMismatch));
    assert_eq!(
        failed.message.as_deref(),
        Some("cannot fetch base/a.pk3: the checksum does not match")
    );
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_download_ends_stopped_and_starts_no_container() {
    let mut rig = Rig::new().await;
    rig.source.serve(FILE_URL, FILE_BYTES);
    rig.source.hold(true);
    let server_id = rig.servers.spawn(with_file("k1")).await.unwrap();
    settle(|| !rig.source.opens().is_empty()).await;
    rig.servers.stop(&server_id).await.unwrap();
    let stopped = rig.until(ServerState::Stopped).await;
    assert_eq!(stopped.reason, Some(EndReason::Requested));
    rig.source.hold(false);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(rig.calls(is_start).is_empty());
    assert!(
        !rig.root
            .path()
            .join("cache")
            .join(sha256_hex(FILE_BYTES))
            .exists()
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_arrives_as_the_fetch_ends_starts_no_container() {
    let mut rig = Rig::new().await;
    rig.source.serve(FILE_URL, FILE_BYTES);
    rig.source.hold(true);
    let server_id = rig.servers.spawn(with_file("k1")).await.unwrap();
    settle(|| !rig.source.opens().is_empty()).await;
    // Both happen before the server's task runs again.
    rig.source.hold(false);
    rig.servers.stop(&server_id).await.unwrap();
    assert_eq!(
        rig.until(ServerState::Stopped).await.reason,
        Some(EndReason::Requested)
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(rig.calls(is_start).is_empty());
}

#[tokio::test(start_paused = true)]
async fn no_url_reaches_a_record_or_an_event() {
    let mut rig = Rig::new().await;
    rig.source.serve(FILE_URL, FILE_BYTES);
    rig.servers.spawn(with_file("k1")).await.unwrap();
    let mut shown = String::new();
    loop {
        let summary = rig.next().await;
        shown.push_str(&format!("{summary:?}"));
        // The record as it is in each state, `fetching` included.
        shown.push_str(&records_text(&rig));
        if summary.state == ServerState::Ready {
            break;
        }
    }
    assert!(!shown.is_empty());
    assert!(
        !shown.contains("files.example") && !shown.contains("s3cret"),
        "{shown}"
    );
}

fn with_setting(key: &str, name: &str, value: &str) -> Spawn {
    let mut spawn = request(key);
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
async fn a_setting_the_game_does_not_declare_refuses_the_spawn() {
    let mut rig = Rig::new().await;
    let refused = rig
        .servers
        .spawn(with_setting("k1", "nosuch", "1"))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::SettingNotAllowed);
    assert_eq!(refused.message, "the game has no setting nosuch");
    assert!(rig.quiet() && rig.servers.attach().0.is_empty());
    assert!(records_text(&rig).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_setting_value_the_game_does_not_admit_refuses_the_spawn() {
    let mut rig = Rig::new().await;
    for (name, value) in [("mode", "+quit"), ("mode", "ctf"), ("mod", "a+b")] {
        let refused = rig
            .servers
            .spawn(with_setting("k1", name, value))
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::SettingNotAllowed);
        assert_eq!(
            refused.message,
            format!("the game does not admit that value for the setting {name}")
        );
    }
    assert!(rig.quiet() && rig.servers.attach().0.is_empty());
    assert!(records_text(&rig).is_empty());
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
        request("k1"),
    ] {
        assert_eq!(
            error_code(rig.servers.spawn(other).await),
            ErrorCode::RequestKeyConflict
        );
    }
}

#[test]
fn a_file_and_a_setting_of_the_same_bytes_do_not_share_a_digest() {
    let hex = "a".repeat(64);
    let mut file = request("k1");
    file.files = vec![SpawnFile {
        path: "aa".into(),
        url: FILE_URL.into(),
        sha256: hex.clone(),
    }];
    assert_ne!(
        request_digest(&file),
        request_digest(&with_setting("k1", "aa", &hex))
    );
}

#[test]
fn a_spawn_with_a_file_and_a_setting_keeps_its_digest() {
    // Pinned, so a change to how files and settings are hashed is seen. After a release
    // such a change would make a saved key miss its server.
    let mut spawn = with_setting("k1", "mode", "duel");
    spawn.files = with_file("k1").files;
    assert_eq!(
        request_digest(&spawn),
        "a36ca0a0d3cf3c80c4cae84f6620737ad80b322460c00968e04a43a52a46fba5"
    );
}
