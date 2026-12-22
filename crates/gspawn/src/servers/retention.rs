/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! How long an ended server stays, and the sweep that drops it.

use super::{Entry, Shared, Table, container_ref};
use crate::console::Consoles;
use crate::containers::Containers;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, sleep};

/// How often the agent looks for ended servers to drop.
pub(super) const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// How far an ended server is from being dropped.
pub(super) struct Retention {
    /// Since when the retention time counts.
    since: Instant,
    /// False until Docker has removed the server's container, or has none for it.
    container_removed: bool,
}

impl Retention {
    pub(super) fn start() -> Retention {
        Retention {
            since: Instant::now(),
            container_removed: false,
        }
    }
}

/// Sweeps every `SWEEP_EVERY` in the background, until nothing else holds the servers.
pub(super) fn start_sweeping<C: Containers, K: Consoles>(shared: &Arc<Shared<C, K>>) {
    let sweeper = Arc::downgrade(shared);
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
}

impl<C: Containers, K: Consoles> Shared<C, K> {
    /// Drops every ended server whose retention time has passed: its files and its place
    /// in the table. Sends no event.
    /// The retention time of a server counts from its end, and starts over as long as
    /// Docker does not remove its container. Docker refuses that for a running container,
    /// which may still use the server's directory.
    /// A name can hold a new server by the time the sweep acts on it, so each step checks
    /// under the lock that the entry is still the server it found.
    async fn sweep(&self) {
        let unchecked: Vec<(String, String, watch::Sender<bool>)> = self
            .lock()
            .iter()
            .filter(|(_, entry)| {
                // A spawn that drops the server removes its container itself.
                entry.dropping.is_none()
                    && (entry.retention.as_ref()).is_some_and(|r| !r.container_removed)
            })
            .map(|(name, entry)| {
                let container = container_ref(&entry.record);
                (name.clone(), container, entry.stop.clone())
            })
            .collect();
        for (name, container, stop) in unchecked {
            let removed = self.containers.remove(&container).await;
            if let Err(e) = &removed {
                tracing::debug!(server = %name, error = %e, "the container of an ended server stays");
            }
            if let Some(retention) = self
                .lock()
                .get_mut(&name)
                .filter(|e| e.stop.same_channel(&stop))
                .and_then(|e| e.retention.as_mut())
            {
                match removed {
                    Ok(()) => retention.container_removed = true,
                    Err(_) => retention.since = Instant::now(),
                }
            }
        }
        let keep = self.options.keep_ended;
        let is_due = |entry: &Entry<K::Console>| {
            entry.dropping.is_none()
                && (entry.retention.as_ref())
                    .is_some_and(|r| r.container_removed && r.since.elapsed() >= keep)
        };
        let due: Vec<String> = (self.lock().iter())
            .filter(|(_, entry)| is_due(entry))
            .map(|(name, _)| name.clone())
            .collect();
        for name in due {
            let mut table = self.lock();
            if !table.get(&name).is_some_and(is_due) {
                continue;
            }
            // Files that cannot be removed are tried again next time.
            match self.drop_ended(&mut table, &name) {
                Ok(()) => tracing::info!(server = %name, "dropped an ended server"),
                Err(e) => {
                    tracing::warn!(server = %name, error = %e.kind(), "cannot remove the files of an ended server");
                }
            }
        }
    }

    /// Removes the files of the ended server `name`, its directory, its secret and its
    /// record, then takes it out of `table`. The caller holds the table lock for the whole
    /// step, because the files are named after the server: removed outside the lock, they
    /// could be the files of a server that a spawn made under the name in between.
    /// On an error the server stays in `table`, and its record stays on disk.
    pub(super) fn drop_ended(&self, table: &mut Table<K::Console>, name: &str) -> io::Result<()> {
        self.store.remove(name)?;
        table.remove(name);
        Ok(())
    }
}
