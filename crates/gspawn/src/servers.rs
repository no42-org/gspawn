/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Every game server on this box, from spawn to its end.
//!
//! Each managed server has one task that owns its record and alone changes its state.
//! A stop request, the container's exit and the start timeout meet in that task's
//! `select!`, so they cannot interleave.

use crate::artifacts::Artifacts;
use crate::beneath::is_walk_too_large;
use crate::console::{Console, Consoles, console_error};
use crate::containers::{
    ContainerError, ContainerSpec, Containers, LABEL_AGENT, LABEL_SERVER, Mount,
};
use crate::hex::lower_hex;
use crate::logins::Logins;
use crate::packages::{self, Definition, Registries, ResolveError, SettingRefusal};
use crate::printable::printable;
use crate::store::{Record, StopReason, Store};
use crate::uploads::{MAX_UPLOADS, Sent, Uploads};
use futures_util::FutureExt;
use gspawn_protocol::{
    Artifact, EndReason, ErrorCode, Event, GameStatus, ProtocolError, RegistryLogin, Server,
    ServerState, ServerStatus, Spawn, UploadOutcome, UploadUrl,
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, watch};
use tokio::time::{Instant, MissedTickBehavior, sleep, sleep_until};
use url::Url;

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
/// The most log lines kept from a container that ended, and the lines a `logs` request
/// gets when it names no number.
pub const LOG_TAIL_LINES: usize = 50;

/// The most line text a `logs` request gets, in bytes.
const LOGS_BYTES: usize = 256 << 10;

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
    /// The address players use. Reported in the status of every managed server.
    pub address: String,
    /// How long an ended server stays listed and keeps its files, counted while the
    /// agent runs.
    pub keep_ended: Duration,
    /// Sends the artifacts an `upload` asks for.
    pub uploads: Uploads,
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
    /// and whose container may run, is listed as `unmanaged` under its own name, and its record
    /// is left as it is. An exited container with this agent's label that no record claims
    /// is removed, unless its server label names a record this agent cannot read: it holds
    /// that server's only log. Publishes no events: the first `attach` carries the result.
    /// When Docker cannot list containers, a `starting` or `ready` server is not ended on that
    /// evidence. Its task asks Docker again until it gets an answer.
    /// A server that was in `fetching` starts again from there when its record still holds the
    /// broker's config. The server limit is not checked again for it.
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
        for file in &unreadable {
            tracing::warn!(file = %printable(file), "cannot read a server record");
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
            logins: Logins::new(registries.hosts()),
            registries,
            store,
            containers,
            consoles,
            port_free,
            table: Mutex::new(BTreeMap::new()),
            events: broadcast::channel(EVENT_BACKLOG).0,
        });
        // Tasks start once the table is whole, so none publishes while `open` runs.
        let (mut removals, mut lives, mut fetches, mut unmanaged) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        // A failed save leaves the old state on disk. The next start plans from it again.
        let save = |record: &Record| {
            if let Err(e) = shared.store.save(record) {
                let name = &record.server.spec.name;
                tracing::error!(server = %name, error = %e.kind(), "cannot save the server record");
            }
        };
        // `--advertise-addr` may have changed. That is no state change, so no event.
        let readdress = |record: &mut Record| {
            let address = Some(shared.options.address.clone());
            if record.server.status.address != address {
                record.server.status.address = address;
                save(record);
            }
        };
        let (plans, strays) = reconcile::plan(records, listing.as_deref(), &unreadable);
        for plan in plans {
            let (record, console, stop) = match plan {
                Plan::Ended {
                    mut record,
                    changed,
                    remove,
                } => {
                    // The server ended while the agent was away, or an earlier agent
                    // left a secret in place.
                    if changed || !record.password.is_empty() || record.config.is_some() {
                        shared.forget_secrets(&mut record);
                        save(&record);
                    }
                    removals.extend(remove.map(|c| (record.server.spec.name.clone(), c)));
                    (record, None, watch::channel(false).0)
                }
                Plan::Live {
                    mut record,
                    found,
                    definition,
                    port,
                } => {
                    readdress(&mut record);
                    let console = shared
                        .consoles
                        .open(definition.console, port, &record.password);
                    let console = Arc::new(console);
                    let (stop, stop_asked) = watch::channel(false);
                    let life = Life::new(Arc::clone(&shared), record.clone(), stop_asked);
                    let game = Game {
                        definition: *definition,
                        console: Arc::clone(&console),
                    };
                    lives.push((life, found, game));
                    (record, Some(console), stop)
                }
                Plan::Fetching { mut record } => {
                    readdress(&mut record);
                    let (stop, stop_asked) = watch::channel(false);
                    fetches.push(Life::new(Arc::clone(&shared), record.clone(), stop_asked));
                    (record, None, stop)
                }
                Plan::Unmanaged {
                    record,
                    container,
                    kept,
                } => {
                    let (stop, stop_asked) = watch::channel(false);
                    let name = record.server.spec.name.clone();
                    unmanaged.push((name, container, stop_asked, kept.map(|r| *r)));
                    (record, None, stop)
                }
            };
            let entry = Entry {
                // Not saved, so a restart starts the retention time over.
                retention: ended(&record.server.status.state).then(Retention::start),
                dropping: None,
                record,
                claimed_port: None,
                console,
                stop,
            };
            shared
                .lock()
                .insert(entry.record.server.spec.name.clone(), entry);
        }
        for (name, container) in removals {
            if let Err(e) = shared.remove_container(&name, Some(&container)).await {
                tracing::warn!(server = %name, error = %e, "cannot remove the container");
            }
        }
        for container in strays {
            let id = printable(&container);
            match shared.containers.remove(&container).await {
                Ok(()) => {
                    tracing::info!(container_id = %id, "removed an exited container that no record claims");
                }
                Err(e) => {
                    tracing::warn!(container_id = %id, error = %e,
                        "cannot remove an exited container that no record claims");
                }
            }
        }
        for (life, found, game) in lives {
            life.launch(|life| life.resume(found, game));
        }
        for life in fetches {
            life.launch(Life::run);
        }
        for (name, container, stop, kept) in unmanaged {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                shared.watch_unmanaged(&name, &container, stop, kept).await;
            });
        }
        retention::start_sweeping(&shared);
        Servers { shared }
    }

    /// Starts a server under the name of `spawn` and returns it at once, in `fetching` and
    /// without a port. Progress arrives as events. The package, its settings and the port are
    /// checked in `fetching`, and a failed check ends the server as `failed`.
    /// A name that a server holds answers by that server. One with the same spec is returned
    /// as it is now. One with another spec, and an `unmanaged` one, is `name_conflict`.
    /// A `failed` one is dropped with its container and its files, and the name is spawned
    /// again. When it cannot be dropped, the answer is `internal` and it stays listed.
    /// The server limit is checked before anything is dropped.
    pub async fn spawn(&self, spawn: Spawn) -> Result<Server, ProtocolError> {
        let shared = &self.shared;
        let digest = spec_digest(&spawn);
        // The drop of a failed server that this spawn runs.
        let mut dropping: Option<Dropping<'_, C, K>> = None;
        // Each round decides under one lock, so two spawns of one name make one server.
        // The lock is not held across an await, so a failed server is dropped in two rounds:
        // its container first, then, when the name still holds it, its files with the insert.
        // One spawn at a time drops a failed server. Others wait for that drop to end, then
        // decide again.
        let (record, stop) = loop {
            let dropped = dropping.as_ref().map(|d| &d.stop);
            match shared.place(&spawn, &digest, dropped)? {
                Placed::Taken(server) => return Ok(server),
                Placed::New(record, stop) => break (*record, stop),
                Placed::Drop(stop, container, done) => {
                    let drop = Dropping {
                        shared,
                        name: &spawn.name,
                        stop,
                        _done: done,
                    };
                    let removed = shared.remove_ended_container(
                        &spawn.name,
                        &drop.stop,
                        container.as_deref(),
                    );
                    if !removed.await {
                        return Err(cannot_drop());
                    }
                    dropping = Some(drop);
                }
                Placed::Wait(mut mark) => while mark.changed().await.is_ok() {},
            }
        };
        // The new server holds the name, so waiting spawns answer by it.
        drop(dropping);
        let server = record.server.clone();
        Life::new(Arc::clone(shared), record, stop).launch(Life::run);
        Ok(server)
    }

    /// Stops a server in any state. Returns when it has ended. An ended server is left as it is.
    /// An `unmanaged` server is dropped from the list once its container has exited, unless
    /// the agent has its record. Then it stays listed as ended.
    /// `timeout` when the server has not ended `STOP_TIMEOUT` after the stop was asked for,
    /// or `STOP_GRACE` plus `STOP_TIMEOUT` for a ready server. The stop goes on.
    /// `internal` when the server has not ended but nothing in the agent watches it.
    pub async fn stop(&self, name: &str) -> Result<(), ProtocolError> {
        let (stop, patience) = match self.shared.lock().get(name) {
            Some(entry) => {
                let ready = entry.record.server.status.state == ServerState::Ready;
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
        // A spawn may have put a new server under the name since. Nobody asked that one to stop.
        let table = self.shared.lock();
        match table.get(name).filter(|e| e.stop.same_channel(&stop)) {
            Some(entry) if !ended(&entry.record.server.status.state) => Err(error(
                ErrorCode::Internal,
                "the server has not ended and the agent does not watch it",
            )),
            _ => Ok(()),
        }
    }

    /// Deletes an ended server now, with its container, its files and its place in the list.
    /// Sends no event. Returns when the server is gone, which can take up to `STOP_TIMEOUT`
    /// while the server's task finishes its end.
    /// `unknown_server` for a name no server holds. `not_ready` for a server that has not
    /// ended. `internal` when its container or its files cannot be removed, and then the
    /// server stays listed as it was.
    pub async fn purge(&self, name: &str) -> Result<(), ProtocolError> {
        let shared = &self.shared;
        // Each round decides under one lock. A marked server is being removed by the sweep, or
        // dropped by a spawn or another purge. That can leave it in place, take it out, or put
        // a new server under the name. So the purge waits for the mark to close, then decides
        // again.
        let (dropping, container) = loop {
            let mut mark = {
                let mut table = shared.lock();
                let entry = table.get_mut(name).ok_or_else(unknown_server)?;
                let state = &entry.record.server.status.state;
                if !ended(state) {
                    let message = format!("the server is {}", state_name(state));
                    return Err(error(ErrorCode::NotReady, message));
                }
                match &entry.dropping {
                    Some(mark) => mark.clone(),
                    None => {
                        let container = entry.record.container_id.clone();
                        break (Dropping::mark(shared, name, entry), container);
                    }
                }
            };
            while mark.changed().await.is_ok() {}
        };
        let removed = shared.remove_ended_container(name, &dropping.stop, container.as_deref());
        if !removed.await {
            let message = "cannot remove the container of the server";
            return Err(error(ErrorCode::Internal, message));
        }
        // Under the lock, because the files are named after the server. The mark kept the
        // name with this server, and the check makes sure the files removed are its own.
        let dropped = {
            let mut table = shared.lock();
            let ours = table
                .get(name)
                .is_some_and(|e| e.stop.same_channel(&dropping.stop));
            if ours {
                shared.drop_ended(&mut table, name)
            } else {
                Ok(())
            }
        };
        // Takes the table lock, so it goes after the lock above.
        drop(dropping);
        dropped.map_err(|e| {
            tracing::warn!(server = %name, error = %e.kind(), "cannot remove the files of a purged server");
            let message = format!("cannot remove the files of the server: {}", e.kind());
            error(ErrorCode::Internal, message)
        })
    }

    /// Runs one console command on a ready server and returns its output.
    pub async fn command(&self, name: &str, command: &str) -> Result<String, ProtocolError> {
        let console = self.shared.ready_console(name)?;
        console.command(command).await.map_err(console_error)
    }

    /// Reads the status of a ready server.
    pub async fn status(&self, name: &str) -> Result<GameStatus, ProtocolError> {
        let console = self.shared.ready_console(name)?;
        console.status().await.map_err(console_error)
    }

    /// The last `lines` lines of a server's log, oldest first, each made printable.
    /// At most 256 KiB of line text: the oldest lines are left out to fit.
    /// Works in every state. While the server has not ended and its record names its
    /// container, they come from Docker. Otherwise, and when Docker no longer knows that
    /// container, they come from the server log the agent saved at the end. Empty when
    /// there is neither, as for a server in `fetching`. Never the lines of another server.
    /// `internal` when Docker fails for another reason than not knowing the container, or
    /// the server log cannot be read.
    pub async fn logs(&self, name: &str, lines: usize) -> Result<Vec<String>, ProtocolError> {
        let (has_ended, container) = {
            let table = self.shared.lock();
            let record = &table.get(name).ok_or_else(unknown_server)?.record;
            (
                ended(&record.server.status.state),
                record.container_id.clone(),
            )
        };
        let mut from_docker = None;
        if !has_ended {
            // Not the container's name: a leftover container of an earlier server can hold it.
            let Some(container) = container else {
                return Ok(Vec::new());
            };
            match self.shared.containers.log_tail(&container, lines).await {
                Ok(lines) => from_docker = Some(lines),
                // The server may have ended since, and its container be removed.
                Err(ContainerError::NotFound) => {}
                Err(e) => {
                    let message = format!("cannot read the container log: {e}");
                    return Err(error(ErrorCode::Internal, message));
                }
            }
        }
        let mut tail = match from_docker {
            Some(tail) => tail,
            None => self.shared.store.log_tail(name, lines).map_err(|e| {
                let message = format!("cannot read the server log: {}", e.kind());
                error(ErrorCode::Internal, message)
            })?,
        };
        let mut size = 0;
        let fit = (tail.iter().rev())
            .take_while(|line| {
                size += line.len();
                size <= LOGS_BYTES
            })
            .count();
        tail.drain(..tail.len() - fit);
        Ok(tail)
    }

    /// The files an ended server left, as `Artifacts::list` gives them: the first 256 by name,
    /// each hashed now, and whether more matched. The globs come from the definition the
    /// server started with. A record without one this agent can read lists only the server log.
    /// `unknown_server` for a name no server holds, and also when a purge and a spawn put
    /// another server under the name while the files were read. `not_ready` for a server that
    /// has not ended. `internal` when a file cannot be read, or the server's directory is too
    /// deep or holds too many entries.
    pub async fn artifacts(&self, name: &str) -> Result<(Vec<Artifact>, bool), ProtocolError> {
        let files = self.shared.ended_files(name)?;
        let failed = match self.shared.read_ended(name, files, Artifacts::list).await? {
            Ok(listing) => return Ok(listing),
            Err(e) => read_failure(&e),
        };
        tracing::warn!(server = %name, error = %failed, "cannot list the artifacts");
        let message = format!("cannot list the artifacts: {failed}");
        Err(error(ErrorCode::Internal, message))
    }

    /// Starts to send the artifact `artifact` of the ended server `name` to `url` with one HTTP
    /// PUT, and returns at once. When the transfer ends, one `upload_done` event says how.
    /// The file stays open for the transfer, so a purge or the sweep meanwhile does not cut it.
    /// The checks, in this order: `unknown_server` for a name no server holds, `not_ready` for a
    /// server that has not ended, `bad_request` for a URL that is not http or https,
    /// `unknown_artifact` for a name the listing would not return now, and `busy` while
    /// `MAX_UPLOADS` uploads run. `unknown_server` also when a purge and a spawn put another
    /// server under the name meanwhile. `internal` when the files cannot be read.
    pub async fn upload(
        &self,
        name: &str,
        artifact: &str,
        url: &UploadUrl,
    ) -> Result<(), ProtocolError> {
        let files = self.shared.ended_files(name)?;
        let url = Url::parse(url.as_str())
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or_else(|| error(ErrorCode::BadRequest, "url must be an http or https URL"))?;
        let wanted = artifact.to_owned();
        let read = move |artifacts: &Artifacts| artifacts.open(&wanted);
        let opened = match self.shared.read_ended(name, files, read).await? {
            Ok(Some(opened)) => opened,
            Ok(None) => {
                let message = "the server has no artifact of this name";
                return Err(error(ErrorCode::UnknownArtifact, message));
            }
            Err(e) => {
                let failed = read_failure(&e);
                tracing::warn!(server = %name, error = %failed, "cannot open an artifact");
                let message = format!("cannot open the artifact: {failed}");
                return Err(error(ErrorCode::Internal, message));
            }
        };
        let Some(slot) = self.shared.options.uploads.slot() else {
            let message = format!("{MAX_UPLOADS} uploads run already");
            return Err(error(ErrorCode::Busy, message));
        };
        let events = self.shared.events.clone();
        let (name, artifact) = (name.to_owned(), artifact.to_owned());
        tokio::spawn(async move {
            let outcome = match slot.send(url, opened).await {
                Ok(Sent { size_bytes, sha256 }) => {
                    tracing::info!(server = %name, %artifact, size_bytes, "an upload is done");
                    UploadOutcome::Sent { size_bytes, sha256 }
                }
                Err(error) => {
                    tracing::warn!(server = %name, %artifact, %error, "an upload failed");
                    UploadOutcome::Failed { error }
                }
            };
            // No receiver is not an error: nobody is attached.
            let _ = events.send(Event::UploadDone {
                name,
                artifact,
                outcome,
            });
        });
        Ok(())
    }

    /// Takes the registry logins of a welcome. They replace the earlier ones.
    /// A server waits to pull its image until the first welcome of this process.
    pub fn welcomed(&self, logins: Vec<RegistryLogin>) {
        self.shared.logins.welcomed(logins);
    }

    /// The hosts the agent holds a registry login for, sorted.
    pub fn login_hosts(&self) -> Vec<String> {
        self.shared.logins.hosts()
    }

    /// The trusted prefixes, as the owner wrote them, in order.
    pub fn trusted_prefixes(&self) -> Vec<String> {
        self.shared.registries.prefixes().to_vec()
    }

    /// All servers now, and every state change after this moment, taken in one step.
    pub fn attach(&self) -> (Vec<Server>, broadcast::Receiver<Event>) {
        let table = self.shared.lock();
        let servers = table.values().map(|e| e.record.server.clone()).collect();
        (servers, self.shared.events.subscribe())
    }

    /// The name of each package a spawn can run without a pull, as a spawn names it, sorted
    /// and without repeats. Asks Docker each time.
    /// Empty when Docker fails or takes longer than `PACKAGES_TIMEOUT`, which is logged.
    pub async fn packages(&self) -> Vec<String> {
        let shared = &self.shared;
        let runnable = packages::runnable(&shared.containers, &shared.registries);
        match tokio::time::timeout(PACKAGES_TIMEOUT, runnable).await {
            Ok(Ok(names)) => names,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot list the packages on the box");
                Vec::new()
            }
            Err(_) => {
                tracing::warn!("Docker did not list the packages on the box in time");
                Vec::new()
            }
        }
    }
}

/// What the servers' tasks and the public methods share.
struct Shared<C: Containers, K: Consoles> {
    options: ServersOptions,
    registries: Registries,
    /// The broker's registry logins. A pull waits until the first welcome brings them.
    logins: Logins,
    store: Store,
    containers: C,
    consoles: K,
    port_free: fn(u16) -> bool,
    /// Every server by name. A change is saved, shown here and published under this lock,
    /// so `attach` finds each change either in its list or in its stream.
    table: Mutex<Table<K::Console>>,
    events: broadcast::Sender<Event>,
}

/// The files of one ended server, as the artifact requests read them.
struct EndedFiles {
    artifacts: Artifacts,
    /// The `stop` sender of that server, which tells it from a later one of the same name.
    stop: watch::Sender<bool>,
}

/// Every server by name.
type Table<T> = BTreeMap<String, Entry<T>>;

/// One server as the table shows it.
struct Entry<T> {
    /// The record as last committed. The server's task owns the working copy.
    record: Record,
    /// The port the server claimed, set once and kept for the server's life.
    /// No other live server takes it.
    claimed_port: Option<u16>,
    /// The console of a managed server once it has a port.
    console: Option<Arc<T>>,
    /// Sending true asks the server's task to stop. It closes once that task is over.
    /// Each server has its own, so it tells one server from another of the same name.
    stop: watch::Sender<bool>,
    /// `None` while the server has not ended.
    retention: Option<Retention>,
    /// Set while a spawn drops this failed server, while a purge drops this ended server, or
    /// while the sweep removes the container of this ended server. It closes when that ends.
    dropping: Option<watch::Receiver<()>>,
}

impl<C: Containers, K: Consoles> Shared<C, K> {
    fn lock(&self) -> MutexGuard<'_, Table<K::Console>> {
        // A panic elsewhere leaves the table whole, because each change is one assignment.
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Saves the record, then shows its server in the table and publishes it if it changed.
    /// A change that cannot be saved is neither shown nor published, with one exception:
    /// an end is reported whatever the disk says, because the server has ended.
    fn commit(&self, record: &Record) -> io::Result<()> {
        let server = &record.server;
        let state = &server.status.state;
        let mut table = self.lock();
        let saved = self.store.save(record);
        if let Err(e) = &saved {
            let name = &server.spec.name;
            tracing::error!(server = %name, error = %e.kind(), "cannot save the server record");
            if !ended(state) {
                return saved;
            }
        }
        if let Some(entry) = table.get_mut(&server.spec.name) {
            let changed = entry.record.server != *server;
            entry.record = record.clone();
            if ended(state) {
                entry.retention.get_or_insert_with(Retention::start);
            }
            if changed {
                self.publish(server);
            }
        }
        saved
    }

    /// Decides a spawn under one lock of the table, by the server its name holds, as
    /// `Placed` says. A new server is saved, listed and published before the lock goes.
    /// A server log left under the name is deleted before, so the new server never shows it.
    /// A failed server is dropped by one spawn at a time, which marks its entry. Another spawn
    /// of the name gets `Placed::Wait` while the mark is there.
    /// `dropped` is the `stop` sender of the failed server whose container the caller has
    /// removed. When the name still holds that server, its files go and the new server takes
    /// its place in the same step.
    fn place(
        &self,
        spawn: &Spawn,
        digest: &str,
        dropped: Option<&watch::Sender<bool>>,
    ) -> Result<Placed, ProtocolError> {
        let mut table = self.lock();
        if let Some(entry) = table.get(&spawn.name) {
            let server = &entry.record.server;
            let ours = dropped.is_some_and(|d| d.same_channel(&entry.stop));
            match server.status.state {
                ServerState::Failed => {}
                ServerState::Unmanaged => return Err(name_taken_unmanaged()),
                _ if entry.record.spec_digest == digest => {
                    return Ok(Placed::Taken(server.clone()));
                }
                _ => return Err(name_taken()),
            }
            self.check_limit(&table)?;
            if !ours {
                if let Some(mark) = &entry.dropping {
                    return Ok(Placed::Wait(mark.clone()));
                }
                let (stop, container) = (entry.stop.clone(), entry.record.container_id.clone());
                let (done, mark) = watch::channel(());
                if let Some(entry) = table.get_mut(&spawn.name) {
                    entry.dropping = Some(mark);
                }
                return Ok(Placed::Drop(stop, container, done));
            }
            // Under the lock, because the files are named after the server. Removed later,
            // they could be the files of a server that another spawn made under the name.
            self.drop_ended(&mut table, &spawn.name).map_err(|e| {
                tracing::warn!(server = %spawn.name, error = %e.kind(),
                    "cannot remove the files of a failed server");
                cannot_drop()
            })?;
        } else {
            self.check_limit(&table)?;
        }
        // The lifetime counts from now.
        let deadline = match spawn.lifetime_secs() {
            0 => None,
            secs => Some(unix_now() + u64::from(secs)),
        };
        let record = Record {
            server: Server {
                spec: spawn.spec(),
                status: ServerStatus {
                    state: ServerState::Fetching,
                    address: Some(self.options.address.clone()),
                    port: None,
                    reason: None,
                    message: None,
                    exit_code: None,
                    log_tail: None,
                    container_id: None,
                },
            },
            spec_digest: digest.to_owned(),
            // Letters and digits only: the game's password line takes it as it is.
            password: Alphanumeric.sample_string(&mut rand::rng(), 24),
            container_id: None,
            stop_asked: None,
            deadline,
            package: None,
            config: Some(spawn.config.clone()),
        };
        // A server keeps the first log saved for it, so a log left under the name would be
        // taken for this server's. One stays when the record of an ended server became
        // unreadable. Under the lock, as the files of a dropped server are.
        self.store.remove_log(&spawn.name).map_err(|e| {
            let message = format!(
                "cannot delete the server log left under the name: {}",
                e.kind()
            );
            error(ErrorCode::Internal, message)
        })?;
        // After `drop_ended`, a failed save leaves the name free and sends no event for the
        // dropped server.
        self.store.save(&record).map_err(|e| {
            let message = format!("cannot save the server record: {}", e.kind());
            error(ErrorCode::Internal, message)
        })?;
        let (stop, stop_asked) = watch::channel(false);
        table.insert(
            spawn.name.clone(),
            Entry {
                record: record.clone(),
                claimed_port: None,
                console: None,
                stop,
                retention: None,
                dropping: None,
            },
        );
        self.publish(&record.server);
        Ok(Placed::New(Box::new(record), stop_asked))
    }

    /// `server_limit` when the live servers in `table` fill the agent's limit.
    fn check_limit(&self, table: &Table<K::Console>) -> Result<(), ProtocolError> {
        let live = table
            .values()
            .filter(|e| !ended(&e.record.server.status.state));
        let max_servers = self.options.max_servers;
        if live.count() >= max_servers as usize {
            let message = format!("the agent runs its limit of {max_servers} servers");
            return Err(error(ErrorCode::ServerLimit, message));
        }
        Ok(())
    }

    /// Waits until the task of the ended server `name`, whose table entry holds `stop`, is
    /// over, at most `STOP_TIMEOUT`, then removes the container that server may have left,
    /// as `remove_container` does with the `container_id` of its record.
    /// The task removes that container itself after it has published the end, and Docker
    /// refuses a second removal while the first one runs. False when either fails, which is
    /// logged.
    async fn remove_ended_container(
        &self,
        name: &str,
        stop: &watch::Sender<bool>,
        container_id: Option<&str>,
    ) -> bool {
        if tokio::time::timeout(STOP_TIMEOUT, stop.closed())
            .await
            .is_err()
        {
            tracing::warn!(server = %name, "the task of an ended server is not over");
            return false;
        }
        match self.remove_container(name, container_id).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(server = %name, error = %e, "cannot remove the container of an ended server");
                false
            }
        }
    }

    /// Takes a port of the definition's range for the server of `record`, and opens the
    /// server's console on it. The port the spec names, or else the first one that no live
    /// server holds or names and that is free on the box.
    /// The claim and the console go into the server's table entry in the same step, under the
    /// lock, so no other server can take the port. The entry's record is left as last
    /// committed, so nothing shows the port before the caller commits it with the change to
    /// `starting`.
    /// Without a port to take, returns how the server ends.
    fn claim_port(
        &self,
        record: &Record,
        definition: &Definition,
    ) -> Result<(u16, Arc<K::Console>), End> {
        let mut table = self.lock();
        let live = || (table.values()).filter(|e| !ended(&e.record.server.status.state));
        let held = |port: u16| {
            live()
                .any(|e| e.record.server.status.port == Some(port) || e.claimed_port == Some(port))
        };
        let free = |port: &u16| !held(*port) && (self.port_free)(*port);
        // A server that still waits for its image holds no port yet, and it can take no other
        // than the one its spec names.
        let named = |port: u16| live().any(|e| e.record.server.spec.port == Some(port));
        let (first, last) = (definition.ports.start(), definition.ports.end());
        let refuse = |reason, message| Err(End::failed(reason, message, None));
        let port = match record.server.spec.port {
            Some(port) if !definition.ports.contains(&port) => {
                let message = format!("the package takes ports from {first} to {last}, not {port}");
                return refuse(EndReason::PortNotAllowed, message);
            }
            // Another port would do no good: the broker may have given this one to players.
            Some(port) if !free(&port) => {
                return refuse(EndReason::PortTaken, format!("port {port} is taken"));
            }
            Some(port) => port,
            None => match (definition.ports.clone()).find(|port| !named(*port) && free(port)) {
                Some(port) => port,
                None => {
                    let message = format!("every port from {first} to {last} is taken");
                    return refuse(EndReason::NoFreePort, message);
                }
            },
        };
        let console = self
            .consoles
            .open(definition.console, port, &record.password);
        let console = Arc::new(console);
        if let Some(entry) = table.get_mut(&record.server.spec.name) {
            entry.claimed_port = Some(port);
            entry.console = Some(Arc::clone(&console));
        }
        Ok((port, console))
    }

    /// Makes the agent forget the secrets of a server that has ended: empties the console
    /// password and drops the broker's config in `record`, deletes the server's secret file,
    /// and deletes the broker's config file in the server directory. The config file stays
    /// when the record holds no definition this agent can read, which is logged.
    /// The caller saves the record.
    fn forget_secrets(&self, record: &mut Record) {
        record.password.clear();
        record.config = None;
        let name = &record.server.spec.name;
        if let Err(e) = self.store.remove_secret(name) {
            tracing::warn!(server = %name, error = %e.kind(), "cannot delete the secret file");
        }
        // A record without a package never got as far as writing the config file.
        let Some(package) = &record.package else {
            return;
        };
        match Definition::parse(&package.definition) {
            Ok(definition) => {
                if let Err(e) = self.store.remove_config(name, &definition.config_path) {
                    tracing::warn!(server = %name, error = %e, "cannot delete the config file");
                }
            }
            Err(reason) => {
                tracing::warn!(server = %name, %reason,
                    "the definition of the server does not parse, so the config file stays");
            }
        }
    }

    /// Ends a server whose task panicked: `failed` with `start_failed` before it was ready,
    /// `crashed` after. Its container is killed first, because nothing watches it any more
    /// and a `stop` of an ended server does nothing. Returns once the container has exited.
    /// A panic in the copy of the server log leaves the server without one, and it ends all
    /// the same.
    async fn end_abandoned(&self, name: &str) {
        let Some(mut record) = self.lock().get(name).map(|e| e.record.clone()) else {
            return;
        };
        if ended(&record.server.status.state) {
            return;
        }
        tracing::error!(server = %name, "the server's task failed, so the server is ended");
        let container = container_ref(&record);
        let mut exit = pin!(exit_code(&self.containers, &container, name));
        kill(&self.containers, &container, name, &mut exit).await;
        // The copy may be what panicked in the task. Then it panics again here.
        let kept = AssertUnwindSafe(self.keep_log(name, &container));
        if kept.catch_unwind().await.is_err() {
            tracing::error!(server = %name, "the copy of the server log failed");
        }
        let message = "the agent failed while it ran the server";
        End::lost(&record.server.status.state, message).write_into(&mut record.server.status);
        self.forget_secrets(&mut record);
        // `commit` logs a failed save, and an end is published all the same.
        let _ = self.commit(&record);
    }

    /// Saves the whole log of the server's `container` as the server log of `name`, unless
    /// the server has one already. A server keeps the first log saved for it.
    /// A failure is logged as a warning, and the server then has no server log.
    async fn keep_log(&self, name: &str, container: &str) {
        let path = self.store.log_path(name);
        if path.exists() {
            return;
        }
        if let Err(e) = self.containers.save_log(container, &path).await {
            tracing::warn!(server = %name, error = %e, "cannot save the server log");
        }
    }

    /// Removes the container that the ended server `name` may have left: `container_id` when
    /// its record names one, else the container of the server's name. Saves the log of the
    /// container the record names first, as `keep_log` does. A container the record does not
    /// name may be a leftover of an earlier server under the name, so its log is not saved.
    async fn remove_container(
        &self,
        name: &str,
        container_id: Option<&str>,
    ) -> Result<(), ContainerError> {
        let container = match container_id {
            Some(container) => {
                self.keep_log(name, container).await;
                container.to_owned()
            }
            None => container_name(name),
        };
        self.containers.remove(&container).await
    }

    /// Logs and sends one `server_state` event. The message of an end is printable already.
    fn publish(&self, server: &Server) {
        let status = &server.status;
        tracing::info!(server = %server.spec.name, state = ?status.state,
            reason = ?status.reason, message = status.message.as_deref(), "server state");
        // No receiver is not an error: nobody is attached.
        let _ = self.events.send(Event::ServerState {
            server: server.clone(),
        });
    }

    /// The files of the ended server `name`, found under the lock.
    /// `unknown_server` for a name no server holds. `not_ready` for a server that has not ended.
    fn ended_files(&self, name: &str) -> Result<EndedFiles, ProtocolError> {
        let table = self.lock();
        let entry = table.get(name).ok_or_else(unknown_server)?;
        let record = &entry.record;
        let state = &record.server.status.state;
        if !ended(state) {
            let message = format!("the server is {}", state_name(state));
            return Err(error(ErrorCode::NotReady, message));
        }
        let globs = (record.package.as_ref())
            .and_then(|p| Definition::parse(&p.definition).ok())
            .map(|definition| definition.artifacts)
            .unwrap_or_default();
        let artifacts = Artifacts::new(
            self.store.server_dir(name),
            self.store.log_path(name),
            globs,
        );
        Ok(EndedFiles {
            artifacts,
            stop: entry.stop.clone(),
        })
    }

    /// Runs `read` on `files` off the async threads, without a mark that would hold off a
    /// purge. So a purge and a spawn can put another server under `name` meanwhile, and what
    /// `read` saw may belong to that one: then `unknown_server`, as the server read is gone.
    /// `internal` when the task that runs `read` fails.
    async fn read_ended<T: Send + 'static>(
        &self,
        name: &str,
        files: EndedFiles,
        read: impl FnOnce(&Artifacts) -> io::Result<T> + Send + 'static,
    ) -> Result<io::Result<T>, ProtocolError> {
        let artifacts = files.artifacts;
        let read = tokio::task::spawn_blocking(move || read(&artifacts)).await;
        let table = self.lock();
        let entry = table.get(name).filter(|e| e.stop.same_channel(&files.stop));
        if !entry.is_some_and(|e| ended(&e.record.server.status.state)) {
            return Err(unknown_server());
        }
        read.map_err(|_| error(ErrorCode::Internal, "the task that reads the files failed"))
    }

    /// The console of a ready server.
    fn ready_console(&self, name: &str) -> Result<Arc<K::Console>, ProtocolError> {
        let table = self.lock();
        let entry = table.get(name).ok_or_else(unknown_server)?;
        match (&entry.record.server.status.state, &entry.console) {
            (ServerState::Ready, Some(console)) => Ok(Arc::clone(console)),
            (state, _) => {
                let message = format!("the server is {}", state_name(state));
                Err(error(ErrorCode::NotReady, message))
            }
        }
    }

    /// Watches the unmanaged server `name` until its `container` has exited, then
    /// publishes how it ended and drops the server. A stop kills the container and ends in
    /// `stopped`. An exit of its own ends in `crashed`, with the exit code and no log tail.
    /// Leaves the container and its files alone. Dropping `stop` at the end tells every
    /// waiting `stop`. A server whose definition the agent cannot read has a `kept` record.
    /// It is not dropped: it ends as the server that record describes, and stays listed as
    /// ended.
    async fn watch_unmanaged(
        &self,
        name: &str,
        container: &str,
        mut stop: watch::Receiver<bool>,
        kept: Option<Record>,
    ) {
        let mut exit = pin!(exit_code(&self.containers, container, name));
        let exited = tokio::select! {
            biased;
            code = &mut exit => Some(code),
            // The table keeps the sender while the server is listed, so the channel stays open.
            _ = stop.wait_for(|asked| *asked) => None,
        };
        // The crash of an unmanaged server reports its exit code but no log tail.
        let (end, exit_code) = match exited {
            Some(code) => (End::crashed(None), code),
            None => {
                kill(&self.containers, container, name, &mut exit).await;
                (End::stopped(StopReason::Requested), None)
            }
        };
        if let Some(mut record) = kept {
            self.keep_log(name, container).await;
            end.write_into(&mut record.server.status);
            record.server.status.exit_code = exit_code;
            self.forget_secrets(&mut record);
            // `commit` logs a failed save, and an end is published all the same.
            let _ = self.commit(&record);
        } else if let Some(entry) = self.lock().remove(name) {
            let mut server = entry.record.server;
            end.write_into(&mut server.status);
            server.status.exit_code = exit_code;
            self.publish(&server);
        }
    }
}

/// One server's task. It alone changes the server's record.
struct Life<C: Containers, K: Consoles> {
    shared: Arc<Shared<C, K>>,
    record: Record,
    /// Turns true when a stop is asked for. Dropped when the task ends, which tells `stop`.
    stop: watch::Receiver<bool>,
    /// When the server reaches its lifetime. `None` for a server without a limit.
    deadline: Option<Instant>,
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
    /// The end of a server that stopped as asked, for `reason`.
    fn stopped(reason: StopReason) -> End {
        End {
            state: ServerState::Stopped,
            reason: Some(reason.into()),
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

    /// Writes this end into `status`.
    fn write_into(self, status: &mut ServerStatus) {
        status.state = self.state;
        status.reason = self.reason;
        status.message = self.message;
        status.exit_code = self.exit.as_ref().map(|e| e.code);
        status.log_tail = self.exit.map(|e| e.log_tail);
    }
}

/// What `Shared::place` made of a spawn.
enum Placed {
    /// The server the name holds answers the spawn as it is now.
    Taken(Server),
    /// A new server, saved, listed and published, with the receiver its task watches for a
    /// stop. The task is not launched yet. Boxed, because a record is large.
    New(Box<Record>, watch::Receiver<bool>),
    /// The name holds a failed server, whose table entry holds this `stop` sender and whose
    /// record names this container, if any. The caller drops it: it removes the container
    /// that server may have left, then places again. The entry is marked until the last sender, held by the caller, goes.
    Drop(watch::Sender<bool>, Option<String>, watch::Sender<()>),
    /// Another spawn or a purge drops the server of the name, or the sweep removes its
    /// container. Wait until this closes, then place again.
    Wait(watch::Receiver<()>),
}

/// The drop of a failed server that one spawn runs, the drop of an ended server that one purge
/// runs, or the removal of an ended server's container by the sweep. When it goes, on success,
/// on failure or in a panic, the mark leaves the server's entry if the entry is still there,
/// and every spawn or purge that waits on the mark decides again.
struct Dropping<'a, C: Containers, K: Consoles> {
    shared: &'a Shared<C, K>,
    name: &'a str,
    /// The `stop` sender of the marked server, which tells it from a later one.
    stop: watch::Sender<bool>,
    /// Dropped after the mark is cleared, which wakes the waiting spawns.
    _done: watch::Sender<()>,
}

impl<'a, C: Containers, K: Consoles> Dropping<'a, C, K> {
    /// Marks `entry`, the table entry of the server `name`, and returns the guard that
    /// clears the mark. The caller holds the table lock.
    fn mark(shared: &'a Shared<C, K>, name: &'a str, entry: &mut Entry<K::Console>) -> Self {
        let (done, mark) = watch::channel(());
        entry.dropping = Some(mark);
        Dropping {
            shared,
            name,
            stop: entry.stop.clone(),
            _done: done,
        }
    }
}

impl<C: Containers, K: Consoles> Drop for Dropping<'_, C, K> {
    fn drop(&mut self) {
        let mut table = self.shared.lock();
        if let Some(entry) = table.get_mut(self.name)
            && entry.stop.same_channel(&self.stop)
        {
            entry.dropping = None;
        }
    }
}

/// What ended the start probe.
enum Probe {
    Exited(Option<i64>),
    Stop(StopReason),
    Ready,
    TimedOut,
}

impl<C: Containers, K: Consoles> Life<C, K> {
    /// The task of the server of `record`, which stops when `stop` turns true or at the
    /// record's deadline. The deadline is read against the wall clock once, here. One that has
    /// passed is due at once.
    fn new(shared: Arc<Shared<C, K>>, record: Record, stop: watch::Receiver<bool>) -> Self {
        // A deadline too far out for an `Instant` is never reached.
        let deadline = record.deadline.and_then(|at| {
            let left = Duration::from_secs(at.saturating_sub(unix_now()));
            Instant::now().checked_add(left)
        });
        Life {
            shared,
            record,
            stop,
            deadline,
        }
    }

    /// Resolves once this server is to stop, with the reason: `requested` once a stop is asked
    /// for, `lifetime` at the deadline. A stop asked for wins when both hold.
    async fn asked_to_stop(&mut self) -> StopReason {
        let deadline = self.deadline;
        let lifetime = async move {
            match deadline {
                Some(at) => sleep_until(at).await,
                None => pending().await,
            }
        };
        tokio::select! {
            biased;
            // The table keeps the sender while the server is listed, so the channel stays open.
            _ = self.stop.wait_for(|asked| *asked) => StopReason::Requested,
            () = lifetime => StopReason::Lifetime,
        }
    }

    /// Runs `task` in the background as this server's task. A panic in it ends the server
    /// through `end_abandoned`. A `stop` waits until the task is over, panic or not.
    fn launch<F>(self, task: impl FnOnce(Self) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let shared = Arc::clone(&self.shared);
        let name = self.record.server.spec.name.clone();
        let watching = self.stop.clone();
        let task = task(self);
        tokio::spawn(async move {
            if AssertUnwindSafe(task).catch_unwind().await.is_err() {
                shared.end_abandoned(&name).await;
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
            Ok(Found::Stopping(container, reason)) => {
                let name = self.record.server.spec.name.clone();
                let mut exit = pin!(exit_code(&shared.containers, &container, &name));
                self.stop_container(&game, &container, &mut exit, false, reason)
                    .await
            }
        };
        self.end(end).await;
    }

    /// Lists the containers until Docker answers, waiting `WAIT_RETRY` before each try,
    /// and returns the container of this server.
    async fn list_again(&self) -> Option<String> {
        let name = &self.record.server.spec.name;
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
                    tracing::warn!(server = %name, error = %e, "cannot list the containers, asking again");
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
        // A copy, because the wait for a stop borrows all of `self`.
        let package = self.record.server.spec.package.clone();
        let resolved = tokio::select! {
            biased;
            reason = self.asked_to_stop() => Err(reason),
            resolved = packages::resolve(
                &shared.containers,
                &shared.registries,
                &shared.logins,
                &package,
            ) => {
                Ok(resolved)
            }
        };
        let package = match resolved {
            Ok(Ok(package)) => package,
            Ok(Err(ResolveError::NotFound(message))) => {
                return End::failed(EndReason::ImagePullFailed, message, None);
            }
            Ok(Err(ResolveError::NoDefinition(message))) => {
                return End::failed(EndReason::NoDefinition, message, None);
            }
            // No container exists yet, so dropping the pull is the whole stop.
            Err(reason) => return self.stopped_before_start(reason),
        };
        // A stop may have arrived while the pull finished, and the start below is not
        // raced against one. Only a runtime with several threads gets here with a stop.
        if *self.stop.borrow() {
            return self.stopped_before_start(StopReason::Requested);
        }
        let definition = package.definition;
        // The settings are checked before a port is taken, so a spawn the package never
        // takes is not told that its ports are taken.
        let command = match definition.command(&self.record.server.spec.settings) {
            Ok(command) => command,
            Err(refusal) => {
                return End::failed(EndReason::SettingNotAllowed, setting_refused(refusal), None);
            }
        };
        let (port, console) = match shared.claim_port(&self.record, &definition) {
            Ok(claimed) => claimed,
            Err(end) => return end,
        };
        let command = command.on(port);
        let image = package.packaged.image_id.clone();
        self.record.server.status.port = Some(port);
        self.record.package = Some(package.packaged);
        self.record.server.status.state = ServerState::Starting;
        // The config may hold a join password. From `starting` on a restart never starts the
        // server again, so only this task holds the text, until it is written.
        let config = self.record.config.take().unwrap_or_default();
        if let Err(e) = self.shared.commit(&self.record) {
            // Nothing showed the port or the package, so the end shows neither.
            self.record.server.status.port = None;
            self.record.package = None;
            return End::failed(EndReason::StartFailed, unsaved(&e), None);
        }
        let game = Game {
            definition,
            console,
        };
        let spec = match self.prepare(&game.definition, config, image, command) {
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
            let name = self.record.server.spec.name.clone();
            let mut exit = pin!(exit_code(&shared.containers, &container, &name));
            return self.fail_unsaved(&container, &mut exit, &e).await;
        }
        self.watch(&game, &container, true).await
    }

    /// The end of a server that was to stop, for `reason`, before it had a container.
    fn stopped_before_start(&mut self, reason: StopReason) -> End {
        self.record.stop_asked = Some(reason);
        End::stopped(reason)
    }

    /// Creates the server directory, writes the broker's `config` and the agent's secret file,
    /// and describes the container, which runs `command` from the image with the ID `image`.
    /// The error is a message for the broker. A directory left under the server's name is one.
    fn prepare(
        &self,
        definition: &Definition,
        config: String,
        image: String,
        command: Vec<String>,
    ) -> Result<ContainerSpec, String> {
        let name = &self.record.server.spec.name;
        let (user, owner) = run_as(definition.user);
        let store = &self.shared.store;
        let dir = store
            .create_server_dir(name, owner)
            .map_err(|e| format!("cannot create the server directory: {}", e.kind()))?;
        // `config` is taken by value, so the secret text is dropped once it is written.
        write_config(&dir, &definition.config_path, &config, owner)
            .map_err(|e| format!("cannot write the server config: {}", e.kind()))?;
        let secret = store
            .write_secret(name, &definition.agent_config(&self.record.password), owner)
            .map_err(|e| format!("cannot write the console password file: {}", e.kind()))?;
        Ok(ContainerSpec {
            name: container_name(name),
            image,
            command,
            user,
            labels: vec![
                (LABEL_AGENT.into(), self.shared.options.agent_id.clone()),
                (LABEL_SERVER.into(), name.clone()),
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
        let name = self.record.server.spec.name.clone();
        // One wait for the whole life of the container, so no exit falls between two states.
        let mut exit = pin!(exit_code(&shared.containers, container, &name));
        if probing {
            let deadline = Instant::now() + START_TIMEOUT;
            // An exit seen before the agent acted on a stop was not caused by the stop.
            let probe = tokio::select! {
                biased;
                code = &mut exit => Probe::Exited(code),
                reason = self.asked_to_stop() => Probe::Stop(reason),
                () = probe(&*game.console, &game.definition.ready_command) => Probe::Ready,
                () = sleep_until(deadline) => Probe::TimedOut,
            };
            match probe {
                Probe::Exited(code) => {
                    let exit = self.exit(container, code).await;
                    let message = "the container exited before the server was ready";
                    return End::failed(EndReason::ExitedBeforeReady, message, exit);
                }
                Probe::Stop(reason) => {
                    return self
                        .stop_container(game, container, &mut exit, false, reason)
                        .await;
                }
                Probe::TimedOut => {
                    let code = self.kill(container, &mut exit).await;
                    let exit = self.exit(container, code).await;
                    let message = "the server did not answer its console within 60 seconds";
                    return End::failed(EndReason::StartTimeout, message, exit);
                }
                Probe::Ready => {
                    self.record.server.status.state = ServerState::Ready;
                    if let Err(e) = shared.commit(&self.record) {
                        return self.fail_unsaved(container, &mut exit, &e).await;
                    }
                }
            }
        }
        let exited = tokio::select! {
            biased;
            code = &mut exit => Ok(code),
            reason = self.asked_to_stop() => Err(reason),
        };
        match exited {
            Ok(code) => End::crashed(self.exit(container, code).await),
            Err(reason) => {
                self.stop_container(game, container, &mut exit, true, reason)
                    .await
            }
        }
    }

    /// Stops a server whose container runs, for `reason`. A ready server is asked to quit and
    /// has `STOP_GRACE` to exit. Then, or at once for a starting server, the container is killed.
    async fn stop_container(
        &mut self,
        game: &Game<K::Console>,
        container: &str,
        exit: &mut (impl Future<Output = Option<i64>> + Unpin),
        ready: bool,
        reason: StopReason,
    ) -> End {
        self.record.stop_asked = Some(reason);
        self.record.server.status.state = ServerState::Stopping;
        // A stop goes on when the save fails.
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
                return End::stopped(reason);
            }
        }
        self.kill(container, exit).await;
        End::stopped(reason)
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
        let name = &self.record.server.spec.name;
        kill(&self.shared.containers, container, name, exit).await
    }

    /// The exit of a container that exited with `code`, with its log tail. `None` for no code.
    async fn exit(&self, container: &str, code: Option<i64>) -> Option<Exit> {
        let code = code?;
        let containers = &self.shared.containers;
        let log_tail = match containers.log_tail(container, LOG_TAIL_LINES).await {
            Ok(lines) => lines,
            Err(e) => {
                let name = &self.record.server.spec.name;
                tracing::warn!(server = %name, error = %e, "cannot read the container log");
                Vec::new()
            }
        };
        Some(Exit { code, log_tail })
    }

    /// Keeps the server log, records and publishes how the server ended, then removes its
    /// container. So a broker that sees the end can read the server log at once. A copy that
    /// failed is tried again before the removal.
    /// Dropping `self` at the end tells every waiting `stop` that the server has ended.
    async fn end(mut self, end: End) {
        if let Some(container) = &self.record.container_id {
            let name = &self.record.server.spec.name;
            self.shared.keep_log(name, container).await;
        }
        end.write_into(&mut self.record.server.status);
        self.shared.forget_secrets(&mut self.record);
        // `commit` logs a failed save, and an end is published all the same.
        // When a server ends in `fetching` and the save fails, the disk keeps the `fetching`
        // record with its config. The broker was told `failed`, and the next restart carries
        // on with the server.
        let _ = self.shared.commit(&self.record);
        let name = &self.record.server.spec.name;
        if let Some(container) = &self.record.container_id
            && let Err(e) = self.shared.remove_container(name, Some(container)).await
        {
            tracing::warn!(server = %name, error = %e, "cannot remove the container");
        }
    }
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
    name: &str,
    exit: &mut (impl Future<Output = Option<i64>> + Unpin),
) -> Option<i64> {
    loop {
        if let Err(e) = containers.kill(container).await {
            tracing::warn!(server = %name, error = %e, "cannot kill the container, trying again");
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
async fn exit_code(containers: &impl Containers, container: &str, name: &str) -> Option<i64> {
    loop {
        match containers.wait(container).await {
            Ok(code) => return Some(code),
            Err(ContainerError::NotFound) => return None,
            Err(e) => {
                tracing::warn!(server = %name, error = %e, "cannot wait for the container, asking again");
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

/// The name of the container the agent starts for the server `name`.
fn container_name(name: &str) -> String {
    format!("gspawn-{name}")
}

/// What Docker knows the server's container as: the ID the record names, else the name.
/// Docker may have started a container that the record does not name yet, and it answers
/// to the name as it does to the ID.
fn container_ref(record: &Record) -> String {
    let named = record.container_id.clone();
    named.unwrap_or_else(|| container_name(&record.server.spec.name))
}

/// SHA-256 of package, config, lifetime, each setting's name and value, and the port when the
/// spawn names one, as hex.
/// Each part is prefixed with its length, and settings add two parts each, so a port is never
/// read as a setting and two different specs never hash the same bytes.
/// Stored records hold the digest, so a spec without a port keeps the one it always had.
/// The name is the table's key and is not part of it.
fn spec_digest(spawn: &Spawn) -> String {
    let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
    let mut add = |part: &str| {
        sha.update(&(part.len() as u64).to_be_bytes());
        sha.update(part.as_bytes());
    };
    // With the default filled in, so a spawn that names the default is the same spec.
    let lifetime = spawn.lifetime_secs().to_string();
    for part in [&spawn.package, &spawn.config, &lifetime] {
        add(part);
    }
    for (name, value) in &spawn.settings {
        add(name);
        add(value);
    }
    if let Some(port) = spawn.port {
        add(&port.to_string());
    }
    lower_hex(sha.finish().as_ref())
}

/// The wall clock in Unix seconds. A clock before 1970 reads as 0.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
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

/// What a failed read of a server's files says, without a path.
fn read_failure(e: &io::Error) -> String {
    if is_walk_too_large(e) {
        e.to_string()
    } else {
        e.kind().to_string()
    }
}

fn unknown_server() -> ProtocolError {
    error(ErrorCode::UnknownServer, "no server with this name")
}

fn name_taken() -> ProtocolError {
    let message = "the name is taken by a server with another spec";
    error(ErrorCode::NameConflict, message)
}

fn name_taken_unmanaged() -> ProtocolError {
    error(
        ErrorCode::NameConflict,
        "the name is taken by an unmanaged server",
    )
}

fn cannot_drop() -> ProtocolError {
    let message = "cannot drop the failed server of that name";
    error(ErrorCode::Internal, message)
}

fn error(code: ErrorCode, message: impl Into<String>) -> ProtocolError {
    ProtocolError {
        code,
        message: message.into(),
    }
}
