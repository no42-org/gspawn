/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What the agent makes of its saved records and Docker's containers when it starts.
//!
//! A container belongs to the record whose server name its `LABEL_SERVER` label carries.
//! The container ID in the record is a cross-check, because a crash can leave a
//! record without it while its container runs. It is the fallback when no container with this
//! agent's label carries the server's: after a new enrollment the agent ID differs, and its
//! running containers still carry the old one.

use super::{End, ended};
use crate::containers::Labelled;
use crate::packages::Definition;
use crate::printable::printable;
use crate::store::{Record, StopReason};
use gspawn_protocol::{
    EndReason, Server, ServerSpec, ServerState, ServerStatus, is_server_name, unmanaged_name,
};
use std::collections::BTreeSet;

/// Where the task of a server found at start enters the lifecycle, with the server's container.
pub(super) enum Found {
    /// Probed again, with a fresh start timeout.
    Starting(String),
    /// Watched again.
    Ready(String),
    /// Its stop had begun, for this reason. The container is killed.
    Stopping(String, StopReason),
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
    /// A server that starts again from the top of `fetching`, with the config its record holds.
    Fetching { record: Record },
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
/// Each record has a name of its own, as `Store::load` checked.
/// Also returns the ID of each stray: an exited container in `listing` that no record claims,
/// or that carries the name of a server which did not start it. A stray goes without a copy
/// of its log.
/// One whose server label names an entry of `unreadable`, the file stems of the records that
/// `Store::load` could not read, is no stray. It holds the only log of that server.
pub(super) fn plan(
    records: Vec<Record>,
    listing: Option<&[Labelled]>,
    unreadable: &[String],
) -> (Vec<Plan>, Vec<String>) {
    let mut strays = Vec::new();
    let mut plans = Vec::new();
    let mut taken = BTreeSet::new();
    let mut claimed = BTreeSet::new();
    for mut record in records {
        let name = record.server.spec.name.clone();
        taken.insert(name.clone());
        if ended(&record.server.status.state) {
            // Only an exited container is the ended server's. A running one may hold a match
            // and is listed as unmanaged, so the broker can stop it.
            let exited = listing
                .and_then(|listing| container_of(&record, listing))
                .filter(|c| !c.running)
                .map(|c| c.container_id.clone());
            claimed.extend(exited.clone());
            // One the record does not name is a leftover of an earlier server under the name.
            // It goes as a stray, so its log is never kept as this server's.
            let (remove, leftover) = match exited {
                Some(c) if record.container_id.as_ref() == Some(&c) => (Some(c), None),
                leftover => (None, leftover),
            };
            strays.extend(leftover);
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
            let mut stand_in = unmanaged(name, container);
            stand_in.server.spec.clone_from(&record.server.spec);
            plans.push(Plan::Unmanaged {
                record: stand_in,
                container: container.to_owned(),
                kept: Some(Box::new(record)),
            });
            continue;
        }
        // A pull cut short by the restart is run again. Not with a container of the name left
        // over, because the start would meet it. When Docker cannot list containers, there is
        // no container to see: the agent carries on blind, and a leftover container then fails
        // the start.
        if record.server.status.state == ServerState::Fetching
            && record.config.is_some()
            && record.stop_asked.is_none()
            && container.is_none()
        {
            plans.push(Plan::Fetching { record });
            continue;
        }
        // A server in `fetching` has started no container. One with its label is a leftover of
        // an earlier server under the name. It ends this server as before, and goes as a
        // stray, so its log is never kept as this server's.
        let leftover = record.server.status.state == ServerState::Fetching;
        // A server that may hold a match is not ended on the word of a Docker that is down.
        let unknown = listing.is_none() && container.is_none();
        let found = if unknown
            && matches!(
                record.server.status.state,
                ServerState::Starting | ServerState::Ready
            ) {
            Ok(None)
        } else {
            if !leftover {
                record.container_id = container.clone().or(record.container_id);
            }
            carry_on(&record, container.as_deref()).map(Some)
        };
        // A record has a port from `starting` on, and the package with it.
        let end = match (found, definition.zip(record.server.status.port)) {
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
                &record.server.status.state,
                "the agent cannot read the server's definition",
            ),
            (Err(end), _) => end,
        };
        end.write_into(&mut record.server.status);
        let remove = if leftover {
            strays.extend(container);
            None
        } else {
            container
        };
        plans.push(Plan::Ended {
            record,
            changed: true,
            remove,
        });
    }
    for labelled in listing.unwrap_or_default() {
        if claimed.contains(&labelled.container_id) {
            continue;
        }
        let label = labelled.server.as_deref();
        if !labelled.running {
            // Also an older exited container of a name whose record claims another one. It goes
            // without a copy of its log.
            if !label.is_some_and(|label| unreadable.iter().any(|stem| stem == label)) {
                strays.push(labelled.container_id.clone());
            }
            continue;
        }
        if let Some(label) = label.filter(|label| !is_server_name(label)) {
            tracing::warn!(label = %printable(label), container_id = %printable(&labelled.container_id),
                "a container's server label is no server name");
        }
        let name = match label.filter(|name| is_server_name(name) && !taken.contains(*name)) {
            Some(name) => name.to_owned(),
            None => match unmanaged_name(&labelled.container_id) {
                Some(name) => name,
                None => {
                    tracing::warn!(container_id = %printable(&labelled.container_id),
                        "a running container has no usable ID and is not listed");
                    continue;
                }
            },
        };
        if !taken.insert(name.clone()) {
            tracing::warn!(container_id = %printable(&labelled.container_id),
                "a running container has the name of another server and is not listed");
            continue;
        }
        plans.push(Plan::Unmanaged {
            record: unmanaged(name, &labelled.container_id),
            container: labelled.container_id.clone(),
            kept: None,
        });
    }
    (plans, strays)
}

/// The definition the record of a live server holds. `None` when it holds none, or one that
/// this agent does not parse, which is logged.
fn definition_of(record: &Record) -> Option<Box<Definition>> {
    let package = record.package.as_ref()?;
    Definition::parse(&package.definition)
        .map(Box::new)
        .inspect_err(|reason| {
            let name = &record.server.spec.name;
            tracing::warn!(server = %name, %reason, "the definition of a server does not parse");
        })
        .ok()
}

/// How a server that had not ended when the agent stopped carries on, given its container now.
/// `Err` is how it ended while the agent was away.
pub(super) fn carry_on(record: &Record, container: Option<&str>) -> Result<Found, End> {
    let state = &record.server.status.state;
    // A stop asked for wins over the state it met. One in `stopping` without a reason was
    // requested.
    let stopping = (record.stop_asked)
        .or_else(|| (*state == ServerState::Stopping).then_some(StopReason::Requested));
    let container = container.map(str::to_owned);
    match (state, container, stopping) {
        (_, Some(container), Some(reason)) => Ok(Found::Stopping(container, reason)),
        (_, None, Some(reason)) => Err(End::stopped(reason)),
        (ServerState::Starting, Some(container), None) => Ok(Found::Starting(container)),
        (ServerState::Ready, Some(container), None) => Ok(Found::Ready(container)),
        (ServerState::Ready, None, None) => Err(End::crashed(None)),
        // `starting` without a container, whose record holds no `config` text any more,
        // or `fetching` that `plan` does not start again.
        _ => Err(restarted()),
    }
}

/// The container of a record in Docker's listing: of those with the record's label, a running
/// one before an exited one, and among those the one the record names.
/// A mismatch with the record is logged.
pub(super) fn container_of<'a>(record: &Record, listing: &'a [Labelled]) -> Option<&'a Labelled> {
    let name = &record.server.spec.name;
    let named = record.container_id.as_deref();
    let chosen = listing
        .iter()
        .filter(|c| c.server.as_ref() == Some(name))
        .max_by_key(|c| (c.running, Some(c.container_id.as_str()) == named))?;
    if named.is_some_and(|named| named != chosen.container_id) {
        tracing::warn!(server = %name, container_id = %printable(&chosen.container_id),
            "the record names another container than the one with its label");
    }
    Some(chosen)
}

fn restarted() -> End {
    let message = "the agent restarted before the server was ready";
    End::failed(EndReason::AgentRestarted, message, None)
}

/// The stand-in record of an unmanaged server: no spec but its name, no address or port.
fn unmanaged(name: String, container_id: &str) -> Record {
    Record {
        server: Server {
            spec: ServerSpec {
                name,
                package: String::new(),
                settings: Default::default(),
                max_lifetime_secs: None,
                port: None,
            },
            status: ServerStatus {
                state: ServerState::Unmanaged,
                address: None,
                port: None,
                reason: None,
                message: None,
                exit_code: None,
                log_tail: None,
                container_id: Some(container_id.into()),
            },
        },
        spec_digest: String::new(),
        password: String::new(),
        container_id: Some(container_id.into()),
        stop_asked: None,
        deadline: None,
        package: None,
        config: None,
    }
}
