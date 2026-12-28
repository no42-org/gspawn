/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Helpers shared by the test files. Each file uses a part of them.
#![allow(dead_code)]

use std::io::Read;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;

use gspawn::agent::Agent;
use gspawn::config::AgentConfig;
use gspawn::console::Rcon;
use gspawn::containers::{ContainerError, ContainerSpec, Containers, Image, Labelled};
use gspawn::host::HostFacts;
use gspawn::link;
use gspawn::packages::Registries;
use gspawn::servers::{Servers, ServersOptions};
use gspawn::store::Store;
use gspawn::tls::Trust;
use gspawn::up::{UpOptions, up};
use gspawn::uploads::Uploads;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};
use gspawn_protocol::{Call, Event, Hello, RegistryLogin, Server, ServerState};
use rustix::process::{Pid, Signal, kill_process};
use tempfile::TempDir;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;

/// How long an agent process has to connect to the broker.
const CONNECT_WITHIN: Duration = Duration::from_secs(30);

/// A dev broker on a free port of 127.0.0.1, with token `t0ken`.
/// A request waits up to 60 seconds, longer than the slowest stop.
/// It writes uploads into a temporary directory that lives as long as it does.
pub async fn start_broker() -> TestBroker {
    start_broker_with(DevBrokerOptions::default()).await
}

/// `start_broker`, with everything but the request timeout and the uploads taken from
/// `options`.
pub async fn start_broker_with(options: DevBrokerOptions) -> TestBroker {
    let uploads = tempfile::tempdir().unwrap();
    let broker = DevBroker::start(DevBrokerOptions {
        request_timeout: Duration::from_secs(60),
        uploads: Some(uploads.path().to_owned()),
        ..options
    })
    .await
    .unwrap();
    TestBroker {
        broker,
        _uploads: uploads,
    }
}

/// A dev broker and the directory of its uploads. Derefs to the broker.
pub struct TestBroker {
    broker: DevBroker,
    _uploads: TempDir,
}

impl Deref for TestBroker {
    type Target = DevBroker;

    fn deref(&self) -> &DevBroker {
        &self.broker
    }
}

/// The environment of an agent process that must not reach a Docker daemon,
/// even when the host runs one.
pub const NO_DOCKER: [(&str, &str); 1] = [("DOCKER_HOST", "unix:///nonexistent.sock")];

/// A container runtime with no containers that cannot pull an image.
/// Keeps in-process agents away from the host's Docker daemon.
pub struct NoDocker;

impl Containers for NoDocker {
    async fn image(&self, _name: &str) -> Result<Option<Image>, ContainerError> {
        Err(ContainerError::Failed("no Docker in this test".into()))
    }
    async fn pull(
        &self,
        _name: &str,
        _login: Option<&RegistryLogin>,
    ) -> Result<(), ContainerError> {
        Err(ContainerError::Failed("no Docker in this test".into()))
    }
    async fn packaged(&self) -> Result<Vec<(String, String)>, ContainerError> {
        Ok(Vec::new())
    }
    async fn start(&self, _spec: &ContainerSpec) -> Result<String, ContainerError> {
        Err(ContainerError::Failed("no Docker in this test".into()))
    }
    async fn wait(&self, _container_id: &str) -> Result<i64, ContainerError> {
        Err(ContainerError::NotFound)
    }
    async fn kill(&self, _container_id: &str) -> Result<(), ContainerError> {
        Ok(())
    }
    async fn log_tail(
        &self,
        _container_id: &str,
        _lines: usize,
    ) -> Result<Vec<String>, ContainerError> {
        Err(ContainerError::NotFound)
    }
    async fn save_log(&self, _container_id: &str, _to: &Path) -> Result<(), ContainerError> {
        Err(ContainerError::NotFound)
    }
    async fn remove(&self, _container_id: &str) -> Result<(), ContainerError> {
        Ok(())
    }
    async fn list(&self, _agent_id: &str) -> Result<Vec<Labelled>, ContainerError> {
        Ok(Vec::new())
    }
    async fn of_any_agent(&self) -> Result<Vec<Labelled>, ContainerError> {
        Ok(Vec::new())
    }
}

/// An in-process agent for `config`, with no trusted registry, no Docker and its state in
/// the returned directory.
pub async fn agent(config: &AgentConfig) -> (Agent<NoDocker, Rcon>, TempDir) {
    let state = tempfile::tempdir().unwrap();
    let options = ServersOptions {
        agent_id: config.agent_id.clone(),
        max_servers: 1,
        address: "127.0.0.1".into(),
        keep_ended: Duration::from_secs(4 * 60 * 60),
        uploads: Uploads::new(&Trust::new(None).unwrap()),
    };
    let servers = Servers::open(
        options,
        Registries::new(Vec::new()).unwrap(),
        Store::open(state.path()).unwrap(),
        NoDocker,
        Rcon,
    )
    .await;
    (Agent::new(config, HostFacts::detect(), servers), state)
}

/// Runs the link of an in-process `agent` for `config` until the task is aborted.
pub fn spawn_link(config: AgentConfig) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (agent, _state) = agent(&config).await;
        let trust = Trust::new(config.ca_cert.as_deref()).unwrap();
        link::run(&config, &trust, std::sync::Arc::new(agent)).await;
    })
}

/// The hello of the next agent that connects, at most `within` from now.
pub async fn next_hello(events: &mut Receiver<BrokerEvent>, within: Duration) -> Hello {
    let hello = tokio::time::timeout(within, async {
        loop {
            if let BrokerEvent::Connected { hello } = recv(events).await {
                return hello;
            }
        }
    });
    hello.await.expect("an agent connects in time")
}

/// Waits for the next `server_state` of this server with this state, at most `within`.
/// Panics when the server ends in another state first.
pub async fn wait_for_state(
    events: &mut Receiver<BrokerEvent>,
    name: &str,
    state: ServerState,
    within: Duration,
) -> Server {
    let found = tokio::time::timeout(within, async {
        loop {
            let BrokerEvent::Agent {
                event: Event::ServerState { server },
                ..
            } = recv(events).await
            else {
                continue;
            };
            if server.spec.name != name {
                continue;
            }
            if server.status.state == state {
                return server;
            }
            let ended = matches!(
                server.status.state,
                ServerState::Stopped | ServerState::Crashed | ServerState::Failed
            );
            assert!(!ended, "waited for {state:?}, the server ended: {server:?}");
        }
    });
    match found.await {
        Ok(server) => server,
        Err(_) => panic!("no {state:?} of {name} within {within:?}"),
    }
}

/// The next broker event. Skips over events the receiver fell behind on.
async fn recv(events: &mut Receiver<BrokerEvent>) -> BrokerEvent {
    loop {
        match events.recv().await {
            Ok(event) => return event,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => panic!("the broker is gone"),
        }
    }
}

/// The registry prefix an agent process trusts unless its test names another.
const TRUSTED_PREFIX: &str = "ghcr.io/no42-org";

/// An enrolled `gspawn run` process with its own config and state, trusting
/// one registry prefix.
/// Killed when dropped.
pub struct AgentProcess {
    /// Holds the config file and the state directory.
    dir: TempDir,
    state_dir: PathBuf,
    agent_id: String,
    log: String,
    /// The `--registry` prefix.
    registry: String,
    env: Vec<(String, String)>,
    child: Option<Child>,
    /// Drains stderr on its own thread, so a chatty log never blocks the agent on a full pipe.
    stderr: Option<JoinHandle<String>>,
}

impl AgentProcess {
    /// Enrolls with `broker` and starts `gspawn run` with `GSPAWN_LOG=<log>`, trusting
    /// `ghcr.io/no42-org`.
    /// Returns once the agent is connected and answers requests.
    /// The state directory is below `GSPAWN_TEST_STATE_ROOT` when that is set,
    /// else in a temporary directory.
    pub async fn start(broker: &DevBroker, log: &str) -> AgentProcess {
        AgentProcess::start_with_env(broker, log, &[]).await
    }

    /// `start`, with these variables added to the agent's environment.
    pub async fn start_with_env(
        broker: &DevBroker,
        log: &str,
        env: &[(&str, &str)],
    ) -> AgentProcess {
        AgentProcess::start_trusting(broker, log, env, TRUSTED_PREFIX).await
    }

    /// `start_with_env`, trusting the registry prefix `registry` in place of
    /// `ghcr.io/no42-org`.
    pub async fn start_trusting(
        broker: &DevBroker,
        log: &str,
        env: &[(&str, &str)],
        registry: &str,
    ) -> AgentProcess {
        let dir = match std::env::var_os("GSPAWN_TEST_STATE_ROOT") {
            Some(root) => {
                std::fs::create_dir_all(&root).unwrap();
                tempfile::tempdir_in(root).unwrap()
            }
            None => tempfile::tempdir().unwrap(),
        };
        let options = UpOptions {
            broker: format!("http://{}", broker.addr()),
            token: Some("t0ken".into()),
            ca_cert: None,
            insecure: true,
            max_servers: None,
            registries: vec![],
            advertise_addr: None,
            keep_ended_hours: None,
            config: dir.path().join("agent.toml"),
            state_dir: dir.path().join("state"),
        };
        let config = up(&options, |_| panic!("a token needs no link"))
            .await
            .unwrap()
            .config;
        let mut agent = AgentProcess {
            state_dir: dir.path().join("state"),
            dir,
            agent_id: config.agent_id,
            log: log.into(),
            registry: registry.into(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            child: None,
            stderr: None,
        };
        agent.restart(broker).await;
        agent
    }

    /// Sends SIGTERM and waits for the agent to exit, which it must with status 0.
    /// Returns everything the agent wrote to stderr.
    pub async fn terminate(&mut self) -> String {
        let mut child = self.child.take().expect("the agent runs");
        let stderr = self.stderr.take().unwrap();
        kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
        let (status, stderr) =
            tokio::task::spawn_blocking(move || (child.wait().unwrap(), stderr.join().unwrap()))
                .await
                .unwrap();
        assert!(status.success(), "the agent exited with {status}: {stderr}");
        stderr
    }

    /// Starts the same agent again on the same directories, once the last one has ended.
    /// Returns once the agent is connected and answers requests.
    pub async fn restart(&mut self, broker: &DevBroker) {
        assert!(self.child.is_none(), "the agent still runs");
        let mut events = broker.events();
        let mut child = Command::new(env!("CARGO_BIN_EXE_gspawn"))
            .arg("run")
            .arg("--config")
            .arg(self.config_path())
            .arg("--state-dir")
            .arg(&self.state_dir)
            .args(["--registry", &self.registry])
            .env("GSPAWN_LOG", &self.log)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stderr.take().unwrap();
        self.stderr = Some(std::thread::spawn(move || {
            let mut text = String::new();
            pipe.read_to_string(&mut text).unwrap();
            text
        }));
        self.child = Some(child);
        let hello = next_hello(&mut events, CONNECT_WITHIN).await;
        assert_eq!(hello.agent_id, self.agent_id);
        // The broker reports the connection before the agent has read its welcome.
        // An answer proves the agent has, and has logged that it is connected.
        broker.request(&self.agent_id, Call::List).await.unwrap();
    }

    /// The process ID of the running agent.
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("the agent runs").id()
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The config `gspawn up` wrote for this agent.
    pub fn config(&self) -> AgentConfig {
        AgentConfig::load(&self.config_path()).unwrap()
    }

    /// Where `gspawn up` wrote the config of this agent.
    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join("agent.toml")
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
