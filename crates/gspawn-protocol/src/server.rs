/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One game server as the agent reports it to the broker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServerSummary {
    /// The agent's ID for this server. Unique on one agent.
    pub id: String,
    /// Free text chosen by the broker at spawn, such as a match ID.
    /// The agent stores and returns it and never interprets it.
    pub label: String,
    /// The name of the game definition, as listed in `hello.games[].name`.
    pub game: String,
    /// Where the server is in its life.
    pub state: ServerState,
}

/// Lifecycle state of a game server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    /// Pulling the image and downloading content.
    Fetching,
    /// The container runs but the server does not answer yet.
    Starting,
    /// The server answered a console command.
    Ready,
    /// The agent is stopping the server.
    Stopping,
    /// Stopped on request or by the lifetime limit.
    Stopped,
    /// The container exited without a stop request.
    Crashed,
    /// The server never reached ready.
    Failed,
    /// A container with this agent's label that the agent cannot manage.
    Unmanaged,
    /// A state this version of the protocol does not know. Never sent.
    /// A receiver reads any value a newer peer adds as this one.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_from_a_newer_version_reads_as_unknown() {
        let state: ServerState = serde_json::from_str("\"hibernating\"").unwrap();
        assert_eq!(state, ServerState::Unknown);
    }
}
