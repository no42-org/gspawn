/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! How long an ended server stays, and the sweep that drops it.

use super::{Shared, container_of};
use crate::console::Consoles;
use crate::containers::Containers;
use std::sync::Arc;
use std::time::Duration;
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
