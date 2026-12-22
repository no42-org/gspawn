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
use crate::packages::{self, Definition, Registries, ResolveError, SettingRefusal};
use crate::printable::printable;
use crate::store::{Packaged, Record, Store};
use futures_util::FutureExt;
use gspawn_protocol::{
    EndReason, ErrorCode, Event, ProtocolError, ServerState, ServerStatus, ServerSummary, Spawn,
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
mod retention;
#[cfg(test)]
mod tests;

use reconcile::{Found, Plan};
use retention::Retention;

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
/// How long the listing of the packages on the box may take. A hello waits for it.
const PACKAGES_TIMEOUT: Duration = Duration::from_secs(5);
/// Events a slow receiver may fall behind before it misses some.
const EVENT_BACKLOG: usize = 256;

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
    /// server claims it. A live server whose record holds no definition this agent can read,
    /// and whose container may run, is listed as `unmanaged` under its own ID, and its record
    /// is left as it is. Publishes no events: the first `attach` carries the result.
    /// When Docker cannot list containers, a `starting` or `ready` server is not ended on that
    /// evidence. Its task asks Docker again until it gets an answer.
    /// A server that carries on is saved with the current address.
    /// A server found again is handled by the definition its record holds, so it needs
    /// neither the image nor Docker's answer about it.
    /// A spawn may name a package below one of `registries`.
    pub async fn open(
        options: ServersOptions,
        registries: Registries,
        store: Store,
        containers: C,
        consoles: K,
    ) -> Servers<C, K> {
        let port_free = udp_port_free;
        Self::with_port_check(options, registries, store, containers, consoles, port_free).await
    }

    /// `open`, with `port_free` in place of the UDP bind that tells whether a port is free on the box.
    pub(crate) async fn with_port_check(
        options: ServersOptions,
        registries: Registries,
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
            registries,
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
        for plan in reconcile::plan(records, listing.as_deref()) {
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
                    definition,
                    port,
                } => {
                    // `--advertise-addr` may have changed. That is no state change, so no event.
                    let address = Some(shared.options.address.clone());
                    if record.summary.address != address {
                        record.summary.address = address;
                        save(&record);
                    }
                    let console = shared
                        .consoles
                        .open(definition.console, port, &record.password);
                    let console = Arc::new(console);
                    let (stop, stop_asked) = watch::channel(false);
                    let life = Life {
                        shared: Arc::clone(&shared),
                        record: record.clone(),
                        config: String::new(),
                        settings: BTreeMap::new(),
                        stop: stop_asked,
                    };
                    let game = Game {
                        definition: *definition,
                        console: Arc::clone(&console),
                    };
                    lives.push((life, found, game));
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
                claimed_port: None,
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
        for (life, found, game) in lives {
            life.launch(|life| life.resume(found, game));
        }
        for (server_id, container, stop, kept) in unmanaged {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                shared
                    .watch_unmanaged(&server_id, &container, stop, kept)
                    .await;
            });
        }
        retention::start_sweeping(&shared);
        Servers { shared }
    }

    /// Starts a server and returns its ID at once, in `fetching` and without a port.
    /// Progress arrives as events. The package, its settings and the port are checked in
    /// `fetching`, and a failed check ends the server as `failed`.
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
            let live = table.values().filter(|e| !ended(&e.record.summary.state));
            let max_servers = shared.options.max_servers;
            if live.count() >= max_servers as usize {
                let message = format!("the agent runs its limit of {max_servers} servers");
                return Err(error(ErrorCode::ServerLimit, message));
            }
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
                    port: None,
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
                package: None,
            };
            shared.store.save(&record).map_err(|e| {
                let message = format!("cannot save the server record: {}", e.kind());
                error(ErrorCode::Internal, message)
            })?;
            let (stop, stop_asked) = watch::channel(false);
            table.insert(
                server_id,
                Entry {
                    record: record.clone(),
                    claimed_port: None,
                    console: None,
                    stop,
                    retention: None,
                },
            );
            shared.publish(&record.summary);
            Life {
                shared: Arc::clone(shared),
                record,
                config: spawn.config,
                settings: spawn.settings,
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

    /// The name of each package on the box below a trusted prefix whose definition is valid,
    /// as a spawn names it, sorted and without repeats. Asks Docker each time.
    /// Empty when Docker fails or takes longer than `PACKAGES_TIMEOUT`, which is logged.
    pub async fn packages(&self) -> Vec<String> {
        let shared = &self.shared;
        let listed = tokio::time::timeout(PACKAGES_TIMEOUT, shared.containers.packaged()).await;
        let images = match listed {
            Ok(Ok(images)) => images,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot list the packages on the box");
                return Vec::new();
            }
            Err(_) => {
                tracing::warn!("Docker did not list the packages on the box in time");
                return Vec::new();
            }
        };
        let mut names: Vec<String> = (images.iter())
            .filter(|(_, definition)| Definition::parse(definition).is_ok())
            .filter_map(|(image, _)| shared.registries.package_of(image))
            .map(str::to_owned)
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

/// What the servers' tasks and the public methods share.
struct Shared<C: Containers, K: Consoles> {
    options: ServersOptions,
    registries: Registries,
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
    /// The port a server in `fetching` has claimed and not yet committed with `starting`.
    /// No other server takes it.
    claimed_port: Option<u16>,
    /// The console of a managed server once it has a port.
    console: Option<Arc<T>>,
    /// Sending true asks the server's task to stop.
    stop: watch::Sender<bool>,
    /// `None` while the server has not ended.
    retention: Option<Retention>,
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

    /// Takes a port of the definition's range for the server of `record`, and opens the
    /// server's console on it. The first port that no live server holds and that is free on
    /// the box wins. The claim and the console go into the server's table entry in the same
    /// step, under the lock, so no other server can take the port. The entry's record is left
    /// as last committed, so nothing shows the port before the caller commits it with the
    /// change to `starting`.
    /// `None` when every port of the range is taken.
    fn claim_port(
        &self,
        record: &Record,
        definition: &Definition,
    ) -> Option<(u16, Arc<K::Console>)> {
        let mut table = self.lock();
        let held = |port: u16| {
            let holds = |e: &&Entry<K::Console>| {
                e.record.summary.port == Some(port) || e.claimed_port == Some(port)
            };
            (table.values()).any(|e| !ended(&e.record.summary.state) && holds(&e))
        };
        let port =
            (definition.ports.clone()).find(|&port| !held(port) && (self.port_free)(port))?;
        let console = self
            .consoles
            .open(definition.console, port, &record.password);
        let console = Arc::new(console);
        if let Some(entry) = table.get_mut(&record.summary.server_id) {
            entry.claimed_port = Some(port);
            entry.console = Some(Arc::clone(&console));
        }
        Some((port, console))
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
    /// waiting `stop`. A server whose definition the agent cannot read has a `kept` record.
    /// It is not dropped: it ends as the server that record describes, and stays listed as
    /// ended.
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
}

/// One server's task. It alone changes the server's record.
struct Life<C: Containers, K: Consoles> {
    shared: Arc<Shared<C, K>>,
    record: Record,
    /// The broker's config text. Written into the server directory when the server starts.
    /// Empty for a server found again after a restart, which is never started a second time.
    config: String,
    /// The spawn's settings. Empty for a server found again after a restart.
    settings: BTreeMap<String, String>,
    /// Turns true when a stop is asked for. Dropped when the task ends, which tells `stop`.
    stop: watch::Receiver<bool>,
}

/// What a server with a port runs: its package's definition and its console.
struct Game<T> {
    definition: Definition,
    console: Arc<T>,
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
    async fn resume(mut self, found: Option<Found>, game: Game<K::Console>) {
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
        let shared = Arc::clone(&self.shared);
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
        let end = self.start().await;
        self.end(end).await;
    }

    /// Finds the package and reads its definition, pulling the image when the box lacks it.
    /// Checks the settings, takes a port, starts the container and watches it until the
    /// server ends.
    async fn start(&mut self) -> End {
        let shared = Arc::clone(&self.shared);
        let package = &self.record.summary.game;
        let resolved = tokio::select! {
            biased;
            () = asked_to_stop(&mut self.stop) => None,
            resolved = packages::resolve(&shared.containers, &shared.registries, package) => {
                Some(resolved)
            }
        };
        let package = match resolved {
            Some(Ok(package)) => package,
            Some(Err(ResolveError::NotFound(message))) => {
                return End::failed(EndReason::ImagePullFailed, message, None);
            }
            Some(Err(ResolveError::NoDefinition(message))) => {
                return End::failed(EndReason::NoDefinition, message, None);
            }
            // No container exists yet, so dropping the pull is the whole stop.
            None => return self.stopped_before_start(),
        };
        // A stop may have arrived while the pull finished, and the start below is not
        // raced against one.
        if *self.stop.borrow() {
            return self.stopped_before_start();
        }
        let definition = package.definition;
        // `command` refuses the same settings on every port. They are checked before a port
        // is taken, so a spawn the package never takes is not told that its ports are taken.
        if let Err(refusal) = definition.command(*definition.ports.start(), &self.settings) {
            return End::failed(EndReason::SettingNotAllowed, setting_refused(refusal), None);
        }
        let Some((port, console)) = shared.claim_port(&self.record, &definition) else {
            let (first, last) = (definition.ports.start(), definition.ports.end());
            let message = format!("every port from {first} to {last} is taken");
            return End::failed(EndReason::NoFreePort, message, None);
        };
        let command =
            (definition.command(port, &self.settings)).expect("the settings were checked");
        let image = package.image_id.clone();
        self.record.summary.port = Some(port);
        self.record.package = Some(Packaged {
            image: package.image,
            image_id: package.image_id,
            definition: package.definition_text,
        });
        self.record.summary.state = ServerState::Starting;
        if let Err(e) = self.shared.commit(&self.record) {
            // Nothing showed the port or the package, so the end shows neither.
            self.record.summary.port = None;
            self.record.package = None;
            return End::failed(EndReason::StartFailed, unsaved(&e), None);
        }
        let game = Game {
            definition,
            console,
        };
        let spec = match self.prepare(&game.definition, image, command) {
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
        self.watch(&game, &container, true).await
    }

    /// The end of a server that was asked to stop before it had a container.
    fn stopped_before_start(&mut self) -> End {
        self.record.stop_requested = true;
        End::stopped()
    }

    /// Writes the server directory, the broker's config and the agent's secret file,
    /// and describes the container, which runs `command` from the image with the ID `image`.
    /// The error is a message for the broker.
    fn prepare(
        &mut self,
        definition: &Definition,
        image: String,
        command: Vec<String>,
    ) -> Result<ContainerSpec, String> {
        let server_id = &self.record.summary.server_id;
        let (user, owner) = run_as(definition.user);
        let store = &self.shared.store;
        let dir = store
            .server_dir(server_id, owner)
            .map_err(|e| format!("cannot create the server directory: {}", e.kind()))?;
        // The config text is a secret, so it is dropped once it is written.
        let config = std::mem::take(&mut self.config);
        write_config(&dir, &definition.config_path, &config, owner)
            .map_err(|e| format!("cannot write the server config: {}", e.kind()))?;
        let secret = store
            .write_secret(
                server_id,
                &definition.agent_config(&self.record.password),
                owner,
            )
            .map_err(|e| format!("cannot write the console password file: {}", e.kind()))?;
        Ok(ContainerSpec {
            name: container_name(server_id),
            image,
            command,
            user,
            labels: vec![
                (LABEL_AGENT.into(), self.shared.options.agent_id.clone()),
                (LABEL_SERVER.into(), server_id.clone()),
            ],
            mounts: vec![
                Mount {
                    host: dir,
                    container: definition.data_dir.clone(),
                    read_only: false,
                },
                Mount {
                    host: secret,
                    container: definition.agent_config_mount.clone(),
                    read_only: true,
                },
            ],
        })
    }

    /// Watches a server whose container runs until the server ends.
    /// With `probing`, the server is `starting` and has `START_TIMEOUT` to answer its console.
    async fn watch(&mut self, game: &Game<K::Console>, container: &str, probing: bool) -> End {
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
                () = probe(&*game.console, &game.definition.ready_command) => Probe::Ready,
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
        game: &Game<K::Console>,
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
                let _ = game.console.command(&game.definition.quit_command).await;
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

/// SHA-256 of label, game, config, and each setting's name and value, as hex.
/// Each part is prefixed with its length, so two different requests never hash the same bytes.
fn request_digest(spawn: &Spawn) -> String {
    let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
    let mut add = |part: &str| {
        sha.update(&(part.len() as u64).to_be_bytes());
        sha.update(part.as_bytes());
    };
    for part in [&spawn.label, &spawn.game, &spawn.config] {
        add(part);
    }
    for (name, value) in &spawn.settings {
        // An empty part goes before each setting. It keeps the digests that earlier
        // versions stored valid.
        add("");
        add(name);
        add(value);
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

/// The message of a server whose settings its package does not take.
fn setting_refused(refusal: SettingRefusal) -> String {
    match refusal {
        SettingRefusal::Unknown(name) => format!("the game has no setting {name}"),
        SettingRefusal::BadValue(name) => {
            format!("the game does not admit that value for the setting {name}")
        }
    }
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
