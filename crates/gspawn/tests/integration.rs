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
use std::path::{Path, PathBuf};
use std::time::Duration;

use bollard::Docker;
use bollard::auth::DockerCredentials;
use bollard::models::{ContainerCreateBody, ContainerInspectResponse, HostConfig};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
    InspectImageOptions, KillContainerOptions, ListContainersOptionsBuilder,
    PushImageOptionsBuilder, RemoveContainerOptionsBuilder, RemoveImageOptionsBuilder,
    StartContainerOptions, TagImageOptionsBuilder,
};
use futures_util::TryStreamExt;
use gspawn::containers::LABEL_AGENT;
use gspawn::tls::Trust;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};
use gspawn_protocol::{
    Artifact, Call, EndReason, ErrorCode, Event, Outcome, RegistryLogin, ReplyBody, Server,
    ServerState, Spawn, UploadOutcome,
};
use tokio::sync::broadcast::Receiver;

mod common;
use common::{
    AgentProcess, NO_DOCKER, next_hello, start_broker, start_broker_with, wait_for_state,
};

/// The broker's config text. Its port and password must lose to the agent's.
const CONFIG: &str = "\
set sv_hostname \"gspawn test\"
set rconpassword \"broker-set-this\"
set net_port 28999
set g_gametype 0
map oa_dm1
";

/// The `config_path` of the sample package in `packages/openarena/gspawn.toml`.
const CONFIG_PATH: &str = "baseoa/server.cfg";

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
        let removed = run_apart(async move { remove_containers(&agent_id).await });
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

/// Runs `work` to its end on a thread and a runtime of its own, and returns `Err` when it
/// panicked. For a drop, which cannot await and may run inside a runtime.
fn run_apart<F>(work: F) -> std::thread::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    })
    .join()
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

fn spawn_call(name: &str, config: &str) -> Call {
    Call::Spawn {
        spec: Spawn {
            name: name.into(),
            package: "gspawn-openarena:1".into(),
            settings: BTreeMap::new(),
            config: config.into(),
            max_lifetime_secs: None,
            port: None,
        },
    }
}

async fn request(broker: &DevBroker, agent: &AgentProcess, call: Call) -> Outcome {
    broker.request(agent.agent_id(), call).await.unwrap()
}

/// Sends a spawn of `CONFIG` for the server `name` and returns the name the agent answers.
async fn spawn(broker: &DevBroker, agent: &AgentProcess, name: &str) -> String {
    match request(broker, agent, spawn_call(name, CONFIG)).await {
        Outcome::Result(ReplyBody::Spawn { server }) => server.spec.name,
        other => panic!("expected a spawn reply, got {other:?}"),
    }
}

/// Spawns the server `name` and waits for `ready`.
async fn spawn_ready(broker: &DevBroker, agent: &AgentProcess, name: &str) -> String {
    let mut events = broker.events();
    let name = spawn(broker, agent, name).await;
    wait_for_state(&mut events, &name, ServerState::Ready, READY_WITHIN).await;
    name
}

/// The stored record of a server, as JSON.
fn record(agent: &AgentProcess, name: &str) -> serde_json::Value {
    let path = agent.state_dir().join(format!("meta/{name}.json"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The server directory of a server.
fn server_dir(agent: &AgentProcess, name: &str) -> PathBuf {
    agent.state_dir().join("servers").join(name)
}

/// The server log the agent keeps for a server that has ended.
fn log_file(agent: &AgentProcess, name: &str) -> PathBuf {
    agent.state_dir().join(format!("meta/{name}.log"))
}

/// The container the stored record of a server names.
fn container_of(agent: &AgentProcess, name: &str) -> String {
    record(agent, name)["container_id"]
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
    let mut events = broker.events();
    let mut agent = agent(&broker, "trace", &[]).await;
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    assert!(
        hello.packages.iter().any(|p| p == "gspawn-openarena:1"),
        "{hello:?}"
    );

    let name = spawn(&broker, &agent, "k-used").await;
    let ready = wait_for_state(&mut events, &name, ServerState::Ready, READY_WITHIN).await;
    // The console answered on the agent's port with the agent's password.
    assert_eq!(ready.status.port, Some(27960));

    let call = Call::Command {
        name: name.clone(),
        command: "echo hello-gspawn".into(),
    };
    let ReplyBody::Command { output } = result(request(&broker, &agent, call).await) else {
        panic!("expected a command reply");
    };
    assert!(output.contains("hello-gspawn"), "{output}");

    let call = Call::Status { name: name.clone() };
    let ReplyBody::Status(status) = result(request(&broker, &agent, call).await) else {
        panic!("expected a status reply");
    };
    assert_eq!(status.map.as_deref(), Some("oa_dm1"));
    assert_eq!(status.name.as_deref(), Some("gspawn test"));

    let again = spawn(&broker, &agent, "k-used").await;
    assert_eq!(again, name);
    let other = spawn_call("k-used", "map oa_dm2\n");
    assert_eq!(
        error_code(request(&broker, &agent, other).await),
        ErrorCode::NameConflict
    );

    let password = record(&agent, &name)["password"]
        .as_str()
        .unwrap()
        .to_owned();
    let container = container_of(&agent, &name);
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

    let config_file = server_dir(&agent, &name).join(CONFIG_PATH);
    assert!(config_file.exists(), "the agent wrote the config file");

    let stop = || Call::Stop { name: name.clone() };
    assert_eq!(
        result(request(&broker, &agent, stop()).await),
        ReplyBody::Stop
    );
    let stopped = wait_for_state(&mut events, &name, ServerState::Stopped, EVENT_WITHIN).await;
    assert_eq!(stopped.status.reason, Some(EndReason::Requested));
    assert!(inspect(&container).await.is_none(), "the container is gone");
    assert!(
        !config_file.exists(),
        "the config file is deleted at the end"
    );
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
async fn a_spec_names_its_server() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();

    let ReplyBody::Spawn { server } =
        result(request(&broker, &agent, spawn_call("it-spec", CONFIG)).await)
    else {
        panic!("expected a spawn reply");
    };
    assert_eq!(server.spec.name, "it-spec");
    assert_eq!(server.spec.package, "gspawn-openarena:1");
    assert!(
        matches!(
            server.status.state,
            ServerState::Fetching | ServerState::Starting | ServerState::Ready
        ),
        "{server:?}"
    );
    let ready = wait_for_state(&mut events, "it-spec", ServerState::Ready, READY_WITHIN).await;

    // The same spawn again answers the server as it is now.
    let ReplyBody::Spawn { server: again } =
        result(request(&broker, &agent, spawn_call("it-spec", CONFIG)).await)
    else {
        panic!("expected a spawn reply");
    };
    assert_eq!(again.status.state, ServerState::Ready);
    assert_eq!(again.status.port, ready.status.port);

    let other = spawn_call("it-spec", "map oa_dm2\n");
    assert_eq!(
        error_code(request(&broker, &agent, other).await),
        ErrorCode::NameConflict
    );

    let container = container_of(&agent, "it-spec");
    let found = inspect("gspawn-it-spec")
        .await
        .expect("the container exists");
    assert_eq!(found.id.as_deref(), Some(container.as_str()));

    let call = Call::Command {
        name: "it-spec".into(),
        command: "echo hello".into(),
    };
    let ReplyBody::Command { output } = result(request(&broker, &agent, call).await) else {
        panic!("expected a command reply");
    };
    assert_eq!(output, "hello\n");

    let stop = Call::Stop {
        name: "it-spec".into(),
    };
    assert_eq!(
        result(request(&broker, &agent, stop).await),
        ReplyBody::Stop
    );
    let stopped = wait_for_state(&mut events, "it-spec", ServerState::Stopped, EVENT_WITHIN).await;
    assert_eq!(
        stopped.status.reason,
        Some(gspawn_protocol::EndReason::Requested)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_container_is_reported_as_crashed() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();
    let name = spawn(&broker, &agent, "k-killed").await;
    wait_for_state(&mut events, &name, ServerState::Ready, READY_WITHIN).await;

    let container = container_of(&agent, &name);
    docker()
        .kill_container(&container, None::<KillContainerOptions>)
        .await
        .unwrap();
    let crashed = wait_for_state(&mut events, &name, ServerState::Crashed, EVENT_WITHIN).await;
    assert_eq!(crashed.status.exit_code, Some(137));
    let log_tail = crashed.status.log_tail.unwrap_or_default();
    assert!(!log_tail.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_survives_an_agent_restart() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-restart").await;
    let container = container_of(&agent, &name);

    agent.terminate().await;
    assert!(running(&container).await, "the container still runs");
    let mut events = broker.events();
    agent.restart(&broker).await;
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    let listed = hello.servers.iter().find(|s| s.spec.name == name);
    assert_eq!(
        listed.map(|s| &s.status.state),
        Some(&ServerState::Ready),
        "{hello:?}"
    );

    let call = Call::Command {
        name: name.clone(),
        command: "echo still-here".into(),
    };
    let ReplyBody::Command { output } = result(request(&broker, &agent, call).await) else {
        panic!("expected a command reply");
    };
    assert!(output.contains("still-here"), "{output}");
    let stop = Call::Stop { name };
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
    let name = spawn_ready(&broker, &agent, "k-link").await;

    let mut events = broker.events();
    broker.disconnect(agent.agent_id());
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    let listed = hello.servers.iter().find(|s| s.spec.name == name);
    assert_eq!(
        listed.map(|s| &s.status.state),
        Some(&ServerState::Ready),
        "{hello:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_container_without_its_record_is_listed_as_unmanaged() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-unmanaged").await;
    let container = container_of(&agent, &name);

    agent.terminate().await;
    std::fs::remove_file(agent.state_dir().join(format!("meta/{name}.json"))).unwrap();
    let mut events = broker.events();
    agent.restart(&broker).await;
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    let listed = hello
        .servers
        .iter()
        .find(|s| s.status.container_id.as_deref() == Some(container.as_str()))
        .unwrap_or_else(|| panic!("the container is listed: {hello:?}"));
    assert_eq!(listed.status.state, ServerState::Unmanaged);
    let unmanaged_id = listed.spec.name.clone();

    let call = Call::Command {
        name: unmanaged_id.clone(),
        command: "echo nobody".into(),
    };
    assert_eq!(
        error_code(request(&broker, &agent, call).await),
        ErrorCode::NotReady
    );
    let stop = Call::Stop { name: unmanaged_id };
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
    let name = spawn(&broker, &agent, "k-no-docker").await;
    let failed = wait_for_state(&mut events, &name, ServerState::Failed, EVENT_WITHIN).await;
    assert_eq!(
        failed.status.reason,
        Some(gspawn_protocol::EndReason::ImagePullFailed)
    );
    assert!(failed.status.message.is_some_and(|m| !m.is_empty()));
    let ReplyBody::List { servers } = result(request(&broker, &agent, Call::List).await) else {
        panic!("expected a list reply");
    };
    assert!(servers.iter().any(|s| s.spec.name == name));
}

#[tokio::test]
async fn a_package_the_box_lacks_is_pulled() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();
    let Call::Spawn { spec: mut absent } = spawn_call("k-absent", CONFIG) else {
        unreachable!()
    };
    absent.package = "gspawn-absent:0".into();
    let name = match request(&broker, &agent, Call::Spawn { spec: absent }).await {
        Outcome::Result(ReplyBody::Spawn { server }) => server.spec.name,
        other => panic!("expected a spawn reply, got {other:?}"),
    };
    let failed = wait_for_state(&mut events, &name, ServerState::Failed, EVENT_WITHIN).await;
    assert_eq!(
        failed.status.reason,
        Some(gspawn_protocol::EndReason::ImagePullFailed)
    );
    // Docker's answer to the lookup is "No such image". The message is the pull's failure.
    let message = failed.status.message.unwrap();
    assert!(!message.contains("No such image"), "{message}");
}

/// The value the engine reports for the cvar `dedicated`.
async fn dedicated_of(broker: &DevBroker, agent: &AgentProcess, name: &str) -> String {
    let call = Call::Command {
        name: name.into(),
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
    let Call::Spawn { spec: mut spawn } = spawn_call("k-setting", &format!("{no_masters}{CONFIG}"))
    else {
        unreachable!();
    };
    spawn.settings.insert("dedicated".into(), "2".into());
    let ReplyBody::Spawn { server } =
        result(request(&broker, &agent, Call::Spawn { spec: spawn }).await)
    else {
        panic!("expected a spawn reply");
    };
    let set = server.spec.name;
    wait_for_state(&mut events, &set, ServerState::Ready, READY_WITHIN).await;
    let output = dedicated_of(&broker, &agent, &set).await;
    assert!(output.contains("\"dedicated\" is:\"2"), "{output}");

    // A spawn that leaves the setting out gets the definition's default.
    let default = spawn_ready(&broker, &agent, "k-default").await;
    let output = dedicated_of(&broker, &agent, &default).await;
    assert!(output.contains("\"dedicated\" is:\"1"), "{output}");

    let Call::Spawn { spec: mut refused } = spawn_call("k-refused", CONFIG) else {
        unreachable!();
    };
    refused.settings.insert("dedicated".into(), "3".into());
    let ReplyBody::Spawn { server } =
        result(request(&broker, &agent, Call::Spawn { spec: refused }).await)
    else {
        panic!("expected a spawn reply");
    };
    let refused = server.spec.name;
    let failed = wait_for_state(&mut events, &refused, ServerState::Failed, EVENT_WITHIN).await;
    assert_eq!(
        failed.status.reason,
        Some(gspawn_protocol::EndReason::SettingNotAllowed)
    );
}

const IMAGE: &str = "ghcr.io/no42-org/gspawn-openarena:1";

/// Puts the image tag back on drop, also when the test fails.
struct TagRestorer {
    image_id: String,
}

impl Drop for TagRestorer {
    fn drop(&mut self) {
        let image_id = self.image_id.clone();
        let _ = run_apart(async move {
            let (repo, tag) = IMAGE.rsplit_once(':').unwrap();
            let options = TagImageOptionsBuilder::new().repo(repo).tag(tag).build();
            let _ = docker().tag_image(&image_id, Some(options)).await;
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_is_found_again_without_its_image_tag() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-untagged").await;
    agent.terminate().await;

    // -f, because Docker refuses to untag an image a running container uses.
    // --no-prune keeps the image itself. Only the tag goes.
    let image_id = docker()
        .inspect_image(IMAGE, None::<InspectImageOptions>)
        .await
        .unwrap()
        .id
        .expect("the image has an ID");
    let _restore = TagRestorer { image_id };
    let untag = RemoveImageOptionsBuilder::new()
        .force(true)
        .noprune(true)
        .build();
    docker()
        .remove_image(IMAGE, Some(untag), None)
        .await
        .unwrap();

    let mut events = broker.events();
    agent.restart(&broker).await;
    let hello = next_hello(&mut events, EVENT_WITHIN).await;
    let listed = hello.servers.iter().find(|s| s.spec.name == name);
    assert_eq!(
        listed.map(|s| &s.status.state),
        Some(&ServerState::Ready),
        "{hello:?}"
    );
    // The image has no tag left, so it names no package.
    assert!(
        !hello.packages.iter().any(|p| p == "gspawn-openarena:1"),
        "{hello:?}"
    );
    let call = Call::Command {
        name: name.clone(),
        command: "echo untagged".into(),
    };
    let ReplyBody::Command { output } = result(request(&broker, &agent, call).await) else {
        panic!("expected a command reply");
    };
    assert!(output.contains("untagged"), "{output}");
    let stop = Call::Stop { name };
    assert_eq!(
        result(request(&broker, &agent, stop).await),
        ReplyBody::Stop
    );
}

/// Stops a server and waits until the agent reports it `stopped`.
async fn stop(broker: &DevBroker, agent: &AgentProcess, name: &str) {
    let mut events = broker.events();
    let call = Call::Stop { name: name.into() };
    assert_eq!(result(request(broker, agent, call).await), ReplyBody::Stop);
    wait_for_state(&mut events, name, ServerState::Stopped, EVENT_WITHIN).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_server_keeps_its_log() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-log").await;
    stop(&broker, &agent, &name).await;

    let call = Call::Logs {
        name: name.clone(),
        lines: None,
    };
    let ReplyBody::Logs { lines } = result(request(&broker, &agent, call).await) else {
        panic!("expected a logs reply");
    };
    assert!(!lines.is_empty(), "the saved log has lines");
    assert!(log_file(&agent, &name).exists(), "the server log is kept");
    assert!(inspect(&format!("gspawn-{name}")).await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_purged_server_is_gone() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-purged").await;
    let container = container_of(&agent, &name);
    stop(&broker, &agent, &name).await;

    let call = Call::Purge { name: name.clone() };
    assert_eq!(
        result(request(&broker, &agent, call).await),
        ReplyBody::Purge
    );
    let ReplyBody::List { servers } = result(request(&broker, &agent, Call::List).await) else {
        panic!("expected a list reply");
    };
    assert!(!servers.iter().any(|s| s.spec.name == name), "{servers:?}");
    let record_file = agent.state_dir().join(format!("meta/{name}.json"));
    for gone in [
        record_file,
        server_dir(&agent, &name),
        log_file(&agent, &name),
    ] {
        assert!(!gone.exists(), "{} is deleted", gone.display());
    }
    assert!(
        inspect(&container).await.is_none(),
        "Docker has no container of the server"
    );
    let call = Call::Artifacts { name: name.clone() };
    assert_eq!(
        error_code(request(&broker, &agent, call).await),
        ErrorCode::UnknownServer
    );

    // The name is free again, also for another config.
    let mut events = broker.events();
    let other = spawn_call(&name, &CONFIG.replace("gspawn test", "gspawn again"));
    let ReplyBody::Spawn { server } = result(request(&broker, &agent, other).await) else {
        panic!("expected a spawn reply");
    };
    assert_eq!(server.spec.name, name);
    wait_for_state(&mut events, &name, ServerState::Ready, READY_WITHIN).await;
}

/// `gspawn down --yes` for the config file `config` and the state directory `state`.
fn down(config: &Path, state: &Path) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_gspawn"))
        .args(["down", "--yes", "--config"])
        .arg(config)
        .arg("--state-dir")
        .arg(state)
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn down_takes_the_box_out_of_service() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-down").await;
    let container = container_of(&agent, &name);
    let (config, state) = (agent.config_path(), agent.state_dir().to_owned());
    let named = format!(
        "an agent still runs as process {}, stop it first",
        agent.pid()
    );
    // With the agent's own state directory the status file names it. With another one,
    // where no status file is, the process list does.
    let elsewhere = tempfile::tempdir().unwrap();
    for state in [state.as_path(), elsewhere.path()] {
        let refused = down(&config, state);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(&named), "{stderr}");
        assert!(config.exists());
        assert!(running(&container).await, "the container still runs");
    }

    agent.terminate().await;
    let cleaned = down(&config, &state);
    let stdout = String::from_utf8_lossy(&cleaned.stdout);
    let stderr = String::from_utf8_lossy(&cleaned.stderr);
    assert_eq!(cleaned.status.code(), Some(0), "{stdout}{stderr}");
    assert!(stdout.ends_with("the box is clean\n"), "{stdout}");
    let filters = HashMap::from([("label", vec![LABEL_AGENT.to_string()])]);
    let options = ListContainersOptionsBuilder::new()
        .all(true)
        .filters(&filters)
        .build();
    let left = docker().list_containers(Some(options)).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert!(std::fs::read_dir(&state).unwrap().next().is_none());
    assert!(!config.exists());

    let again = down(&config, &state);
    assert_eq!(again.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&again.stdout), "nothing to clean\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_ends_at_its_lifetime() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();
    let Call::Spawn { spec: mut short } = spawn_call("k-lifetime", CONFIG) else {
        unreachable!();
    };
    short.max_lifetime_secs = Some(60);
    let ReplyBody::Spawn { server } =
        result(request(&broker, &agent, Call::Spawn { spec: short }).await)
    else {
        panic!("expected a spawn reply");
    };
    let name = server.spec.name;
    let within = Duration::from_secs(120);
    let stopped = wait_for_state(&mut events, &name, ServerState::Stopped, within).await;
    assert_eq!(stopped.status.reason, Some(EndReason::Lifetime));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_named_port_goes_to_one_server_only() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let mut events = broker.events();
    for (name, state) in [
        ("k-port-1", ServerState::Ready),
        ("k-port-2", ServerState::Failed),
    ] {
        let Call::Spawn { mut spec } = spawn_call(name, CONFIG) else {
            unreachable!();
        };
        spec.port = Some(27975);
        spec.max_lifetime_secs = Some(0);
        result(request(&broker, &agent, Call::Spawn { spec }).await);
        let failed = state == ServerState::Failed;
        let server = wait_for_state(&mut events, name, state, READY_WITHIN).await;
        assert_eq!(server.spec.max_lifetime_secs, Some(0));
        assert_eq!(server.status.port, (!failed).then_some(27975));
        let reason = failed.then_some(EndReason::PortTaken);
        assert_eq!(server.status.reason, reason);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exited_container_without_a_record_is_removed() {
    let broker = start_broker().await;
    let mut agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-stray").await;
    let container = container_of(&agent, &name);

    agent.terminate().await;
    std::fs::remove_file(agent.state_dir().join(format!("meta/{name}.json"))).unwrap();
    docker()
        .kill_container(&container, None::<KillContainerOptions>)
        .await
        .unwrap();
    // The kill returns once the signal is sent, so the exit can come a moment later.
    let exited = tokio::time::timeout(EVENT_WITHIN, async {
        while running(&container).await {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;
    assert!(exited.is_ok(), "the killed container has exited and stays");
    agent.restart(&broker).await;
    // The agent removes it as it starts, which `restart` does not wait for.
    let removed = tokio::time::timeout(EVENT_WITHIN, async {
        while inspect(&container).await.is_some() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;
    assert!(removed.is_ok(), "the agent removed the stray container");
}

/// The `artifacts` listing of a server.
async fn artifacts(broker: &DevBroker, agent: &AgentProcess, name: &str) -> Vec<Artifact> {
    let call = Call::Artifacts { name: name.into() };
    match result(request(broker, agent, call).await) {
        ReplyBody::Artifacts { artifacts, more } => {
            assert!(!more);
            artifacts
        }
        other => panic!("expected an artifacts reply, got {other:?}"),
    }
}

/// An upload of `artifact` of the server `name` to the broker.
fn upload_call(broker: &DevBroker, name: &str, artifact: &str) -> Call {
    Call::Upload {
        name: name.into(),
        artifact: artifact.into(),
        url: broker.upload_url(name, artifact).unwrap(),
    }
}

/// What the agent reported as sent and what the broker received, for one upload:
/// the SHA-256 of `upload_done`, and the SHA-256 and the path of `Uploaded`.
async fn uploaded(
    events: &mut Receiver<BrokerEvent>,
    name: &str,
    artifact: &str,
) -> (String, (String, PathBuf)) {
    let (mut reported, mut received) = (None, None);
    let both = tokio::time::timeout(EVENT_WITHIN, async {
        while reported.is_none() || received.is_none() {
            match events.recv().await.unwrap() {
                BrokerEvent::Agent {
                    event:
                        Event::UploadDone {
                            name: n,
                            artifact: a,
                            outcome,
                        },
                    ..
                } if n == name && a == artifact => match outcome {
                    UploadOutcome::Sent { sha256, .. } => reported = Some(sha256),
                    UploadOutcome::Failed { error } => panic!("{artifact}: {error}"),
                },
                BrokerEvent::Uploaded {
                    server,
                    artifact: a,
                    sha256,
                    path,
                    ..
                } if server == name && a == artifact => received = Some((sha256, path)),
                _ => {}
            }
        }
    });
    both.await
        .unwrap_or_else(|_| panic!("no upload of {artifact} in time"));
    (reported.unwrap(), received.unwrap())
}

fn sha256_of(path: &std::path::Path) -> String {
    let bytes = std::fs::read(path).unwrap();
    ring::digest::digest(&ring::digest::SHA256, &bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_artifacts_of_a_stopped_server_are_listed_and_uploaded() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-artifacts").await;
    stop(&broker, &agent, &name).await;

    let listed = artifacts(&broker, &agent, &name).await;
    let names: Vec<&str> = listed.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["baseoa/games.log", "server.log"]);
    for artifact in &listed {
        let mut events = broker.events();
        let call = upload_call(&broker, &name, &artifact.name);
        assert_eq!(
            result(request(&broker, &agent, call).await),
            ReplyBody::Upload
        );
        let (reported, (received, path)) = uploaded(&mut events, &name, &artifact.name).await;
        assert_eq!(reported, artifact.sha256, "{}", artifact.name);
        assert_eq!(received, artifact.sha256, "{}", artifact.name);
        assert_eq!(sha256_of(&path), artifact.sha256, "{}", artifact.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_request_of_a_running_server_is_refused() {
    let broker = start_broker().await;
    let agent = agent(&broker, "info", &[]).await;
    let name = spawn_ready(&broker, &agent, "k-running").await;

    let call = Call::Artifacts { name: name.clone() };
    assert_eq!(
        error_code(request(&broker, &agent, call).await),
        ErrorCode::NotReady
    );
    let call = upload_call(&broker, &name, "server.log");
    assert_eq!(
        error_code(request(&broker, &agent, call).await),
        ErrorCode::NotReady
    );

    stop(&broker, &agent, &name).await;
    let call = upload_call(&broker, &name, CONFIG_PATH);
    assert_eq!(
        error_code(request(&broker, &agent, call).await),
        ErrorCode::UnknownArtifact
    );
}

/// `registry:3`, version 3.1.5.
const REGISTRY_IMAGE: &str =
    "registry@sha256:5632e29d4a6e320ed59c1a137df0eb5180f5902d27f737f7ff0e337b5c4efa04";
const REGISTRY_CONTAINER: &str = "gspawn-test-registry";
/// The registry runs on the host network, so this is the same place for the test and for
/// the Docker daemon, also inside a Docker VM. Docker pulls from `localhost` over plain HTTP.
const REGISTRY_HOST: &str = "localhost:5099";
const REGISTRY_PREFIX: &str = "localhost:5099/gspawn-test";
/// The OpenArena package as the test registry holds it.
const PUSHED: &str = "localhost:5099/gspawn-test/gspawn-openarena:1";
/// The user and password in `tests/registry/htpasswd`. They guard nothing: the registry
/// lives for one test and holds a public image.
const REGISTRY_USER: &str = "gspawn-test";
const REGISTRY_PASSWORD: &str = "gspawn-test-password";

/// A registry on `localhost:5099` that needs the test login and holds `IMAGE` as `PUSHED`.
/// The box itself keeps no `PUSHED` tag, so a spawn of it pulls.
/// When dropped, also when the test fails, the tag and the registry are removed.
struct TestRegistry;

impl TestRegistry {
    async fn start() -> TestRegistry {
        let docker = docker();
        remove_registry().await;
        if docker
            .inspect_image(REGISTRY_IMAGE, None::<InspectImageOptions>)
            .await
            .is_err()
        {
            let pull = CreateImageOptionsBuilder::new()
                .from_image(REGISTRY_IMAGE)
                .build();
            docker
                .create_image(Some(pull), None, None)
                .try_for_each(|_| async { Ok(()) })
                .await
                .unwrap();
        }
        // An absolute host path, which `make integration-linux` keeps the same inside.
        let htpasswd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/registry/htpasswd");
        let body = ContainerCreateBody {
            image: Some(REGISTRY_IMAGE.into()),
            env: Some(vec![
                "REGISTRY_HTTP_ADDR=127.0.0.1:5099".into(),
                "REGISTRY_AUTH=htpasswd".into(),
                "REGISTRY_AUTH_HTPASSWD_REALM=gspawn-test".into(),
                "REGISTRY_AUTH_HTPASSWD_PATH=/auth/htpasswd".into(),
            ]),
            host_config: Some(HostConfig {
                network_mode: Some("host".into()),
                binds: Some(vec![format!("{htpasswd}:/auth/htpasswd:ro")]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let named = CreateContainerOptionsBuilder::new()
            .name(REGISTRY_CONTAINER)
            .build();
        docker.create_container(Some(named), body).await.unwrap();
        let registry = TestRegistry;
        docker
            .start_container(REGISTRY_CONTAINER, None::<StartContainerOptions>)
            .await
            .unwrap();
        wait_for_login_prompt().await;

        let (repo, tag) = PUSHED.rsplit_once(':').unwrap();
        let options = TagImageOptionsBuilder::new().repo(repo).tag(tag).build();
        docker.tag_image(IMAGE, Some(options)).await.unwrap();
        let credentials = DockerCredentials {
            username: Some(REGISTRY_USER.into()),
            password: Some(REGISTRY_PASSWORD.into()),
            serveraddress: Some(REGISTRY_HOST.into()),
            ..Default::default()
        };
        let push = PushImageOptionsBuilder::new().tag(tag).build();
        docker
            .push_image(repo, Some(push), Some(credentials))
            .try_for_each(|_| async { Ok(()) })
            .await
            .unwrap();
        untag_pushed().await;
        registry
    }
}

impl Drop for TestRegistry {
    fn drop(&mut self) {
        // Apart, so a failed untag cannot leave the registry running.
        let _ = run_apart(remove_registry());
        let _ = run_apart(untag_pushed());
    }
}

/// Waits until the registry answers and asks for a login.
async fn wait_for_login_prompt() {
    let client = Trust::new(None)
        .unwrap()
        .http_client_builder()
        .build()
        .unwrap();
    let asked = tokio::time::timeout(EVENT_WITHIN, async {
        loop {
            let answer = client.get("http://127.0.0.1:5099/v2/").send().await;
            if answer.is_ok_and(|a| a.status() == reqwest::StatusCode::UNAUTHORIZED) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    assert!(asked.await.is_ok(), "the registry asks for a login in time");
}

/// Removes the tag `PUSHED` from the box, if it is there. The image keeps its other tags.
async fn untag_pushed() {
    let untag = RemoveImageOptionsBuilder::new()
        .force(true)
        .noprune(true)
        .build();
    match docker().remove_image(PUSHED, Some(untag), None).await {
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        })
        | Ok(_) => {}
        Err(e) => panic!("cannot untag {PUSHED}: {e}"),
    }
}

/// Removes the registry container and its volume of pushed images, if it is there.
async fn remove_registry() {
    let force = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    match docker()
        .remove_container(REGISTRY_CONTAINER, Some(force))
        .await
    {
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        })
        | Ok(()) => {}
        Err(e) => panic!("cannot remove {REGISTRY_CONTAINER}: {e}"),
    }
}

/// A broker that sends the test user's login for the test registry, with `password`.
async fn broker_with_password(password: &str) -> common::TestBroker {
    start_broker_with(DevBrokerOptions {
        registry_logins: vec![RegistryLogin {
            registry: REGISTRY_HOST.into(),
            username: REGISTRY_USER.into(),
            password: password.into(),
        }],
        ..Default::default()
    })
    .await
}

/// An agent with `GSPAWN_LOG=<log>` that trusts only the test registry.
async fn registry_agent(broker: &DevBroker, log: &str) -> TestAgent {
    TestAgent {
        process: Some(AgentProcess::start_trusting(broker, log, &[], REGISTRY_PREFIX).await),
    }
}

/// Spawns the server `name` of the package in the test registry, so the agent must pull it,
/// and waits until the server is in `state`.
async fn spawn_pulled(
    broker: &DevBroker,
    agent: &AgentProcess,
    name: &str,
    state: ServerState,
) -> Server {
    untag_pushed().await;
    let mut events = broker.events();
    let name = spawn(broker, agent, name).await;
    wait_for_state(&mut events, &name, state, READY_WITHIN).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_is_pulled_from_a_registry_with_a_login() {
    let _registry = TestRegistry::start().await;

    let broker = start_broker().await;
    let agent = registry_agent(&broker, "debug").await;
    let anonymous = spawn_pulled(&broker, &agent, "r-anon", ServerState::Failed).await;
    assert_eq!(anonymous.status.reason, Some(EndReason::ImagePullFailed));

    let wrong = "marker-wrong-password";
    let broker = broker_with_password(wrong).await;
    let mut agent = registry_agent(&broker, "debug").await;
    let refused = spawn_pulled(&broker, &agent, "r-wrong", ServerState::Failed).await;
    assert_eq!(refused.status.reason, Some(EndReason::ImagePullFailed));
    let message = refused.status.message.unwrap_or_default();
    assert!(!message.contains(wrong), "{message}");
    let stderr = agent.terminate().await;
    assert!(!stderr.contains(wrong), "the password is in the log");

    let broker = broker_with_password(REGISTRY_PASSWORD).await;
    // The most verbose log, so a library that traces the welcome or the pull would show it.
    let mut agent = registry_agent(&broker, "trace").await;
    spawn_pulled(&broker, &agent, "r-login", ServerState::Ready).await;
    let stderr = agent.terminate().await;
    assert!(
        !stderr.contains(REGISTRY_PASSWORD),
        "the password is in the log"
    );
    assert!(
        !stderr.to_ascii_lowercase().contains("x-registry-auth"),
        "the login header is in the log"
    );
    // `REGISTRY_PASSWORD` in base64, at each of the three places it can start in a group
    // of three bytes. Docker's login header holds it somewhere inside a JSON text. Each
    // marker is the part that the bytes around the password do not change.
    for marker in [
        "Z3NwYXduLXRlc3QtcGFzc3dv",
        "cGF3bi10ZXN0LXBhc3N3b3Jk",
        "c3Bhd24tdGVzdC1wYXNzd29y",
    ] {
        assert!(
            !stderr.contains(marker),
            "the password is in the log in base64"
        );
    }
    let record = std::fs::read_to_string(agent.state_dir().join("meta/r-login.json")).unwrap();
    assert!(
        !record.contains(REGISTRY_PASSWORD),
        "the password is in the record"
    );
}
