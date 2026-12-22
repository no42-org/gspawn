/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What the agent makes of its saved records and Docker's containers when it starts.
//!
//! A container belongs to the record whose server ID its `LABEL_SERVER` label carries.
//! The container ID in the record is a cross-check, because a crash can leave a
//! record without it while its container runs. It is the fallback when no container with this
//! agent's label carries the server's: after a new enrollment the agent ID differs, and its
//! running containers still carry the old one.

use super::{End, ended};
use crate::containers::Labelled;
use crate::packages::Definition;
use crate::printable::printable;
use crate::store::Record;
use gspawn_protocol::{EndReason, ServerState, ServerSummary};
use std::collections::BTreeSet;

/// Where the task of a server found at start enters the lifecycle, with the server's container.
pub(super) enum Found {
    /// Probed again, with a fresh start timeout.
    Starting(String),
    /// Watched again.
    Ready(String),
    /// Its stop had begun. The container is killed.
    Stopping(String),
}

/// What happens to one server when the agent starts.
pub(super) enum Plan {
    /// An ended server. `changed` when it ended just now. `remove` names a container it left.
    Ended {
        record: Record,
        changed: bool,
        remove: Option<String>,
    },
    /// A server that carries on in a task from `found`, by the `definition` its record holds.
    /// `found` is `None` when Docker could not list its containers and the record names
    /// none: the task lists again, then decides.
    Live {
        record: Record,
        found: Option<Found>,
        definition: Box<Definition>,
        port: u16,
    },
    /// A running `container` that no live server can manage. `record` is a stand-in, never
    /// saved. `kept` is the saved record of a server whose definition this agent cannot read.
    /// It stays on disk as it is, so an agent that reads the definition brings the server back.
    Unmanaged {
        record: Record,
        container: String,
        kept: Option<Box<Record>>,
    },
}

/// Plans every server against Docker's containers, by the definition each record holds.
/// `listing` is `None` when Docker could not list them. Then the container a record names
/// stands in for the listing, ended servers are left as they are, and no container without a
/// live record is listed as unmanaged.
pub(super) fn plan(records: Vec<Record>, listing: Option<&[Labelled]>) -> Vec<Plan> {
    let mut plans = Vec::new();
    let mut taken = BTreeSet::new();
    let mut claimed = BTreeSet::new();
    for mut record in records {
        let server_id = record.summary.server_id.clone();
        if !is_server_id(&server_id) || !taken.insert(server_id.clone()) {
            tracing::warn!(server_id = %printable(&server_id), "a server record has an invalid or repeated ID");
            continue;
        }
        if ended(&record.summary.state) {
            // Only an exited container is the ended server's. A running one may hold a match
            // and is listed as unmanaged, so the broker can stop it.
            let remove = listing
                .and_then(|listing| container_of(&record, listing))
                .filter(|c| !c.running)
                .map(|c| c.container_id.clone());
            claimed.extend(remove.clone());
            plans.push(Plan::Ended {
                record,
                changed: false,
                remove,
            });
            continue;
        }
        // `may_run`: Docker lists the container as running, or the record names a container
        // that Docker could not list for this agent. A wait on it tells whether it is gone.
        let (container, may_run) = match listing.and_then(|listing| container_of(&record, listing))
        {
            Some(c) => (Some(c.container_id.clone()), c.running),
            None => (record.container_id.clone(), record.container_id.is_some()),
        };
        claimed.extend(container.clone());
        let definition = definition_of(&record);
        // A server that may hold a match is not ended for a definition this agent cannot read,
        // for example after an upgrade that changed the contract. Nor is it managed without one.
        if let (None, Some(container)) = (&definition, container.as_deref().filter(|_| may_run)) {
            let mut stand_in = unmanaged(server_id, container);
            stand_in.summary.label.clone_from(&record.summary.label);
            stand_in.summary.game.clone_from(&record.summary.game);
            plans.push(Plan::Unmanaged {
                record: stand_in,
                container: container.to_owned(),
                kept: Some(Box::new(record)),
            });
            continue;
        }
        // A server that may hold a match is not ended on the word of a Docker that is down.
        let unknown = listing.is_none() && container.is_none();
        let found = if unknown
            && matches!(
                record.summary.state,
                ServerState::Starting | ServerState::Ready
            ) {
            Ok(None)
        } else {
            record.container_id = container.clone().or(record.container_id);
            carry_on(&record, container.as_deref()).map(Some)
        };
        // A record has a port from `starting` on, and the package with it.
        let end = match (found, definition.zip(record.summary.port)) {
            (Ok(found), Some((definition, port))) => {
                plans.push(Plan::Live {
                    record,
                    found,
                    definition,
                    port,
                });
                continue;
            }
            (Ok(_), None) => End::lost(
                &record.summary.state,
                "the agent cannot read the server's definition",
            ),
            (Err(end), _) => end,
        };
        end.write_into(&mut record.summary);
        plans.push(Plan::Ended {
            record,
            changed: true,
            remove: container,
        });
    }
    for labelled in listing.unwrap_or_default() {
        if !labelled.running || claimed.contains(&labelled.container_id) {
            continue;
        }
        let label = labelled.server_id.as_deref();
        if let Some(label) = label.filter(|label| !is_server_id(label)) {
            tracing::warn!(label = %printable(label), container_id = %printable(&labelled.container_id),
                "a container's server label is no server ID");
        }
        let server_id = match label.filter(|id| is_server_id(id) && !taken.contains(*id)) {
            Some(id) => id.to_owned(),
            None => match derived_id(&labelled.container_id) {
                Some(id) => id,
                None => {
                    tracing::warn!(container_id = %printable(&labelled.container_id),
                        "a running container has no usable ID and is not listed");
                    continue;
                }
            },
        };
        if !taken.insert(server_id.clone()) {
            tracing::warn!(container_id = %printable(&labelled.container_id),
                "a running container has the ID of another server and is not listed");
            continue;
        }
        plans.push(Plan::Unmanaged {
            record: unmanaged(server_id, &labelled.container_id),
            container: labelled.container_id.clone(),
            kept: None,
        });
    }
    plans
}

/// The definition the record of a live server holds. `None` when it holds none, or one that
/// this agent does not parse, which is logged.
fn definition_of(record: &Record) -> Option<Box<Definition>> {
    let package = record.package.as_ref()?;
    Definition::parse(&package.definition)
        .map(Box::new)
        .inspect_err(|reason| {
            let server_id = &record.summary.server_id;
            tracing::warn!(%server_id, %reason, "the definition of a server does not parse");
        })
        .ok()
}

/// How a server that had not ended when the agent stopped carries on, given its container now.
/// `Err` is how it ended while the agent was away.
pub(super) fn carry_on(record: &Record, container: Option<&str>) -> Result<Found, End> {
    let state = &record.summary.state;
    // A stop the broker asked for wins over the state it met.
    let stopping = record.stop_requested || *state == ServerState::Stopping;
    let container = container.map(str::to_owned);
    match (state, container) {
        (_, Some(container)) if stopping => Ok(Found::Stopping(container)),
        (_, None) if stopping => Err(End::stopped()),
        (ServerState::Starting, Some(container)) => Ok(Found::Starting(container)),
        (ServerState::Ready, Some(container)) => Ok(Found::Ready(container)),
        (ServerState::Ready, None) => Err(End::crashed(None)),
        // `fetching`, or `starting` without a container. The record holds no `config` text,
        // so the agent cannot start the server again.
        _ => Err(restarted()),
    }
}

/// The container of a record in Docker's listing: of those with the record's label, a running
/// one before an exited one, and among those the one the record names.
/// A mismatch with the record is logged.
pub(super) fn container_of<'a>(record: &Record, listing: &'a [Labelled]) -> Option<&'a Labelled> {
    let server_id = &record.summary.server_id;
    let named = record.container_id.as_deref();
    let chosen = listing
        .iter()
        .filter(|c| c.server_id.as_ref() == Some(server_id))
        .max_by_key(|c| (c.running, Some(c.container_id.as_str()) == named))?;
    if named.is_some_and(|named| named != chosen.container_id) {
        tracing::warn!(%server_id, container_id = %printable(&chosen.container_id),
            "the record names another container than the one with its label");
    }
    Some(chosen)
}

fn restarted() -> End {
    let message = "the agent restarted before the server was ready";
    End::failed(EndReason::AgentRestarted, message, None)
}

/// True for `s-` and 1 to 62 characters from `a-z0-9`, the form the agent gives its servers.
/// That is at most 64 bytes, the longest `server_id` a request may carry.
/// A server ID from a label or a file name is checked before the agent uses it.
fn is_server_id(id: &str) -> bool {
    id.strip_prefix("s-").is_some_and(|rest| {
        (1..=62).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// `s-` and the first 12 characters of the container ID that are in `a-z0-9`.
/// `None` when the container ID has none.
fn derived_id(container_id: &str) -> Option<String> {
    let short: String = container_id
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .take(12)
        .collect();
    (!short.is_empty()).then(|| format!("s-{short}"))
}

/// The stand-in record of an unmanaged server: no label, game, address or port.
fn unmanaged(server_id: String, container_id: &str) -> Record {
    Record {
        summary: ServerSummary {
            server_id,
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
        },
        request_key: String::new(),
        request_digest: String::new(),
        password: String::new(),
        container_id: Some(container_id.into()),
        stop_requested: false,
        package: None,
    }
}
