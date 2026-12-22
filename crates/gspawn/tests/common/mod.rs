/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Helpers shared by the test files. Each file uses a part of them.
#![allow(dead_code)]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::future::BoxFuture;
use gspawn::agent::Agent;
use gspawn::config::AgentConfig;
use gspawn::console::Rcon;
use gspawn::containers::{ContainerError, ContainerSpec, Containers, Image, Labelled};
use gspawn::content::{Body, Cache, FetchFailure, Source};
use gspawn::games::Games;
use gspawn::host::HostFacts;
use gspawn::link;
use gspawn::servers::{Servers, ServersOptions};
use gspawn::store::Store;
use gspawn::tls::Trust;
use gspawn::up::{UpOptions, up};
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};
use gspawn_protocol::{Call, Event, Hello, ServerState, ServerSummary};
use rustix::process::{Pid, Signal, kill_process};
use tempfile::TempDir;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;

/// How long an agent process has to connect to the broker.
const CONNECT_WITHIN: Duration = Duration::from_secs(30);

/// A dev broker on a free port of 127.0.0.1, with token `t0ken`.
/// A request waits up to 60 seconds, longer than the slowest stop.
pub async fn start_broker() -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        request_timeout: Duration::from_secs(60),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// The directory with the game definitions of this repository.
pub fn games_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../games")
}

/// The environment of an agent process that must not reach a Docker daemon,
/// even when the host runs one.
pub const NO_DOCKER: [(&str, &str); 1] = [("DOCKER_HOST", "unix:///nonexistent.sock")];

/// A container runtime with no containers that cannot pull an image.
/// Keeps in-process agents away from the host's Docker daemon.
pub struct NoDocker;

impl Containers for NoDocker {
    async fn ensure_image(&self, _image: &str) -> Result<(), ContainerError> {
        Err(ContainerError::Failed("no Docker in this test".into()))
    }
    async fn image(&self, _name: &str) -> Result<Option<Image>, ContainerError> {
        Err(ContainerError::Failed("no Docker in this test".into()))
    }
    async fn pull(&self, _name: &str) -> Result<(), ContainerError> {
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
    async fn remove(&self, _container_id: &str) -> Result<(), ContainerError> {
        Ok(())
    }
    async fn list(&self, _agent_id: &str) -> Result<Vec<Labelled>, ContainerError> {
        Ok(Vec::new())
    }
}

/// A source of files that has none.
pub struct NoSource;

impl Source for NoSource {
    fn open<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, Result<Box<dyn Body>, FetchFailure>> {
        Box::pin(async { Err(FetchFailure::Download) })
    }
}

/// An in-process agent for `config`, with no games, no Docker and its state in the
/// returned directory.
pub async fn agent(config: &AgentConfig) -> (Agent<NoDocker, Rcon>, TempDir) {
    let state = tempfile::tempdir().unwrap();
    let options = ServersOptions {
        agent_id: config.agent_id.clone(),
        max_servers: 1,
        address: "127.0.0.1".into(),
        keep_ended: Duration::from_secs(4 * 60 * 60),
    };
    let servers = Servers::open(
        options,
        Games::load(&state.path().join("no-games")),
        Store::open(state.path()).unwrap(),
        Cache::open(&state.path().join("cache"), std::sync::Arc::new(NoSource)).unwrap(),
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
    server_id: &str,
    state: ServerState,
    within: Duration,
) -> ServerSummary {
    let found = tokio::time::timeout(within, async {
        loop {
            let BrokerEvent::Agent {
                event: Event::ServerState { server },
                ..
            } = recv(events).await
            else {
                continue;
            };
            if server.server_id != server_id {
                continue;
            }
            if server.state == state {
                return server;
            }
            let ended = matches!(
                server.state,
                ServerState::Stopped | ServerState::Crashed | ServerState::Failed
            );
            assert!(!ended, "waited for {state:?}, the server ended: {server:?}");
        }
    });
    match found.await {
        Ok(server) => server,
        Err(_) => panic!("no {state:?} of {server_id} within {within:?}"),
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

/// An enrolled `gspawn run` process with its own config, state and games directory.
/// Killed when dropped.
pub struct AgentProcess {
    /// Holds the config file and the state directory.
    dir: TempDir,
    state_dir: PathBuf,
    agent_id: String,
    log: String,
    env: Vec<(String, String)>,
    child: Option<Child>,
    /// Drains stderr on its own thread, so a chatty log never blocks the agent on a full pipe.
    stderr: Option<JoinHandle<String>>,
}

impl AgentProcess {
    /// Enrolls with `broker` and starts `gspawn run` with `GSPAWN_LOG=<log>`.
    /// Returns once the agent is connected and answers requests.
    /// The state directory is below `GSPAWN_TEST_STATE_ROOT` when that is set,
    /// else in a temporary directory. The games are those of this repository.
    pub async fn start(broker: &DevBroker, log: &str) -> AgentProcess {
        AgentProcess::start_with_env(broker, log, &[]).await
    }

    /// `start`, with these variables added to the agent's environment.
    pub async fn start_with_env(
        broker: &DevBroker,
        log: &str,
        env: &[(&str, &str)],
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
            token: "t0ken".into(),
            ca_cert: None,
            insecure: true,
            max_servers: None,
            config: dir.path().join("agent.toml"),
        };
        let config = up(&options).await.unwrap();
        let mut agent = AgentProcess {
            state_dir: dir.path().join("state"),
            dir,
            agent_id: config.agent_id,
            log: log.into(),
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
            .arg(self.dir.path().join("agent.toml"))
            .arg("--state-dir")
            .arg(&self.state_dir)
            .arg("--games-dir")
            .arg(games_dir())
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

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The config `gspawn up` wrote for this agent.
    pub fn config(&self) -> AgentConfig {
        AgentConfig::load(&self.dir.path().join("agent.toml")).unwrap()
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
