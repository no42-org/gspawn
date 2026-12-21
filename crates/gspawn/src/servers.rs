/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Every game server on this box, from spawn to its end.
//!
//! Each managed server has one task that owns its record and alone changes its state.
//! A stop request, the container's exit and the start timeout meet in that task's
//! `select!`, so they cannot interleave.

use crate::console::{Console, Consoles, console_error};
use crate::containers::{
    ContainerError, ContainerSpec, Containers, LABEL_AGENT, LABEL_SERVER, Mount,
};
use crate::games::{GameDefinition, Games};
use crate::printable::printable;
use crate::store::{Record, Store};
use futures_util::FutureExt;
use gspawn_protocol::{
    EndReason, ErrorCode, Event, GameInfo, ProtocolError, ServerState, ServerStatus, ServerSummary,
    Spawn,
};
use rand::distr::{Alphanumeric, SampleString};
use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, pending};
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio::time::{Instant, MissedTickBehavior, sleep, sleep_until};

#[cfg(test)]
pub(crate) mod fakes;
mod reconcile;

use reconcile::{Found, Plan};

/// How long a server has to answer its console once its container runs.
pub const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a ready server has to quit after a stop before its container is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long a stop waits for the server to end before it answers `timeout`, counted from the
/// request. A ready server has its `STOP_GRACE` on top.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// The most log lines kept from a container that ended.
pub const LOG_TAIL_LINES: usize = 50;

/// How often a starting server is asked whether it is ready.
const PROBE_EVERY: Duration = Duration::from_secs(1);
/// How long to wait before asking Docker again after a failed wait.
const WAIT_RETRY: Duration = Duration::from_secs(5);
/// Events a slow receiver may fall behind before it misses some.
const EVENT_BACKLOG: usize = 256;
/// How often the agent looks for ended servers to drop.
const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// What the agent needs to know to run servers.
pub struct ServersOptions {
    pub agent_id: String,
    pub max_servers: u32,
    /// The address players use. Reported in every managed server's summary.
    pub address: String,
    /// How long an ended server stays listed and keeps its files, counted while the
    /// agent runs.
    pub keep_ended: Duration,
}

/// Every game server on this box.
pub struct Servers<C: Containers, K: Consoles> {
    shared: Arc<Shared<C, K>>,
}

impl<C: Containers, K: Consoles> Servers<C, K> {
    /// Loads the records the agent saved before, ended servers included, and carries on with
    /// each server from what Docker runs now. An ended server is dropped, with its files, once
    /// it has been ended for `keep_ended` while this agent ran and its container is removed.
    /// A server that ended while the agent was away is saved as ended. A running container
    /// with this agent's label is listed as `unmanaged` when no readable record of a live
    /// server claims it. A live server whose game definition
    /// is missing and whose container may run is listed as `unmanaged` under its own ID, and
    /// its record is left as it is. Publishes no events: the first `attach` carries the result.
    /// When Docker cannot list containers, a `starting` or `ready` server is not ended on that
    /// evidence. Its task asks Docker again until it gets an answer.
    /// A server that carries on is saved with the current address.
    pub async fn open(
        options: ServersOptions,
        games: Games,
        store: Store,
        containers: C,
        consoles: K,
    ) -> Servers<C, K> {
        Self::with_port_check(options, games, store, containers, consoles, udp_port_free).await
    }

    /// `open`, with `port_free` in place of the UDP bind that tells whether a port is free on the box.
    pub(crate) async fn with_port_check(
        options: ServersOptions,
        games: Games,
        store: Store,
        containers: C,
        consoles: K,
        port_free: fn(u16) -> bool,
    ) -> Servers<C, K> {
        let (records, unreadable) = store.load();
        for server_id in unreadable {
            tracing::warn!(server_id = %printable(&server_id), "cannot read a server record");
        }
        let listing = match containers.list(&options.agent_id).await {
            Ok(listing) => Some(listing),
            Err(e) => {
                tracing::warn!(error = %e, "cannot list the containers, asking again later");
                None
            }
        };
        let shared = Arc::new(Shared {
            options,
            games,
            store,
            containers,
            consoles,
            port_free,
            table: Mutex::new(BTreeMap::new()),
            events: broadcast::channel(EVENT_BACKLOG).0,
        });
        // Tasks start once the table is whole, so none publishes while `open` runs.
        let (mut removals, mut lives, mut unmanaged) = (Vec::new(), Vec::new(), Vec::new());
        // A failed save leaves the old state on disk. The next start plans from it again.
        let save = |record: &Record| {
            if let Err(e) = shared.store.save(record) {
                let server_id = &record.summary.server_id;
                tracing::error!(%server_id, error = %e.kind(), "cannot save the server record");
            }
        };
        for plan in reconcile::plan(records, listing.as_deref(), &shared.games) {
            let (record, console, stop) = match plan {
                Plan::Ended {
                    mut record,
                    mut changed,
                    remove,
                } => {
                    // The server ended while the agent was away, or an earlier agent
                    // left the password in place.
                    if !record.password.is_empty() {
                        shared.forget_password(&mut record);
                        changed = true;
                    }
                    if changed {
                        save(&record);
                    }
                    removals.extend(remove.map(|c| (record.summary.server_id.clone(), c)));
                    (record, None, watch::channel(false).0)
                }
                Plan::Live {
                    mut record,
                    found,
                    game,
                    port,
                } => {
                    // `--advertise-addr` may have changed. That is no state change, so no event.
                    let address = Some(shared.options.address.clone());
                    if record.summary.address != address {
                        record.summary.address = address;
                        save(&record);
                    }
                    let console = shared.consoles.open(game.console, port, &record.password);
                    let console = Arc::new(console);
                    let (stop, stop_asked) = watch::channel(false);
                    let life = Life {
                        shared: Arc::clone(&shared),
                        record: record.clone(),
                        game,
                        config: String::new(),
                        console: Arc::clone(&console),
                        stop: stop_asked,
                    };
                    lives.push((life, found));
                    (record, Some(console), stop)
                }
                Plan::Unmanaged {
                    record,
                    container,
                    kept,
                } => {
                    let (stop, stop_asked) = watch::channel(false);
                    let server_id = record.summary.server_id.clone();
                    unmanaged.push((server_id, container, stop_asked, kept.map(|r| *r)));
                    (record, None, stop)
                }
            };
            let entry = Entry {
                // Not saved, so a restart starts the retention time over.
                retention: ended(&record.summary.state).then(Retention::start),
                record,
                console,
                stop,
            };
            shared
                .lock()
                .insert(entry.record.summary.server_id.clone(), entry);
        }
        for (server_id, container) in removals {
            if let Err(e) = shared.containers.remove(&container).await {
                tracing::warn!(%server_id, error = %e, "cannot remove the container");
            }
        }
        for (life, found) in lives {
            life.launch(|life| life.resume(found));
        }
        for (server_id, container, stop, kept) in unmanaged {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                shared
                    .watch_unmanaged(&server_id, &container, stop, kept)
                    .await;
            });
        }
        let sweeper = Arc::downgrade(&shared);
        tokio::spawn(async move {
            loop {
                sleep(SWEEP_EVERY).await;
                // The agent is gone once nothing else holds the servers.
                let Some(shared) = sweeper.upgrade() else {
                    return;
                };
                shared.sweep().await;
            }
        });
        Servers { shared }
    }

    /// Starts a server and returns its ID at once. Progress arrives as events.
    /// The same request key with the same parameters returns the server it already made.
    pub async fn spawn(&self, spawn: Spawn) -> Result<String, ProtocolError> {
        let shared = &self.shared;
        let digest = request_digest(&spawn);
        // Checks and insert under one lock, so two spawns with one key make one server.
        let life = {
            let mut table = shared.lock();
            let bound = table.values().find(|e| {
                e.record.request_key == spawn.request_key
                    && !matches!(
                        e.record.summary.state,
                        ServerState::Failed | ServerState::Unmanaged
                    )
            });
            if let Some(entry) = bound {
                if entry.record.request_digest == digest {
                    return Ok(entry.record.summary.server_id.clone());
                }
                return Err(error(
                    ErrorCode::RequestKeyConflict,
                    "the request key is bound to a server with other parameters",
                ));
            }
            let game = shared
                .games
                .get(&spawn.game)
                .ok_or_else(|| error(ErrorCode::UnknownGame, "no such game on this agent"))?;
            let live: Vec<&Entry<_>> = table
                .values()
                .filter(|e| !ended(&e.record.summary.state))
                .collect();
            let max_servers = shared.options.max_servers;
            if live.len() >= max_servers as usize {
                let message = format!("the agent runs its limit of {max_servers} servers");
                return Err(error(ErrorCode::ServerLimit, message));
            }
            let held = |port: u16| live.iter().any(|e| e.record.summary.port == Some(port));
            let port = game
                .ports
                .clone()
                .find(|&port| !held(port) && (shared.port_free)(port))
                .ok_or_else(|| {
                    let (first, last) = (game.ports.start(), game.ports.end());
                    let message = format!("every port from {first} to {last} is taken");
                    error(ErrorCode::NoFreePort, message)
                })?;
            let server_id = loop {
                let id = new_server_id();
                if !table.contains_key(&id) {
                    break id;
                }
            };
            let record = Record {
                summary: ServerSummary {
                    server_id: server_id.clone(),
                    label: spawn.label,
                    game: spawn.game,
                    state: ServerState::Fetching,
                    address: Some(shared.options.address.clone()),
                    port: Some(port),
                    reason: None,
                    message: None,
                    exit_code: None,
                    log_tail: None,
                    container_id: None,
                },
                request_key: spawn.request_key,
                request_digest: digest,
                // Letters and digits only: the game's password line takes it as it is.
                password: Alphanumeric.sample_string(&mut rand::rng(), 24),
                container_id: None,
                stop_requested: false,
            };
            shared.store.save(&record).map_err(|e| {
                let message = format!("cannot save the server record: {}", e.kind());
                error(ErrorCode::Internal, message)
            })?;
            let console = Arc::new(shared.consoles.open(game.console, port, &record.password));
            let (stop, stop_asked) = watch::channel(false);
            table.insert(
                server_id,
                Entry {
                    record: record.clone(),
                    console: Some(Arc::clone(&console)),
                    stop,
                    retention: None,
                },
            );
            shared.publish(&record.summary);
            Life {
                shared: Arc::clone(shared),
                record,
                game,
                config: spawn.config,
                console,
                stop: stop_asked,
            }
        };
        let server_id = life.record.summary.server_id.clone();
        life.launch(Life::run);
        Ok(server_id)
    }

    /// Stops a server in any state. Returns when it has ended. An ended server is left as it is.
    /// An `unmanaged` server is dropped from the list once its container has exited, unless
    /// the agent has its record. Then it stays listed as ended.
    /// `timeout` when the server has not ended `STOP_TIMEOUT` after the stop was asked for,
    /// or `STOP_GRACE` plus `STOP_TIMEOUT` for a ready server. The stop goes on.
    /// `internal` when the server has not ended but nothing in the agent watches it.
    pub async fn stop(&self, server_id: &str) -> Result<(), ProtocolError> {
        let (stop, patience) = match self.shared.lock().get(server_id) {
            Some(entry) => {
                let ready = entry.record.summary.state == ServerState::Ready;
                let grace = if ready { STOP_GRACE } else { Duration::ZERO };
                (entry.stop.clone(), grace + STOP_TIMEOUT)
            }
            None => return Err(unknown_server()),
        };
        stop.send_replace(true);
        // The server's task holds the receivers and drops them once the server has ended.
        // A server that nothing watches has none, so this returns at once.
        if tokio::time::timeout(patience, stop.closed()).await.is_err() {
            let message = "the server has not ended yet, the stop continues";
            return Err(error(ErrorCode::Timeout, message));
        }
        match self.shared.lock().get(server_id) {
            Some(entry) if !ended(&entry.record.summary.state) => Err(error(
                ErrorCode::Internal,
                "the server has not ended and the agent does not watch it",
            )),
            _ => Ok(()),
        }
    }

    /// Runs one console command on a ready server and returns its output.
    pub async fn command(&self, server_id: &str, command: &str) -> Result<String, ProtocolError> {
        let console = self.shared.ready_console(server_id)?;
        console.command(command).await.map_err(console_error)
    }

    /// Reads the status of a ready server.
    pub async fn status(&self, server_id: &str) -> Result<ServerStatus, ProtocolError> {
        let console = self.shared.ready_console(server_id)?;
        console.status().await.map_err(console_error)
    }

    /// All servers now, and every state change after this moment, taken in one step.
    pub fn attach(&self) -> (Vec<ServerSummary>, broadcast::Receiver<Event>) {
        let table = self.shared.lock();
        let servers = table.values().map(|e| e.record.summary.clone()).collect();
        (servers, self.shared.events.subscribe())
    }

    /// Name and version of each installed game, sorted by name.
    pub fn games(&self) -> Vec<GameInfo> {
        self.shared.games.info()
    }
}

/// What the servers' tasks and the public methods share.
struct Shared<C: Containers, K: Consoles> {
    options: ServersOptions,
    games: Games,
    store: Store,
    containers: C,
    consoles: K,
    port_free: fn(u16) -> bool,
    /// Every server by ID. A change is saved, shown here and published under this lock,
    /// so `attach` finds each change either in its list or in its stream.
    table: Mutex<BTreeMap<String, Entry<K::Console>>>,
    events: broadcast::Sender<Event>,
}

/// One server as the table shows it.
struct Entry<T> {
    /// The record as last committed. The server's task owns the working copy.
    record: Record,
    /// The console of a server the agent started.
    console: Option<Arc<T>>,
    /// Sending true asks the server's task to stop.
    stop: watch::Sender<bool>,
    /// `None` while the server has not ended.
    retention: Option<Retention>,
}

/// How far an ended server is from being dropped.
struct Retention {
    /// Since when the retention time counts.
    since: Instant,
    /// False until Docker has removed the server's container, or has none for it.
    container_removed: bool,
}

impl Retention {
    fn start() -> Retention {
        Retention {
            since: Instant::now(),
            container_removed: false,
        }
    }
}

impl<C: Containers, K: Consoles> Shared<C, K> {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Entry<K::Console>>> {
        // A panic elsewhere leaves the table whole, because each change is one assignment.
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Saves the record, then shows its summary in the table and publishes it if it changed.
    /// A change that cannot be saved is neither shown nor published, with one exception:
    /// an end is reported whatever the disk says, because the server has ended.
    fn commit(&self, record: &Record) -> io::Result<()> {
        let summary = &record.summary;
        let mut table = self.lock();
        let saved = self.store.save(record);
        if let Err(e) = &saved {
            let server_id = &summary.server_id;
            tracing::error!(%server_id, error = %e.kind(), "cannot save the server record");
            if !ended(&summary.state) {
                return saved;
            }
        }
        if let Some(entry) = table.get_mut(&summary.server_id) {
            let changed = entry.record.summary != *summary;
            entry.record = record.clone();
            if ended(&summary.state) {
                entry.retention.get_or_insert_with(Retention::start);
            }
            if changed {
                self.publish(summary);
            }
        }
        saved
    }

    /// Makes the agent forget the console password of a server that has ended: empties it in
    /// `record` and deletes the server's secret file. The caller saves the record.
    fn forget_password(&self, record: &mut Record) {
        record.password.clear();
        let server_id = &record.summary.server_id;
        if let Err(e) = self.store.remove_secret(server_id) {
            tracing::warn!(%server_id, error = %e.kind(), "cannot delete the secret file");
        }
    }

    /// Ends a server whose task panicked: `failed` with `start_failed` before it was ready,
    /// `crashed` after. Its container is killed first, because nothing watches it any more
    /// and a `stop` of an ended server does nothing. Returns once the container has exited.
    async fn end_abandoned(&self, server_id: &str) {
        let Some(mut record) = self.lock().get(server_id).map(|e| e.record.clone()) else {
            return;
        };
        if ended(&record.summary.state) {
            return;
        }
        tracing::error!(%server_id, "the server's task failed, so the server is ended");
        let container = container_of(&record);
        let mut exit = pin!(exit_code(&self.containers, &container, server_id));
        kill(&self.containers, &container, server_id, &mut exit).await;
        let message = "the agent failed while it ran the server";
        End::lost(&record.summary.state, message).write_into(&mut record.summary);
        self.forget_password(&mut record);
        // `commit` logs a failed save, and an end is published all the same.
        let _ = self.commit(&record);
    }

    /// Logs and sends one `server_state` event. The message of an end is printable already.
    fn publish(&self, summary: &ServerSummary) {
        tracing::info!(server_id = %summary.server_id, state = ?summary.state,
            reason = ?summary.reason, message = summary.message.as_deref(), "server state");
        // No receiver is not an error: nobody is attached.
        let _ = self.events.send(Event::ServerState {
            server: summary.clone(),
        });
    }

    /// The console of a ready server.
    fn ready_console(&self, server_id: &str) -> Result<Arc<K::Console>, ProtocolError> {
        let table = self.lock();
        let entry = table.get(server_id).ok_or_else(unknown_server)?;
        match (&entry.record.summary.state, &entry.console) {
            (ServerState::Ready, Some(console)) => Ok(Arc::clone(console)),
            (state, _) => {
                let message = format!("the server is {}", state_name(state));
                Err(error(ErrorCode::NotReady, message))
            }
        }
    }

    /// Watches the unmanaged server `server_id` until its `container` has exited, then
    /// publishes how it ended and drops the server. A stop kills the container and ends in
    /// `stopped`. An exit of its own ends in `crashed`, with the exit code and no log tail.
    /// Leaves the container and its files alone. Dropping `stop` at the end tells every
    /// waiting `stop`. A server whose game is missing has a `kept` record. It is not
    /// dropped: it ends as the server that record describes, and stays listed as ended.
    async fn watch_unmanaged(
        &self,
        server_id: &str,
        container: &str,
        mut stop: watch::Receiver<bool>,
        kept: Option<Record>,
    ) {
        let mut exit = pin!(exit_code(&self.containers, container, server_id));
        let exited = tokio::select! {
            biased;
            code = &mut exit => Some(code),
            () = asked_to_stop(&mut stop) => None,
        };
        // The crash of an unmanaged server reports its exit code but no log tail.
        let (end, exit_code) = match exited {
            Some(code) => (End::crashed(None), code),
            None => {
                kill(&self.containers, container, server_id, &mut exit).await;
                (End::stopped(), None)
            }
        };
        if let Some(mut record) = kept {
            end.write_into(&mut record.summary);
            record.summary.exit_code = exit_code;
            self.forget_password(&mut record);
            // `commit` logs a failed save, and an end is published all the same.
            let _ = self.commit(&record);
        } else if let Some(entry) = self.lock().remove(server_id) {
            let mut summary = entry.record.summary;
            end.write_into(&mut summary);
            summary.exit_code = exit_code;
            self.publish(&summary);
        }
    }

    /// Drops every ended server whose retention time has passed: its files and its place
    /// in the table. Sends no event.
    /// The retention time of a server counts from its end, and starts over as long as
    /// Docker does not remove its container. Docker refuses that for a running container,
    /// which may still use the server's directory.
    async fn sweep(&self) {
        let unchecked: Vec<(String, String)> = self
            .lock()
            .iter()
            .filter(|(_, entry)| {
                entry
                    .retention
                    .as_ref()
                    .is_some_and(|r| !r.container_removed)
            })
            .map(|(server_id, entry)| (server_id.clone(), container_of(&entry.record)))
            .collect();
        for (server_id, container) in unchecked {
            let removed = self.containers.remove(&container).await;
            if let Err(e) = &removed {
                tracing::debug!(%server_id, error = %e, "the container of an ended server stays");
            }
            if let Some(retention) = self
                .lock()
                .get_mut(&server_id)
                .and_then(|e| e.retention.as_mut())
            {
                match removed {
                    Ok(()) => retention.container_removed = true,
                    Err(_) => retention.since = Instant::now(),
                }
            }
        }
        let keep = self.options.keep_ended;
        let due: Vec<String> = self
            .lock()
            .iter()
            .filter(|(_, entry)| {
                entry
                    .retention
                    .as_ref()
                    .is_some_and(|r| r.container_removed && r.since.elapsed() >= keep)
            })
            .map(|(server_id, _)| server_id.clone())
            .collect();
        for server_id in due {
            // The entry goes last. Files that cannot be removed are tried again next time.
            match self.store.remove(&server_id) {
                Ok(()) => {
                    self.lock().remove(&server_id);
                    tracing::info!(%server_id, "dropped an ended server");
                }
                Err(e) => {
                    tracing::warn!(%server_id, error = %e.kind(), "cannot remove the files of an ended server");
                }
            }
        }
    }
}

/// One server's task. It alone changes the server's record.
struct Life<C: Containers, K: Consoles> {
    shared: Arc<Shared<C, K>>,
    record: Record,
    game: Arc<GameDefinition>,
    /// The broker's config text. Written into the server directory when the server starts.
    config: String,
    console: Arc<K::Console>,
    /// Turns true when a stop is asked for. Dropped when the task ends, which tells `stop`.
    stop: watch::Receiver<bool>,
}

/// How a server ended.
#[derive(Clone)]
struct End {
    state: ServerState,
    reason: Option<EndReason>,
    message: Option<String>,
    /// `None` when no container ran, or the container was gone before it reported an exit.
    exit: Option<Exit>,
}

/// How a container exited.
#[derive(Clone)]
struct Exit {
    code: i64,
    log_tail: Vec<String>,
}

impl End {
    fn stopped() -> End {
        End {
            state: ServerState::Stopped,
            reason: Some(EndReason::Requested),
            message: None,
            exit: None,
        }
    }

    fn crashed(exit: Option<Exit>) -> End {
        End {
            state: ServerState::Crashed,
            reason: None,
            message: None,
            exit,
        }
    }

    fn failed(reason: EndReason, message: impl Into<String>, exit: Option<Exit>) -> End {
        End {
            state: ServerState::Failed,
            reason: Some(reason),
            message: Some(message.into()),
            exit,
        }
    }

    /// The end of a server the agent can no longer run, from its `state` then:
    /// `failed` with `start_failed` before it was ready, `crashed` after.
    fn lost(state: &ServerState, message: &str) -> End {
        let before_ready = matches!(state, ServerState::Fetching | ServerState::Starting);
        End {
            state: if before_ready {
                ServerState::Failed
            } else {
                ServerState::Crashed
            },
            reason: before_ready.then_some(EndReason::StartFailed),
            message: Some(message.into()),
            exit: None,
        }
    }

    /// Writes this end into `summary`.
    fn write_into(self, summary: &mut ServerSummary) {
        summary.state = self.state;
        summary.reason = self.reason;
        summary.message = self.message;
        summary.exit_code = self.exit.as_ref().map(|e| e.code);
        summary.log_tail = self.exit.map(|e| e.log_tail);
    }
}

/// What ended the start probe.
enum Probe {
    Exited(Option<i64>),
    Stop,
    Ready,
    TimedOut,
}

impl<C: Containers, K: Consoles> Life<C, K> {
    /// Runs `task` in the background as this server's task. A panic in it ends the server
    /// through `end_abandoned`. A `stop` waits until the task is over, panic or not.
    fn launch<F>(self, task: impl FnOnce(Self) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let shared = Arc::clone(&self.shared);
        let server_id = self.record.summary.server_id.clone();
        let watching = self.stop.clone();
        let task = task(self);
        tokio::spawn(async move {
            if AssertUnwindSafe(task).catch_unwind().await.is_err() {
                shared.end_abandoned(&server_id).await;
            }
            drop(watching);
        });
    }

    /// Carries on with a server the agent found at start, from `found` to its end.
    /// `None`: Docker could not list containers and the record names none. Then the task
    /// lists again every `WAIT_RETRY` until Docker answers, and decides from that answer.
    async fn resume(mut self, found: Option<Found>) {
        let found = match found {
            Some(found) => Ok(found),
            None => {
                let container = self.list_again().await;
                if container.is_some() {
                    self.record.container_id.clone_from(&container);
                }
                reconcile::carry_on(&self.record, container.as_deref())
            }
        };
        let (shared, game) = (Arc::clone(&self.shared), Arc::clone(&self.game));
        let end = match found {
            Err(end) => end,
            Ok(Found::Starting(container)) => self.watch(&game, &container, true).await,
            Ok(Found::Ready(container)) => self.watch(&game, &container, false).await,
            Ok(Found::Stopping(container)) => {
                let server_id = self.record.summary.server_id.clone();
                let mut exit = pin!(exit_code(&shared.containers, &container, &server_id));
                self.stop_container(&game, &container, &mut exit, false)
                    .await
            }
        };
        self.end(end).await;
    }

    /// Lists the containers until Docker answers, waiting `WAIT_RETRY` before each try,
    /// and returns the container of this server.
    async fn list_again(&self) -> Option<String> {
        let server_id = &self.record.summary.server_id;
        loop {
            sleep(WAIT_RETRY).await;
            match self
                .shared
                .containers
                .list(&self.shared.options.agent_id)
                .await
            {
                Ok(listing) => {
                    let container = reconcile::container_of(&self.record, &listing);
                    return container.map(|c| c.container_id.clone());
                }
                Err(e) => {
                    tracing::warn!(%server_id, error = %e, "cannot list the containers, asking again");
                }
            }
        }
    }

    /// Runs a new server from `fetching` to its end.
    async fn run(mut self) {
        let game = Arc::clone(&self.game);
        let end = self.start(&game).await;
        self.end(end).await;
    }

    /// Pulls the image, starts the container and watches it until the server ends.
    async fn start(&mut self, game: &GameDefinition) -> End {
        let pulled = tokio::select! {
            biased;
            () = asked_to_stop(&mut self.stop) => None,
            pulled = self.shared.containers.ensure_image(&game.image) => Some(pulled),
        };
        match pulled {
            // No container exists yet, so dropping the pull is the whole stop.
            None => {
                self.record.stop_requested = true;
                return End::stopped();
            }
            Some(Err(e)) => return End::failed(EndReason::ImagePullFailed, e.to_string(), None),
            Some(Ok(())) => {}
        }
        self.record.summary.state = ServerState::Starting;
        if let Err(e) = self.shared.commit(&self.record) {
            return End::failed(EndReason::StartFailed, unsaved(&e), None);
        }
        let spec = match self.prepare(game) {
            Ok(spec) => spec,
            Err(message) => return End::failed(EndReason::StartFailed, message, None),
        };
        // Not raced against a stop: a start cut short could leave a container nobody knows.
        let container = match self.shared.containers.start(&spec).await {
            Ok(container) => container,
            Err(e) => return End::failed(EndReason::StartFailed, e.to_string(), None),
        };
        // Saved at once, so a record never misses a container that runs. Not a state change,
        // so nothing is published.
        self.record.container_id = Some(container.clone());
        if let Err(e) = self.shared.commit(&self.record) {
            let shared = Arc::clone(&self.shared);
            let server_id = self.record.summary.server_id.clone();
            let mut exit = pin!(exit_code(&shared.containers, &container, &server_id));
            return self.fail_unsaved(&container, &mut exit, &e).await;
        }
        self.watch(game, &container, true).await
    }

    /// Writes the server directory, the broker's config and the agent's secret file,
    /// and describes the container. The error is a message for the broker.
    fn prepare(&mut self, game: &GameDefinition) -> Result<ContainerSpec, String> {
        let server_id = &self.record.summary.server_id;
        let port = self.record.summary.port.ok_or("the server has no port")?;
        let (user, owner) = run_as(game.user);
        let store = &self.shared.store;
        let dir = store
            .server_dir(server_id, owner)
            .map_err(|e| format!("cannot create the server directory: {}", e.kind()))?;
        // The config text is a secret, so it is dropped once it is written.
        let config = std::mem::take(&mut self.config);
        write_config(&dir, &game.config_path, &config, owner)
            .map_err(|e| format!("cannot write the server config: {}", e.kind()))?;
        let secret = store
            .write_secret(server_id, &game.agent_config(&self.record.password), owner)
            .map_err(|e| format!("cannot write the console password file: {}", e.kind()))?;
        Ok(ContainerSpec {
            name: container_name(server_id),
            image: game.image.clone(),
            command: game.command(port),
            user,
            labels: vec![
                (LABEL_AGENT.into(), self.shared.options.agent_id.clone()),
                (LABEL_SERVER.into(), server_id.clone()),
            ],
            mounts: vec![
                Mount {
                    host: dir,
                    container: game.data_dir.clone(),
                    read_only: false,
                },
                Mount {
                    host: secret,
                    container: game.agent_config_mount.clone(),
                    read_only: true,
                },
            ],
        })
    }

    /// Watches a server whose container runs until the server ends.
    /// With `probing`, the server is `starting` and has `START_TIMEOUT` to answer its console.
    async fn watch(&mut self, game: &GameDefinition, container: &str, probing: bool) -> End {
        let shared = Arc::clone(&self.shared);
        let server_id = self.record.summary.server_id.clone();
        // One wait for the whole life of the container, so no exit falls between two states.
        let mut exit = pin!(exit_code(&shared.containers, container, &server_id));
        if probing {
            let deadline = Instant::now() + START_TIMEOUT;
            // An exit seen before the agent acted on a stop was not caused by the stop.
            let probe = tokio::select! {
                biased;
                code = &mut exit => Probe::Exited(code),
                () = asked_to_stop(&mut self.stop) => Probe::Stop,
                () = probe(&*self.console, &game.ready_command) => Probe::Ready,
                () = sleep_until(deadline) => Probe::TimedOut,
            };
            match probe {
                Probe::Exited(code) => {
                    let exit = self.exit(container, code).await;
                    let message = "the container exited before the server was ready";
                    return End::failed(EndReason::ExitedBeforeReady, message, exit);
                }
                Probe::Stop => return self.stop_container(game, container, &mut exit, false).await,
                Probe::TimedOut => {
                    let code = self.kill(container, &mut exit).await;
                    let exit = self.exit(container, code).await;
                    let message = "the server did not answer its console within 60 seconds";
                    return End::failed(EndReason::StartTimeout, message, exit);
                }
                Probe::Ready => {
                    self.record.summary.state = ServerState::Ready;
                    if let Err(e) = shared.commit(&self.record) {
                        return self.fail_unsaved(container, &mut exit, &e).await;
                    }
                }
            }
        }
        let exited = tokio::select! {
            biased;
            code = &mut exit => Some(code),
            () = asked_to_stop(&mut self.stop) => None,
        };
        match exited {
            Some(code) => End::crashed(self.exit(container, code).await),
            None => self.stop_container(game, container, &mut exit, true).await,
        }
    }

    /// Stops a server whose container runs. A ready server is asked to quit and has
    /// `STOP_GRACE` to exit. Then, or at once for a starting server, the container is killed.
    async fn stop_container(
        &mut self,
        game: &GameDefinition,
        container: &str,
        exit: &mut (impl Future<Output = Option<i64>> + Unpin),
        ready: bool,
    ) -> End {
        self.record.stop_requested = true;
        self.record.summary.state = ServerState::Stopping;
        // A stop goes on when the save fails. The broker asked for it and gets it.
        let _ = self.shared.commit(&self.record);
        if ready {
            let quit = async {
                // Whatever the console answers, the exit tells whether the server quit.
                let _ = self.console.command(&game.quit_command).await;
                pending::<()>().await;
            };
            let quit_in_time = tokio::select! {
                biased;
                _ = &mut *exit => true,
                () = sleep(STOP_GRACE) => false,
                () = quit => false,
            };
            if quit_in_time {
                return End::stopped();
            }
        }
        self.kill(container, exit).await;
        End::stopped()
    }

    /// Ends a starting server whose record could not be saved: kills its container and
    /// reports `failed`, `start_failed`, with the exit.
    async fn fail_unsaved(
        &self,
        container: &str,
        exit: &mut (impl Future<Output = Option<i64>> + Unpin),
        error: &io::Error,
    ) -> End {
        let code = self.kill(container, exit).await;
        let exit = self.exit(container, code).await;
        End::failed(EndReason::StartFailed, unsaved(error), exit)
    }

    /// `kill` on this server's container.
    async fn kill(
        &self,
        container: &str,
        exit: &mut (impl Future<Output = Option<i64>> + Unpin),
    ) -> Option<i64> {
        let server_id = &self.record.summary.server_id;
        kill(&self.shared.containers, container, server_id, exit).await
    }

    /// The exit of a container that exited with `code`, with its log tail. `None` for no code.
    async fn exit(&self, container: &str, code: Option<i64>) -> Option<Exit> {
        let code = code?;
        let containers = &self.shared.containers;
        let log_tail = match containers.log_tail(container, LOG_TAIL_LINES).await {
            Ok(lines) => lines,
            Err(e) => {
                let server_id = &self.record.summary.server_id;
                tracing::warn!(%server_id, error = %e, "cannot read the container log");
                Vec::new()
            }
        };
        Some(Exit { code, log_tail })
    }

    /// Records and publishes how the server ended, then removes its container.
    /// Dropping `self` at the end tells every waiting `stop` that the server has ended.
    async fn end(mut self, end: End) {
        end.write_into(&mut self.record.summary);
        self.shared.forget_password(&mut self.record);
        // `commit` logs a failed save, and an end is published all the same.
        let _ = self.shared.commit(&self.record);
        if let Some(container) = &self.record.container_id
            && let Err(e) = self.shared.containers.remove(container).await
        {
            let server_id = &self.record.summary.server_id;
            tracing::warn!(%server_id, error = %e, "cannot remove the container");
        }
    }
}

/// Resolves once a stop has been asked for.
async fn asked_to_stop(stop: &mut watch::Receiver<bool>) {
    // The table keeps the sender while the server is listed, so the channel stays open.
    let _ = stop.wait_for(|asked| *asked).await;
}

/// Sends `command` once a second until a reply is not an error.
async fn probe(console: &impl Console, command: &str) {
    let mut every = tokio::time::interval(PROBE_EVERY);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if console.command(command).await.is_ok() {
            return;
        }
    }
}

/// Kills the container and waits for `exit`, the container's `exit_code`. The kill is sent
/// again every `WAIT_RETRY` until the container exits, because a failed kill leaves it running.
/// Returns the exit code, `None` when the container is gone.
async fn kill(
    containers: &impl Containers,
    container: &str,
    server_id: &str,
    exit: &mut (impl Future<Output = Option<i64>> + Unpin),
) -> Option<i64> {
    loop {
        if let Err(e) = containers.kill(container).await {
            tracing::warn!(%server_id, error = %e, "cannot kill the container, trying again");
        }
        tokio::select! {
            biased;
            code = &mut *exit => return code,
            () = sleep(WAIT_RETRY) => {}
        }
    }
}

/// Waits for the container to exit and returns its exit code, `None` when the container is gone.
/// A failed wait is not an exit: it is logged and asked again after `WAIT_RETRY`.
async fn exit_code(containers: &impl Containers, container: &str, server_id: &str) -> Option<i64> {
    loop {
        match containers.wait(container).await {
            Ok(code) => return Some(code),
            Err(ContainerError::NotFound) => return None,
            Err(e) => {
                tracing::warn!(%server_id, error = %e, "cannot wait for the container, asking again");
                sleep(WAIT_RETRY).await;
            }
        }
    }
}

/// The user a container runs as, as `uid:gid`, and the owner of the files the agent writes
/// for it. As root the agent hands both to the definition's `user`. Otherwise the container
/// runs as the agent's own user, who owns the files already.
fn run_as(user: (u32, u32)) -> (String, Option<(u32, u32)>) {
    let (uid, gid) = (rustix::process::geteuid(), rustix::process::getegid());
    if !uid.is_root() {
        return (format!("{}:{}", uid.as_raw(), gid.as_raw()), None);
    }
    (format!("{}:{}", user.0, user.1), Some(user))
}

/// Writes `text` to `relative` under `dir`, creating its directories.
/// The game writes into those directories too, so they and the file go to `owner` when given.
fn write_config(
    dir: &Path,
    relative: &Path,
    text: &str,
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    let chown = |path: &Path| match owner {
        Some((uid, gid)) => std::os::unix::fs::chown(path, Some(uid), Some(gid)),
        None => Ok(()),
    };
    let mut at = dir.to_path_buf();
    for part in relative.parent().into_iter().flat_map(Path::components) {
        at.push(part);
        match fs::create_dir(&at) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => chown(&at)?,
        }
    }
    let path = dir.join(relative);
    fs::write(&path, text)?;
    chown(&path)
}

/// True when a UDP socket can bind `port` on every address. The socket is closed at once.
fn udp_port_free(port: u16) -> bool {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
}

/// The name of the container the agent starts for a server.
fn container_name(server_id: &str) -> String {
    format!("gspawn-{server_id}")
}

/// What Docker knows the server's container as: the ID the record names, else the name.
/// Docker may have started a container that the record does not name yet, and it answers
/// to the name as it does to the ID.
fn container_of(record: &Record) -> String {
    let named = record.container_id.clone();
    named.unwrap_or_else(|| container_name(&record.summary.server_id))
}

/// `s-` and 12 random characters from `a-z0-9`, so the ID is safe in a file name.
fn new_server_id() -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut id = String::from("s-");
    id.extend((0..12).map(|_| CHARS[rand::random_range(0..CHARS.len())] as char));
    id
}

/// SHA-256 of label, game and config, as hex. Each part is prefixed with its length,
/// so two different requests never hash the same bytes.
fn request_digest(spawn: &Spawn) -> String {
    let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [&spawn.label, &spawn.game, &spawn.config] {
        sha.update(&(part.len() as u64).to_be_bytes());
        sha.update(part.as_bytes());
    }
    sha.finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn ended(state: &ServerState) -> bool {
    matches!(
        state,
        ServerState::Stopped | ServerState::Crashed | ServerState::Failed
    )
}

/// The state as the protocol names it, such as `starting`.
fn state_name(state: &ServerState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn unsaved(e: &io::Error) -> String {
    format!("cannot save the server record: {}", e.kind())
}

fn unknown_server() -> ProtocolError {
    error(ErrorCode::UnknownServer, "no server with this ID")
}

fn error(code: ErrorCode, message: impl Into<String>) -> ProtocolError {
    ProtocolError {
        code,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::{Call, FakeConsoles, FakeContainers, GAME};
    use super::*;
    use crate::containers::{LABEL_AGENT, LABEL_SERVER};
    use crate::store::Record;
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
            let containers = FakeContainers::new();
            let consoles = FakeConsoles::new();
            let servers = open(root.path(), max_servers, port_free, &containers, &consoles).await;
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
        async fn reopen(&mut self) -> Vec<ServerSummary> {
            let servers = open(
                self.root.path(),
                self.max_servers,
                self.port_free,
                &self.containers,
                &self.consoles,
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
        containers: &FakeContainers,
        consoles: &FakeConsoles,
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
        assert_eq!(spec.command, ["/bin/arena", "--port", "27960"]);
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
        let again = open(rig.root.path(), 4, |_| true, &rig.containers, &rig.consoles).await;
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
}
