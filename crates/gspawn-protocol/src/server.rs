/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One game server as the agent reports it to the broker.
/// The members after `state` are its state detail. Each is left out when it does not apply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServerSummary {
    /// The agent's ID for this server. Unique on one agent.
    pub server_id: String,
    /// Free text chosen by the broker at spawn, such as a match ID.
    /// The agent stores and returns it and never interprets it.
    pub label: String,
    /// The package of the spawn, as `repository:tag`, as `hello.packages` lists it.
    pub game: String,
    /// Where the server is in its life.
    pub state: ServerState,
    /// The address players connect to. Absent for `unmanaged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The UDP game port. Absent for `unmanaged`, and for `fetching`, which picks it.
    /// A server that ended before it had one has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Why the server ended. Present for `stopped` and `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<EndReason>,
    /// What went wrong, for people to read. Present for `failed`, and for `crashed` when
    /// the agent lost the server instead of seeing its container exit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The container's exit code, when Docker gave one.
    /// Only for `crashed`, and for `failed` when a container ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// At most the last 50 lines of the server's log, oldest first.
    /// Present with `exit_code`, except for a server that ended while it was `unmanaged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<Vec<String>>,
    /// The Docker container ID. Present for `unmanaged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<String>,
}

/// What a broker asked for: the server's name, its package and its settings.
/// The `config` text of a spawn is not part of it and is never sent back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServerSpec {
    /// The server's name. Unique on one agent.
    pub name: String,
    /// The package, as `repository:tag`, as `hello.packages` lists it.
    pub package: String,
    /// The game settings the broker chose. Left out when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
}

/// Where a game server is in its life.
/// The members after `state` are its state detail. Each is left out when it does not apply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServerStatus {
    /// Where the server is in its life.
    pub state: ServerState,
    /// The address players connect to. Absent for `unmanaged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The UDP game port. Absent for `unmanaged`, and for `fetching`, which picks it.
    /// A server that ended before it had one has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Why the server ended. Present for `stopped` and `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<EndReason>,
    /// What went wrong, for people to read. Present for `failed`, and for `crashed` when
    /// the agent lost the server instead of seeing its container exit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The container's exit code, when Docker gave one.
    /// Only for `crashed`, and for `failed` when a container ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// At most the last 50 lines of the server's log, oldest first.
    /// Present with `exit_code`, except for a server that ended while it was `unmanaged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<Vec<String>>,
    /// The Docker container ID. Present for `unmanaged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<String>,
}

/// One game server as the agent reports it to the broker: what was asked and where it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Server {
    pub spec: ServerSpec,
    pub status: ServerStatus,
}

/// Lifecycle state of a game server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ServerState {
    /// Finding or pulling the image, reading its definition, checking the settings and
    /// picking the port.
    Fetching,
    /// The container runs but the server does not answer yet.
    Starting,
    /// The server answered a console command.
    Ready,
    /// The agent is stopping the server.
    Stopping,
    /// Stopped on request.
    Stopped,
    /// The container exited without a stop request.
    Crashed,
    /// The server never reached ready.
    Failed,
    /// A running container that the agent cannot manage: one with this agent's label and no
    /// live record, or the container of a server whose definition the agent cannot read.
    Unmanaged,
    /// A state this version of the protocol does not know. Never sent.
    /// A receiver reads any value a newer peer adds as this one.
    #[serde(other)]
    Unknown,
}

/// Why a server ended in `stopped` or `failed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EndReason {
    /// The broker sent `stop`. Goes with `stopped`.
    Requested,
    /// The image was not on the box and could not be pulled.
    ImagePullFailed,
    /// The container could not be started.
    StartFailed,
    /// The server did not answer a console command within 60 seconds of starting.
    StartTimeout,
    /// The container exited before the server was ready.
    ExitedBeforeReady,
    /// The agent restarted while the server was being set up, and cannot resume it.
    AgentRestarted,
    /// The image has no definition label, or the label is invalid.
    NoDefinition,
    /// The game has no such setting, or does not admit the value.
    SettingNotAllowed,
    /// Every port in the game's range is taken.
    NoFreePort,
    /// A reason this version of the protocol does not know. Never sent.
    /// A receiver reads any value a newer peer adds as this one.
    #[serde(other)]
    Unknown,
}

/// What a running game server reports about itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GameStatus {
    /// The server's host name as players see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The map being played.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<String>,
    /// The most players the server admits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_players: Option<u32>,
    /// The players on the server now. Empty when nobody plays.
    pub players: Vec<Player>,
}

/// One player on a game server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Player {
    /// The player's name as the game reports it.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<i32>,
    /// Round-trip time to the player, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ping: Option<u32>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_state_from_a_newer_version_reads_as_unknown() {
        let state: ServerState = serde_json::from_str("\"hibernating\"").unwrap();
        assert_eq!(state, ServerState::Unknown);
    }

    #[test]
    fn an_end_reason_from_a_newer_version_reads_as_unknown() {
        let reason: EndReason = serde_json::from_str("\"out_of_coffee\"").unwrap();
        assert_eq!(reason, EndReason::Unknown);
    }

    #[test]
    fn end_reasons_wire_values() {
        let reasons = [
            (EndReason::Requested, "requested"),
            (EndReason::ImagePullFailed, "image_pull_failed"),
            (EndReason::StartFailed, "start_failed"),
            (EndReason::StartTimeout, "start_timeout"),
            (EndReason::ExitedBeforeReady, "exited_before_ready"),
            (EndReason::AgentRestarted, "agent_restarted"),
            (EndReason::NoDefinition, "no_definition"),
            (EndReason::SettingNotAllowed, "setting_not_allowed"),
            (EndReason::NoFreePort, "no_free_port"),
        ];
        for (reason, wire) in reasons {
            assert_eq!(serde_json::to_value(&reason).unwrap(), json!(wire));
            assert_eq!(
                serde_json::from_value::<EndReason>(json!(wire)).unwrap(),
                reason
            );
        }
    }

    #[test]
    fn a_failed_server_carries_its_reason_and_message() {
        let summary = ServerSummary {
            server_id: "s-4k2m9x7q1b3z".into(),
            label: "Final".into(),
            game: "openarena".into(),
            state: ServerState::Failed,
            address: None,
            port: None,
            reason: Some(EndReason::ImagePullFailed),
            message: Some("no such image".into()),
            exit_code: None,
            log_tail: None,
            container_id: None,
        };
        let wire = json!({"server_id": "s-4k2m9x7q1b3z", "label": "Final", "game": "openarena",
                          "state": "failed", "reason": "image_pull_failed",
                          "message": "no such image"});
        assert_eq!(serde_json::to_value(&summary).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<ServerSummary>(wire).unwrap(),
            summary
        );
    }

    #[test]
    fn a_server_is_its_spec_and_its_status() {
        let server = Server {
            spec: ServerSpec {
                name: "match-1".into(),
                package: "arena:1".into(),
                settings: BTreeMap::new(),
            },
            status: ServerStatus {
                state: ServerState::Fetching,
                address: Some("192.0.2.10".into()),
                port: None,
                reason: None,
                message: None,
                exit_code: None,
                log_tail: None,
                container_id: None,
            },
        };
        assert_eq!(
            serde_json::to_value(&server).unwrap(),
            json!({
                "spec": {"name": "match-1", "package": "arena:1"},
                "status": {"state": "fetching", "address": "192.0.2.10"}
            })
        );
        let read: Server = serde_json::from_value(json!({
            "spec": {"name": "m", "package": "arena:1", "settings": {"dedicated": "1"}},
            "status": {"state": "ready", "port": 27960}
        }))
        .unwrap();
        assert_eq!(read.spec.settings["dedicated"], "1");
        assert_eq!(read.status.port, Some(27960));
    }
}
