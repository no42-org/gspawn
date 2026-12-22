/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! In-memory stand-ins for Docker and the game console. Each is cheap to clone,
//! and the clones share one state, so a test keeps one to steer and inspect.

use crate::console::{Console, Consoles};
use crate::containers::{
    ContainerError, ContainerSpec, Containers, Image, LABEL_AGENT, LABEL_SERVER, Labelled,
};
use crate::content::{Body, FetchFailure, Source};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use gspawn_protocol::ServerStatus;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// A game definition for tests, named `arena`, with ports 27960 and 27961.
pub const GAME: &str = r#"
name = "arena"
version = "2"
image = "example/arena:2"
console = "quake3"
ports = { first = 27960, last = 27961 }
user = "1:1"
data_dir = "/data"
config_path = "cfg/server.cfg"
agent_config_mount = "/opt/gspawn.cfg"
ready_command = "echo ready"
quit_command = "quit"
password_line = "pw {password}"
command = ["/bin/arena", "--port", "{port}", "--mode", "{mode}", "--mod", "{mod}"]
content_dir = "/content"
allowed_files = ["base/*.pk3"]

[settings.mode]
default = "ffa"
values = ["ffa", "duel"]

[settings.mod]
default = "base"
free = true
"#;

/// A second game for tests, named `quake`, that requires the file `base/pak0.pk3`.
pub const GAME_WITH_A_REQUIRED_FILE: &str = r#"
name = "quake"
version = "1"
image = "example/quake:1"
console = "quake3"
ports = { first = 27970, last = 27971 }
user = "1:1"
data_dir = "/data"
config_path = "cfg/server.cfg"
agent_config_mount = "/opt/gspawn.cfg"
ready_command = "echo ready"
quit_command = "quit"
password_line = "pw {password}"
command = ["/bin/quake", "--port", "{port}"]
content_dir = "/content"
required_files = [{ path = "base/pak0.pk3", description = "the game data" }]
allowed_files = ["*/*.pk3"]
"#;

/// One call to `FakeContainers`, with its container ID or image.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    EnsureImage(String),
    Image(String),
    Pull(String),
    Packaged,
    Start(String),
    Wait(String),
    Kill(String),
    LogTail(String),
    Remove(String),
    List,
}

/// A copy of the spec of a started container.
#[derive(Debug, Clone)]
pub struct Started {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub user: String,
    pub labels: Vec<(String, String)>,
    /// Host path, container path, read-only.
    pub mounts: Vec<(PathBuf, String, bool)>,
}

impl Started {
    /// Every string the spec holds.
    pub fn strings(&self) -> Vec<String> {
        let mut all = vec![self.name.clone(), self.image.clone(), self.user.clone()];
        all.extend(self.command.iter().cloned());
        all.extend(self.labels.iter().flat_map(|(k, v)| [k.clone(), v.clone()]));
        for (host, container, _) in &self.mounts {
            all.push(host.to_string_lossy().into_owned());
            all.push(container.clone());
        }
        all
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Running,
    Exited(i64),
    Gone,
}

/// The answer to the next call of one kind: success or a failure with this text.
/// While held, the call waits for `release`.
struct Step {
    fails_with: Option<String>,
    held: watch::Sender<bool>,
}

impl Step {
    fn new() -> Step {
        Step {
            fails_with: None,
            held: watch::channel(false).0,
        }
    }
}

struct ContainersState {
    calls: Vec<Call>,
    started: Vec<Started>,
    containers: BTreeMap<String, watch::Sender<Status>>,
    /// The server label of each container, when it has one.
    labels: BTreeMap<String, Option<String>>,
    /// The agent label of each container.
    agents: BTreeMap<String, String>,
    /// Containers made so far, started or placed. Names the next one.
    made: usize,
    pull: Step,
    start: Step,
    /// The images on the box, by name.
    images: BTreeMap<String, Image>,
    /// The images a pull puts on the box, by name.
    offered: BTreeMap<String, Image>,
    failed_images: usize,
    failed_waits: usize,
    failed_kills: usize,
    failed_removes: usize,
    failed_lists: usize,
    /// The call, by method name, that panics.
    panics_on: Option<&'static str>,
    log: Vec<String>,
}

/// Docker in memory. Containers are named `c1`, `c2` and on, and run until `exit` or `kill`.
#[derive(Clone)]
pub struct FakeContainers {
    state: Arc<Mutex<ContainersState>>,
}

impl FakeContainers {
    pub fn new() -> FakeContainers {
        FakeContainers {
            state: Arc::new(Mutex::new(ContainersState {
                calls: Vec::new(),
                started: Vec::new(),
                containers: BTreeMap::new(),
                labels: BTreeMap::new(),
                agents: BTreeMap::new(),
                made: 0,
                pull: Step::new(),
                start: Step::new(),
                images: BTreeMap::new(),
                offered: BTreeMap::new(),
                failed_images: 0,
                failed_waits: 0,
                failed_kills: 0,
                failed_removes: 0,
                failed_lists: 0,
                panics_on: None,
                log: vec!["log line".into()],
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ContainersState> {
        self.state.lock().unwrap()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    pub fn started(&self) -> Vec<Started> {
        self.lock().started.clone()
    }

    /// Puts the image `name` on the box.
    pub fn add_image(&self, name: &str, id: &str, definition: Option<&str>) {
        self.lock()
            .images
            .insert(name.into(), image(id, definition));
    }

    /// Makes a pull of `name` succeed and put the image on the box.
    pub fn offer(&self, name: &str, id: &str, definition: Option<&str>) {
        self.lock()
            .offered
            .insert(name.into(), image(id, definition));
    }

    /// The next `count` calls of `image` fail as if the daemon were down.
    pub fn fail_images(&self, count: usize) {
        self.lock().failed_images = count;
    }

    /// Every later `ensure_image` or `pull` fails with `message`, or succeeds for `None`.
    pub fn fail_pull(&self, message: Option<&str>) {
        self.lock().pull.fails_with = message.map(Into::into);
    }

    /// Every later `start` fails with `message`, or succeeds for `None`.
    pub fn fail_start(&self, message: Option<&str>) {
        self.lock().start.fails_with = message.map(Into::into);
    }

    /// `ensure_image` and `pull` wait while `held` is true.
    pub fn hold_pull(&self, held: bool) {
        self.lock().pull.held.send_replace(held);
    }

    /// `start` waits while `held` is true.
    pub fn hold_start(&self, held: bool) {
        self.lock().start.held.send_replace(held);
    }

    /// The next `count` calls of `wait` fail as if the daemon were restarting.
    pub fn fail_waits(&self, count: usize) {
        self.lock().failed_waits = count;
    }

    /// The next `count` calls of `kill` fail and leave the container running.
    pub fn fail_kills(&self, count: usize) {
        self.lock().failed_kills = count;
    }

    /// The next `count` calls of `remove` fail and leave the container in place.
    pub fn fail_removes(&self, count: usize) {
        self.lock().failed_removes = count;
    }

    /// The next `count` calls of `list` fail as if the daemon were down.
    pub fn fail_lists(&self, count: usize) {
        self.lock().failed_lists = count;
    }

    /// A running container of `agent-1` that was there before the agent started,
    /// with this server label. Returns its ID.
    pub fn place(&self, server_label: Option<&str>) -> String {
        self.place_for("agent-1", server_label)
    }

    /// `place`, with the agent label `agent_id`.
    pub fn place_for(&self, agent_id: &str, server_label: Option<&str>) -> String {
        let mut state = self.lock();
        let id = format!("c{}", state.made + 1);
        state.make(id, agent_id, server_label.map(Into::into))
    }

    /// `place`, under the container ID `container_id`.
    pub fn place_as(&self, container_id: &str, server_label: Option<&str>) {
        self.lock()
            .make(container_id.into(), "agent-1", server_label.map(Into::into));
    }

    /// Every later call of the method `name`, such as `"start"`, panics.
    pub fn panic_on(&self, name: &'static str) {
        self.lock().panics_on = Some(name);
    }

    /// Panics when `name` is the method chosen to panic. Holds no lock while it panics.
    fn maybe_panic(&self, name: &str) {
        let chosen = self.lock().panics_on == Some(name);
        if chosen {
            panic!("the fake panics in {name}");
        }
    }

    /// The lines every container has written.
    pub fn set_log(&self, lines: Vec<String>) {
        self.lock().log = lines;
    }

    /// The container exits with `code`.
    pub fn exit(&self, container_id: &str, code: i64) {
        self.set_status(container_id, Status::Exited(code));
    }

    /// The container disappears, as if someone removed it behind the agent's back.
    pub fn vanish(&self, container_id: &str) {
        self.set_status(container_id, Status::Gone);
    }

    fn set_status(&self, container_id: &str, status: Status) {
        if let Some(container) = self.lock().containers.get(container_id) {
            container.send_replace(status);
        }
    }

    /// Waits while the step of `pick` is held, then returns its outcome.
    async fn step(&self, pick: fn(&ContainersState) -> &Step) -> Result<(), ContainerError> {
        let mut held = pick(&self.lock()).held.subscribe();
        let _ = held.wait_for(|held| !held).await;
        match &pick(&self.lock()).fails_with {
            Some(message) => Err(ContainerError::Failed(message.clone())),
            None => Ok(()),
        }
    }
}

fn image(id: &str, definition: Option<&str>) -> Image {
    Image {
        id: id.into(),
        definition: definition.map(Into::into),
    }
}

impl ContainersState {
    /// A new running container with the ID `id` and these labels. Returns the ID.
    fn make(&mut self, id: String, agent_id: &str, server_label: Option<String>) -> String {
        self.made += 1;
        self.containers
            .insert(id.clone(), watch::channel(Status::Running).0);
        self.labels.insert(id.clone(), server_label);
        self.agents.insert(id.clone(), agent_id.into());
        id
    }
}

impl Containers for FakeContainers {
    async fn ensure_image(&self, image: &str) -> Result<(), ContainerError> {
        self.lock().calls.push(Call::EnsureImage(image.into()));
        self.step(|s| &s.pull).await
    }

    async fn image(&self, name: &str) -> Result<Option<Image>, ContainerError> {
        let mut state = self.lock();
        state.calls.push(Call::Image(name.into()));
        if state.failed_images > 0 {
            state.failed_images -= 1;
            return Err(ContainerError::Failed("the daemon is down".into()));
        }
        Ok(state.images.get(name).cloned())
    }

    async fn pull(&self, name: &str) -> Result<(), ContainerError> {
        self.lock().calls.push(Call::Pull(name.into()));
        self.step(|s| &s.pull).await?;
        let mut state = self.lock();
        match state.offered.get(name).cloned() {
            Some(image) => {
                state.images.insert(name.into(), image);
                Ok(())
            }
            None => Err(ContainerError::Failed(format!(
                "pull access denied for {name}"
            ))),
        }
    }

    async fn packaged(&self) -> Result<Vec<(String, String)>, ContainerError> {
        let mut state = self.lock();
        state.calls.push(Call::Packaged);
        Ok(state
            .images
            .iter()
            .filter_map(|(name, image)| Some((name.clone(), image.definition.clone()?)))
            .collect())
    }

    async fn start(&self, spec: &ContainerSpec) -> Result<String, ContainerError> {
        self.lock().calls.push(Call::Start(spec.name.clone()));
        self.maybe_panic("start");
        self.step(|s| &s.start).await?;
        let mut state = self.lock();
        let label = |name: &str| {
            spec.labels
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let id = format!("c{}", state.made + 1);
        let agent = label(LABEL_AGENT).unwrap_or_default();
        let id = state.make(id, &agent, label(LABEL_SERVER));
        state.started.push(Started {
            name: spec.name.clone(),
            image: spec.image.clone(),
            command: spec.command.clone(),
            user: spec.user.clone(),
            labels: spec.labels.clone(),
            mounts: spec
                .mounts
                .iter()
                .map(|m| (m.host.clone(), m.container.clone(), m.read_only))
                .collect(),
        });
        Ok(id)
    }

    async fn wait(&self, container_id: &str) -> Result<i64, ContainerError> {
        let mut status = {
            let mut state = self.lock();
            state.calls.push(Call::Wait(container_id.into()));
            if state.failed_waits > 0 {
                state.failed_waits -= 1;
                return Err(ContainerError::Failed("the daemon is restarting".into()));
            }
            match state.containers.get(container_id) {
                Some(container) => container.subscribe(),
                None => return Err(ContainerError::NotFound),
            }
        };
        let ended = *status
            .wait_for(|s| *s != Status::Running)
            .await
            .expect("the fake keeps every container");
        match ended {
            Status::Exited(code) => Ok(code),
            _ => Err(ContainerError::NotFound),
        }
    }

    async fn kill(&self, container_id: &str) -> Result<(), ContainerError> {
        let mut state = self.lock();
        state.calls.push(Call::Kill(container_id.into()));
        if state.failed_kills > 0 {
            state.failed_kills -= 1;
            return Err(ContainerError::Failed("the daemon answered 500".into()));
        }
        if let Some(container) = state.containers.get(container_id) {
            container.send_if_modified(|s| {
                let running = *s == Status::Running;
                if running {
                    *s = Status::Exited(137);
                }
                running
            });
        }
        Ok(())
    }

    async fn log_tail(
        &self,
        container_id: &str,
        lines: usize,
    ) -> Result<Vec<String>, ContainerError> {
        self.maybe_panic("log_tail");
        let mut state = self.lock();
        state.calls.push(Call::LogTail(container_id.into()));
        let start = state.log.len().saturating_sub(lines);
        Ok(state.log[start..].to_vec())
    }

    async fn remove(&self, container_id: &str) -> Result<(), ContainerError> {
        let mut state = self.lock();
        state.calls.push(Call::Remove(container_id.into()));
        if state.failed_removes > 0 {
            state.failed_removes -= 1;
            return Err(ContainerError::Failed("the daemon answered 500".into()));
        }
        let running = |c: &watch::Sender<Status>| *c.borrow() == Status::Running;
        if state.containers.get(container_id).is_some_and(running) {
            let message = "cannot remove a running container";
            return Err(ContainerError::Failed(message.into()));
        }
        if let Some(container) = state.containers.remove(container_id) {
            container.send_replace(Status::Gone);
        }
        Ok(())
    }

    async fn list(&self, agent_id: &str) -> Result<Vec<Labelled>, ContainerError> {
        let mut state = self.lock();
        state.calls.push(Call::List);
        if state.failed_lists > 0 {
            state.failed_lists -= 1;
            return Err(ContainerError::Failed("the daemon is down".into()));
        }
        let state = &*state;
        Ok(state
            .containers
            .iter()
            .filter(|(id, status)| {
                *status.borrow() != Status::Gone
                    && state.agents.get(*id).map(String::as_str) == Some(agent_id)
            })
            .map(|(id, status)| Labelled {
                container_id: id.clone(),
                server_id: state.labels.get(id).cloned().flatten(),
                running: *status.borrow() == Status::Running,
            })
            .collect())
    }
}

struct ConsolesState {
    /// Port and password of each console opened, in order.
    opened: Vec<(u16, String)>,
    commands: Vec<String>,
    failures_left: usize,
    panics_next: bool,
    scripted: HashMap<String, VecDeque<Result<String, gcon::Error>>>,
    status: Result<ServerStatus, gcon::Error>,
}

/// Game consoles in memory. All consoles share one script.
/// A command answers with empty output unless it fails or is scripted.
#[derive(Clone)]
pub struct FakeConsoles {
    state: Arc<Mutex<ConsolesState>>,
}

impl FakeConsoles {
    pub fn new() -> FakeConsoles {
        FakeConsoles {
            state: Arc::new(Mutex::new(ConsolesState {
                opened: Vec::new(),
                commands: Vec::new(),
                failures_left: 0,
                panics_next: false,
                scripted: HashMap::new(),
                status: Err(gcon::Error::Timeout),
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConsolesState> {
        self.state.lock().unwrap()
    }

    /// The next `count` commands, whatever they are, time out.
    pub fn fail_next(&self, count: usize) {
        self.lock().failures_left = count;
    }

    /// The next command, whatever it is, panics.
    pub fn panic_next(&self) {
        self.lock().panics_next = true;
    }

    /// The next time `command` is sent, it answers with `result`.
    pub fn script(&self, command: &str, result: Result<String, gcon::Error>) {
        self.lock()
            .scripted
            .entry(command.into())
            .or_default()
            .push_back(result);
    }

    pub fn set_status(&self, status: Result<ServerStatus, gcon::Error>) {
        self.lock().status = status;
    }

    pub fn commands(&self) -> Vec<String> {
        self.lock().commands.clone()
    }

    pub fn opened(&self) -> Vec<(u16, String)> {
        self.lock().opened.clone()
    }
}

impl Consoles for FakeConsoles {
    type Console = FakeConsoles;

    fn open(&self, _game: gcon::Game, port: u16, password: &str) -> FakeConsoles {
        self.lock().opened.push((port, password.into()));
        self.clone()
    }
}

impl Console for FakeConsoles {
    async fn command(&self, command: &str) -> Result<String, gcon::Error> {
        // Holds no lock while it panics.
        if std::mem::take(&mut self.lock().panics_next) {
            panic!("the fake console panics");
        }
        let mut state = self.lock();
        state.commands.push(command.into());
        if state.failures_left > 0 {
            state.failures_left -= 1;
            return Err(gcon::Error::Timeout);
        }
        state
            .scripted
            .get_mut(command)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Ok(String::new()))
    }

    async fn status(&self) -> Result<ServerStatus, gcon::Error> {
        self.lock().status.clone()
    }
}

/// The SHA-256 of `bytes` as lowercase hex, the form a spawn names a file by.
pub fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What the fake answers for one URL.
#[derive(Clone)]
enum Answer {
    Serve(Vec<u8>),
    Fail(FetchFailure),
    /// The first half arrives, then the download fails.
    Break(Vec<u8>),
}

struct SourceState {
    answers: HashMap<String, Answer>,
    opens: Vec<String>,
}

/// A source of files in memory. A URL nobody set answers 404.
#[derive(Clone)]
pub struct FakeSource {
    state: Arc<Mutex<SourceState>>,
    /// True while every open waits.
    held: watch::Sender<bool>,
}

impl FakeSource {
    pub fn new() -> FakeSource {
        FakeSource {
            state: Arc::new(Mutex::new(SourceState {
                answers: HashMap::new(),
                opens: Vec::new(),
            })),
            held: watch::channel(false).0,
        }
    }

    fn answer(&self, url: &str, answer: Answer) {
        let mut state = self.state.lock().unwrap();
        state.answers.insert(url.into(), answer);
    }

    /// `url` delivers `bytes`.
    pub fn serve(&self, url: &str, bytes: &[u8]) {
        self.answer(url, Answer::Serve(bytes.to_vec()));
    }

    /// `url` fails with `why` when it is opened.
    pub fn fail(&self, url: &str, why: FetchFailure) {
        self.answer(url, Answer::Fail(why));
    }

    /// `url` delivers the first half of `bytes` and then fails.
    pub fn break_after_first_chunk(&self, url: &str, bytes: &[u8]) {
        self.answer(url, Answer::Break(bytes.to_vec()));
    }

    /// While held, an open waits before it answers.
    pub fn hold(&self, held: bool) {
        self.held.send_replace(held);
    }

    /// Every URL opened, in order.
    pub fn opens(&self) -> Vec<String> {
        self.state.lock().unwrap().opens.clone()
    }
}

impl Source for FakeSource {
    fn open<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Body>, FetchFailure>> {
        async move {
            self.state.lock().unwrap().opens.push(url.into());
            let mut held = self.held.subscribe();
            let _ = held.wait_for(|held| !held).await;
            let answer = self.state.lock().unwrap().answers.get(url).cloned();
            let (bytes, breaks) = match answer {
                Some(Answer::Serve(bytes)) => (bytes, false),
                Some(Answer::Break(bytes)) => (bytes, true),
                Some(Answer::Fail(why)) => return Err(why),
                None => return Err(FetchFailure::Status(404)),
            };
            // Two pieces, so the cache sees more than one chunk.
            let half = bytes.len() / 2;
            let mut chunks = VecDeque::from([Ok(bytes[..half].to_vec())]);
            chunks.push_back(if breaks {
                Err(FetchFailure::Download)
            } else {
                Ok(bytes[half..].to_vec())
            });
            let body: Box<dyn Body> = Box::new(FakeBody { chunks });
            Ok(body)
        }
        .boxed()
    }
}

struct FakeBody {
    chunks: VecDeque<Result<Vec<u8>, FetchFailure>>,
}

impl Body for FakeBody {
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, FetchFailure>> {
        let next = self.chunks.pop_front().transpose();
        async move { next }.boxed()
    }
}
