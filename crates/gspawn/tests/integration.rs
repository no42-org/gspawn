/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent against a real Docker daemon and a real OpenArena server.
//! Needs the image from `make images` and host networking, so a Linux Docker.
//! Run with `make integration`, or `make integration-linux` on other hosts.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

use bollard::Docker;
use bollard::models::ContainerInspectResponse;
use bollard::query_parameters::{
    InspectContainerOptions, KillContainerOptions, ListContainersOptionsBuilder,
    RemoveContainerOptionsBuilder,
};
use gspawn::containers::LABEL_AGENT;
use gspawn_devbroker::DevBroker;
use gspawn_protocol::{Call, ErrorCode, Outcome, ReplyBody, ServerState, Spawn, SpawnFile};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod common;
use common::{AgentProcess, NO_DOCKER, next_hello, start_broker, wait_for_state};

/// The broker's config text. Its port and password must lose to the agent's.
const CONFIG: &str = "\
set sv_hostname \"gspawn test\"
set rconpassword \"broker-set-this\"
set net_port 28999
set g_gametype 0
map oa_dm1
";

const READY_WITHIN: Duration = Duration::from_secs(90);
const EVENT_WITHIN: Duration = Duration::from_secs(60);

/// An agent process that, when dropped, also when the test fails, is killed first,
/// and then every container with its label is removed. In that order, so the agent
/// cannot start a container after the removal.
struct TestAgent {
    process: Option<AgentProcess>,
}

impl Deref for TestAgent {
    type Target = AgentProcess;

    fn deref(&self) -> &AgentProcess {
        self.process.as_ref().unwrap()
    }
}

impl DerefMut for TestAgent {
    fn deref_mut(&mut self) -> &mut AgentProcess {
        self.process.as_mut().unwrap()
    }
}

impl Drop for TestAgent {
    fn drop(&mut self) {
        let process = self.process.take().unwrap();
        let agent_id = process.agent_id().to_owned();
        drop(process);
        // A drop cannot await, and may run inside a runtime, so this gets a thread of its own.
        let removed = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(remove_containers(&agent_id));
        })
        .join();
        if removed.is_err() && !std::thread::panicking() {
            panic!("cannot remove the test containers");
        }
    }
}

/// Removes every container with the agent label of `agent_id` and returns once none is left.
/// The agent may be removing one of them at the same time.
async fn remove_containers(agent_id: &str) {
    let docker = docker();
    let filters = HashMap::from([("label", vec![format!("{LABEL_AGENT}={agent_id}")])]);
    let options = ListContainersOptionsBuilder::new()
        .all(true)
        .filters(&filters)
        .build();
    let force = RemoveContainerOptionsBuilder::new().force(true).build();
    for _ in 0..40 {
        let containers = docker.list_containers(Some(options.clone())).await.unwrap();
        if containers.is_empty() {
            return;
        }
        for container in containers {
            let id = container.id.unwrap();
            match docker.remove_container(&id, Some(force.clone())).await {
                // 404: already gone. 409: a removal is under way.
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404 | 409,
                    ..
                })
                | Ok(()) => {}
                Err(e) => panic!("cannot remove {id}: {e}"),
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the containers of {agent_id} are still there");
}

fn docker() -> Docker {
    Docker::connect_with_unix_defaults().unwrap()
}

/// An agent started with `GSPAWN_LOG=<log>` and `env`.
async fn agent(broker: &DevBroker, log: &str, env: &[(&str, &str)]) -> TestAgent {
    TestAgent {
        process: Some(AgentProcess::start_with_env(broker, log, env).await),
    }
}

fn spawn_call(key: &str, config: &str) -> Call {
    Call::Spawn(Spawn {
        request_key: key.into(),
        label: "integration".into(),
        game: "openarena".into(),
        config: config.into(),
        files: Vec::new(),
        settings: BTreeMap::new(),
    })
}

async fn request(broker: &DevBroker, agent: &AgentProcess, call: Call) -> Outcome {
    broker.request(agent.agent_id(), call).await.unwrap()
}

/// Sends a spawn of `CONFIG` and returns the server ID.
async fn spawn(broker: &DevBroker, agent: &AgentProcess, key: &str) -> String {
    match request(broker, agent, spawn_call(key, CONFIG)).await {
        Outcome::Result(ReplyBody::Spawn { server_id }) => server_id,
        other => panic!("expected a spawn reply, got {other:?}"),
    }
}

/// Spawns with `key` and waits for `ready`.
async fn spawn_ready(broker: &DevBroker, agent: &AgentProcess, key: &str) -> String {
    let mut events = broker.events();
    let server_id = spawn(broker, agent, key).await;
    wait_for_state(&mut events, &server_id, ServerState::Ready, READY_WITHIN).await;
    server_id
}

/// The stored record of a server, as JSON.
fn record(agent: &AgentProcess, server_id: &str) -> serde_json::Value {
    let path = agent.state_dir().join(format!("meta/{server_id}.json"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The container the stored record of a server names.
fn container_of(agent: &AgentProcess, server_id: &str) -> String {
    record(agent, server_id)["container_id"]
        .as_str()
        .expect("the record names a container")
        .into()
}

/// What Docker says about a container, or `None` when it does not exist.
async fn inspect(container: &str) -> Option<ContainerInspectResponse> {
    match docker()
        .inspect_container(container, None::<InspectContainerOptions>)
        .await
    {
        Ok(found) => Some(found),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => None,
        Err(e) => panic!("cannot inspect {container}: {e}"),
    }
}

async fn running(container: &str) -> bool {
    let found = inspect(container).await.expect("the container exists");
    found.state.and_then(|s| s.running) == Some(true)
}

fn result(outcome: Outcome) -> ReplyBody {
    match outcome {
        Outcome::Result(body) => body,
        Outcome::Error(e) => panic!("expected a result, got {e:?}"),
    }
}

fn error_code(outcome: Outcome) -> ErrorCode {
    match outcome {
        Outcome::Error(e) => e.code,
        Outcome::Result(body) => panic!("expected an error, got {body:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_is_spawned_used_and_stopped() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "trace", &[]).await;
    let mut events = broker.events();

    let server_id = spawn(&broker, &agent, "k-used").await;
    let ready = wait_for_state(&mut events, &server_id, ServerState::Ready, READY_WITHIN).await;
    // The console answered on the agent's port with the agent's password.
    assert_eq!(ready.port, Some(27960));

    let call = Call::Command {
        server_id: server_id.clone(),
        command: "echo hello-gspawn".into(),
    };
    let ReplyBody::Command { output } = result(request(&broker, &agent, call).await) else {
        panic!("expected a command reply");
    };
    assert!(output.contains("hello-gspawn"), "{output}");

    let call = Call::Status {
        server_id: server_id.clone(),
    };
    let ReplyBody::Status(status) = result(request(&broker, &agent, call).await) else {
        panic!("expected a status reply");
    };
    assert_eq!(status.map.as_deref(), Some("oa_dm1"));
    assert_eq!(status.name.as_deref(), Some("gspawn test"));

    let again = spawn(&broker, &agent, "k-used").await;
    assert_eq!(again, server_id);
    let other = spawn_call("k-used", "map oa_dm2\n");
    assert_eq!(
        error_code(request(&broker, &agent, other).await),
        ErrorCode::RequestKeyConflict
    );

    let password = record(&agent, &server_id)["password"]
        .as_str()
        .unwrap()
        .to_owned();
    let container = container_of(&agent, &server_id);
    let found = inspect(&container).await.expect("the container exists");
    let host = found.host_config.unwrap();
    assert_eq!(host.network_mode.as_deref(), Some("host"));
    assert_eq!(host.readonly_rootfs, Some(true));
    let config = found.config.unwrap();
    let user = config.user.unwrap_or_default();
    let uid = user.split(':').next().unwrap();
    assert!(!uid.is_empty() && uid != "0" && uid != "root", "{user}");
    let labels = config.labels.unwrap_or_default();
    let shown: Vec<String> = (config.cmd.unwrap_or_default().into_iter())
        .chain(found.args.unwrap_or_default())
        .chain(config.env.unwrap_or_default())
        .chain(labels.into_iter().flat_map(|(k, v)| [k, v]))
        .collect();
    for secret in [password.as_str(), "broker-set-this"] {
        assert!(!shown.iter().any(|s| s.contains(secret)), "{shown:?}");
    }

    let stop = || Call::Stop {
        server_id: server_id.clone(),
    };
    assert_eq!(
        result(request(&broker, &agent, stop()).await),
        ReplyBody::Stop
    );
    let stopped = wait_for_state(&mut events, &server_id, ServerState::Stopped, EVENT_WITHIN).await;
    assert_eq!(stopped.reason, Some(gspawn_protocol::EndReason::Requested));
    assert!(inspect(&container).await.is_none(), "the container is gone");
    assert_eq!(
        result(request(&broker, &agent, stop()).await),
        ReplyBody::Stop
    );

    let stderr = agent.terminate().await;
    assert!(stderr.contains("connected to the broker"), "{stderr}");
    assert!(
        !stderr.contains("broker-set-this"),
        "the config text is in the log"
    );
    assert!(!stderr.contains(&password), "the password is in the log");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_container_is_reported_as_crashed() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();
    let server_id = spawn(&broker, &agent, "k-killed").await;
    wait_for_state(&mut events, &server_id, ServerState::Ready, READY_WITHIN).await;

    let container = container_of(&agent, &server_id);
    docker()
        .kill_container(&container, None::<KillContainerOptions>)
        .await
        .unwrap();
    let crashed = wait_for_state(&mut events, &server_id, ServerState::Crashed, EVENT_WITHIN).await;
    assert_eq!(crashed.exit_code, Some(137));
    let log_tail = crashed.log_tail.unwrap_or_default();
    assert!(!log_tail.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_survives_an_agent_restart() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "info", &[]).await;
    let server_id = spawn_ready(&broker, &agent, "k-restart").await;
    let container = container_of(&agent, &server_id);

    agent.terminate().await;
    assert!(running(&container).await, "the container still runs");
    let mut events = broker.events();
    agent.restart(&broker).await;
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    let listed = hello.servers.iter().find(|s| s.server_id == server_id);
    assert_eq!(
        listed.map(|s| &s.state),
        Some(&ServerState::Ready),
        "{hello:?}"
    );

    let call = Call::Command {
        server_id: server_id.clone(),
        command: "echo still-here".into(),
    };
    let ReplyBody::Command { output } = result(request(&broker, &agent, call).await) else {
        panic!("expected a command reply");
    };
    assert!(output.contains("still-here"), "{output}");
    let stop = Call::Stop { server_id };
    assert_eq!(
        result(request(&broker, &agent, stop).await),
        ReplyBody::Stop
    );
    assert!(inspect(&container).await.is_none(), "the container is gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_survives_a_broken_link() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let server_id = spawn_ready(&broker, &agent, "k-link").await;

    let mut events = broker.events();
    broker.disconnect(agent.agent_id());
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    let listed = hello.servers.iter().find(|s| s.server_id == server_id);
    assert_eq!(
        listed.map(|s| &s.state),
        Some(&ServerState::Ready),
        "{hello:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_container_without_its_record_is_listed_as_unmanaged() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "info", &[]).await;
    let server_id = spawn_ready(&broker, &agent, "k-unmanaged").await;
    let container = container_of(&agent, &server_id);

    agent.terminate().await;
    std::fs::remove_file(agent.state_dir().join(format!("meta/{server_id}.json"))).unwrap();
    let mut events = broker.events();
    agent.restart(&broker).await;
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    let listed = hello
        .servers
        .iter()
        .find(|s| s.container_id.as_deref() == Some(container.as_str()))
        .unwrap_or_else(|| panic!("the container is listed: {hello:?}"));
    assert_eq!(listed.state, ServerState::Unmanaged);
    let unmanaged_id = listed.server_id.clone();

    let call = Call::Command {
        server_id: unmanaged_id.clone(),
        command: "echo nobody".into(),
    };
    assert_eq!(
        error_code(request(&broker, &agent, call).await),
        ErrorCode::NotReady
    );
    let stop = Call::Stop {
        server_id: unmanaged_id,
    };
    assert_eq!(
        result(request(&broker, &agent, stop).await),
        ReplyBody::Stop
    );
    assert!(!running(&container).await, "the container no longer runs");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_without_docker_fails_cleanly() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &NO_DOCKER).await;
    let mut events = broker.events();
    let server_id = spawn(&broker, &agent, "k-no-docker").await;
    let failed = wait_for_state(&mut events, &server_id, ServerState::Failed, EVENT_WITHIN).await;
    assert_eq!(
        failed.reason,
        Some(gspawn_protocol::EndReason::ImagePullFailed)
    );
    assert!(failed.message.is_some_and(|m| !m.is_empty()));
    let ReplyBody::List { servers } = result(request(&broker, &agent, Call::List).await) else {
        panic!("expected a list reply");
    };
    assert!(servers.iter().any(|s| s.server_id == server_id));
}

/// A `.pk3` that holds the one file `gspawn-test.txt`: a zip archive without compression.
/// The engine skips an archive with no file in it.
const TEST_PK3: &[u8] =
    b"\x50\x4b\x03\x04\x14\x00\x00\x00\x00\x00\x00\x00\x21\x5c\x31\x73\x96\x6e\x07\x00\
    \x00\x00\x07\x00\x00\x00\x0f\x00\x00\x00\x67\x73\x70\x61\x77\x6e\x2d\x74\x65\x73\
    \x74\x2e\x74\x78\x74\x67\x73\x70\x61\x77\x6e\x0a\x50\x4b\x01\x02\x14\x03\x14\x00\
    \x00\x00\x00\x00\x00\x00\x21\x5c\x31\x73\x96\x6e\x07\x00\x00\x00\x07\x00\x00\x00\
    \x0f\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xa4\x01\x00\x00\x00\x00\x67\x73\
    \x70\x61\x77\x6e\x2d\x74\x65\x73\x74\x2e\x74\x78\x74\x50\x4b\x05\x06\x00\x00\x00\
    \x00\x01\x00\x01\x00\x3d\x00\x00\x00\x34\x00\x00\x00\x00\x00";

/// Serves `TEST_PK3` to every request on 127.0.0.1 and returns the URL of a file there.
/// The path holds a word that must never show up in the agent's log.
async fn serve_pk3() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/presigned-s3cret/zz.pk3",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut read = Vec::new();
            while !read.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buffer = [0u8; 1024];
                match socket.read(&mut buffer).await {
                    Ok(n) if n > 0 => read.extend_from_slice(&buffer[..n]),
                    _ => break,
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                TEST_PK3.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(TEST_PK3).await;
        }
    });
    url
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A spawn of `CONFIG` with the one file `baseoa/zz-gspawn-test.pk3`.
fn spawn_with_file(key: &str, url: &str, sha256: String) -> Call {
    let Call::Spawn(mut spawn) = spawn_call(key, CONFIG) else {
        unreachable!();
    };
    spawn.files = vec![SpawnFile {
        path: "baseoa/zz-gspawn-test.pk3".into(),
        url: url.into(),
        sha256,
    }];
    Call::Spawn(spawn)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_fetches_a_file_and_mounts_it_read_only() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "trace", &[]).await;
    let mut events = broker.events();
    let url = serve_pk3().await;

    let call = spawn_with_file("k-file", &url, sha256_hex(TEST_PK3));
    let ReplyBody::Spawn { server_id } = result(request(&broker, &agent, call).await) else {
        panic!("expected a spawn reply");
    };
    wait_for_state(&mut events, &server_id, ServerState::Ready, READY_WITHIN).await;

    let container = container_of(&agent, &server_id);
    let found = inspect(&container).await.expect("the container exists");
    let mount = found
        .mounts
        .unwrap_or_default()
        .into_iter()
        .find(|m| {
            m.destination.as_deref() == Some("/usr/lib/openarena-server/baseoa/zz-gspawn-test.pk3")
        })
        .expect("the file is mounted");
    assert_eq!(mount.rw, Some(false));
    assert!(
        mount
            .source
            .is_some_and(|s| s.ends_with(&format!("/cache/{}", sha256_hex(TEST_PK3))))
    );
    // The engine found the file in its game directory.
    let call = Call::Command {
        server_id: server_id.clone(),
        command: "path".into(),
    };
    let ReplyBody::Command { output } = result(request(&broker, &agent, call).await) else {
        panic!("expected a command reply");
    };
    assert!(
        output.contains("baseoa/zz-gspawn-test.pk3 (1 files)"),
        "{output}"
    );

    let stop = Call::Stop {
        server_id: server_id.clone(),
    };
    assert_eq!(
        result(request(&broker, &agent, stop).await),
        ReplyBody::Stop
    );
    let stderr = agent.terminate().await;
    assert!(!stderr.contains("s3cret"), "the URL is in the log");
    let authority = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let port = authority.rsplit(':').next().unwrap();
    assert!(
        !stderr.contains(authority) && !stderr.contains(&format!("port={port}")),
        "the host of the URL is in the log"
    );
    assert!(!record(&agent, &server_id).to_string().contains("s3cret"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_with_a_wrong_checksum_fails() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();
    let url = serve_pk3().await;

    let call = spawn_with_file("k-bad-sum", &url, sha256_hex(b"another file"));
    let ReplyBody::Spawn { server_id } = result(request(&broker, &agent, call).await) else {
        panic!("expected a spawn reply");
    };
    let failed = wait_for_state(&mut events, &server_id, ServerState::Failed, EVENT_WITHIN).await;
    assert_eq!(
        failed.reason,
        Some(gspawn_protocol::EndReason::ChecksumMismatch)
    );
    assert_eq!(
        failed.message.as_deref(),
        Some("cannot fetch baseoa/zz-gspawn-test.pk3: the checksum does not match")
    );
    assert_eq!(
        record(&agent, &server_id)["container_id"],
        serde_json::Value::Null
    );
}

/// The value the engine reports for the cvar `dedicated`.
async fn dedicated_of(broker: &DevBroker, agent: &AgentProcess, server_id: &str) -> String {
    let call = Call::Command {
        server_id: server_id.into(),
        command: "dedicated".into(),
    };
    match result(request(broker, agent, call).await) {
        ReplyBody::Command { output } => output,
        other => panic!("expected a command reply, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_sets_a_startup_setting() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();

    // `dedicated 2` announces the server to the engine's public master servers. A test
    // must not, so its config names no master before the map starts.
    let no_masters: String = (1..=5)
        .map(|n| format!("set sv_master{n} \"\"\n"))
        .collect();
    let Call::Spawn(mut spawn) = spawn_call("k-setting", &format!("{no_masters}{CONFIG}")) else {
        unreachable!();
    };
    spawn.settings.insert("dedicated".into(), "2".into());
    let ReplyBody::Spawn { server_id: set } =
        result(request(&broker, &agent, Call::Spawn(spawn)).await)
    else {
        panic!("expected a spawn reply");
    };
    wait_for_state(&mut events, &set, ServerState::Ready, READY_WITHIN).await;
    let output = dedicated_of(&broker, &agent, &set).await;
    assert!(output.contains("\"dedicated\" is:\"2"), "{output}");

    // A spawn that leaves the setting out gets the definition's default.
    let default = spawn_ready(&broker, &agent, "k-default").await;
    let output = dedicated_of(&broker, &agent, &default).await;
    assert!(output.contains("\"dedicated\" is:\"1"), "{output}");

    let Call::Spawn(mut refused) = spawn_call("k-refused", CONFIG) else {
        unreachable!();
    };
    refused.settings.insert("dedicated".into(), "3".into());
    assert_eq!(
        error_code(request(&broker, &agent, Call::Spawn(refused)).await),
        ErrorCode::SettingNotAllowed
    );
}
