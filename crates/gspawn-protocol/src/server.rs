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
    /// A name for people to read.
    pub label: String,
    /// The game's name, as in `GameInfo::name`.
    pub game: String,
    /// Where the server is in its life.
    pub state: ServerState,
}

/// Lifecycle state of a game server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    Fetching,
    Starting,
    Ready,
    Stopping,
    Stopped,
    Crashed,
    Failed,
    Unmanaged,
}
