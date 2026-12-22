/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{ProtocolVersion, ServerStatus, ServerSummary};

/// A message the agent sends to the broker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessage {
    /// First message on a connection. Describes the agent and what it runs.
    Hello(Hello),
    /// The answer to one broker request.
    Reply(Reply),
    /// Something happened that the broker did not ask about. Its own `type` names it.
    #[serde(untagged)]
    Event(Event),
}

/// A message the agent sends on its own. It carries no `id` and expects no answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A server changed state. `server` is the whole summary after the change.
    ServerState { server: ServerSummary },
}

/// What an agent tells the broker about itself when a connection opens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Hello {
    /// The protocol version the agent speaks.
    pub protocol: ProtocolVersion,
    /// The ID the broker issued at enrollment.
    /// It must match the credential, or the broker closes with `unauthorized`.
    pub agent_id: String,
    /// The agent's release version, for example "0.1.0".
    pub agent_version: String,
    /// CPU architecture, such as "x86_64" or "aarch64".
    pub arch: String,
    /// Logical CPU cores available to the agent.
    pub cores: u32,
    /// Total physical memory of the host, in bytes.
    pub memory_bytes: u64,
    /// The most game servers the agent runs at once.
    pub max_servers: u32,
    /// The games this agent can run.
    pub games: Vec<GameInfo>,
    /// Every game server the agent knows, whatever its state.
    pub servers: Vec<ServerSummary>,
}

/// One game an agent can run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GameInfo {
    /// The game's name, such as "valheim".
    pub name: String,
    /// The version of the game definition installed on the box.
    pub version: String,
}

/// Answer to the request with the same `id`.
/// Carries either a `result` or an `error` member.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Reply {
    /// The `id` of the request this reply answers.
    pub id: u64,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Result(ReplyBody),
    Error(ProtocolError),
}

/// A successful answer. `kind` names the request it answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplyBody {
    /// Every server the agent knows, whatever its state.
    List { servers: Vec<ServerSummary> },
    /// The ID of the new server, or of the existing one for a repeated `request_key`.
    Spawn { server_id: String },
    /// The server has stopped, or had already ended.
    Stop,
    /// What the server's console printed in answer to the command.
    Command { output: String },
    /// What the server reports about itself.
    Status(ServerStatus),
}

/// Why the agent could not answer a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolError {
    /// What kind of failure it is, for the broker to act on.
    pub code: ErrorCode,
    /// What went wrong, for people to read.
    pub message: String,
}

/// The kind of failure in a `ProtocolError`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    /// The request `type` is not one this agent knows. The message names it.
    UnknownRequest,
    /// A member of the request is missing, has the wrong type or is out of range.
    BadRequest,
    /// The agent failed while handling a request it understood.
    Internal,
    /// The agent handles too many requests at once. Try again later.
    Busy,
    /// `spawn` names a game that is not installed on this agent.
    UnknownGame,
    /// The agent already runs as many servers as it may.
    ServerLimit,
    /// Every port in the game's range is taken.
    NoFreePort,
    /// The `request_key` of a `spawn` is bound to a server with other parameters.
    RequestKeyConflict,
    /// The game requires a file that the spawn does not name.
    MissingFile,
    /// The game does not admit a file's path, or the spawn names a path twice.
    FileNotAllowed,
    /// The game has no such setting, or does not admit the value.
    SettingNotAllowed,
    /// The agent has no server with this `server_id`.
    UnknownServer,
    /// The server is not in a state that takes this request. The message names the state.
    NotReady,
    /// The game server did not answer in time. The command may still have run.
    Timeout,
    /// The game server refused the agent's console password.
    ConsoleLocked,
    /// A code this version of the protocol does not know. Never sent.
    /// A receiver reads any value a newer peer adds as this one.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{PROTOCOL_VERSION, Player, ServerState, ServerStatus};

    fn assert_wire(msg: AgentMessage, wire: Value) {
        assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
        assert_eq!(serde_json::from_value::<AgentMessage>(wire).unwrap(), msg);
    }

    fn result(id: u64, body: ReplyBody) -> AgentMessage {
        AgentMessage::Reply(Reply {
            id,
            outcome: Outcome::Result(body),
        })
    }

    /// The server of the examples in `state`, with no state detail.
    fn server(state: ServerState) -> ServerSummary {
        ServerSummary {
            server_id: "s-4k2m9x7q1b3z".into(),
            label: "Final".into(),
            game: "openarena".into(),
            state,
            address: None,
            port: None,
            reason: None,
            message: None,
            exit_code: None,
            log_tail: None,
            container_id: None,
        }
    }

    #[test]
    fn an_error_code_from_a_newer_version_reads_as_unknown() {
        let msg: AgentMessage = serde_json::from_value(json!({
            "type": "reply", "id": 7,
            "error": {"code": "out_of_disk", "message": "no space left"}
        }))
        .unwrap();
        let AgentMessage::Reply(reply) = msg else {
            panic!("not a reply")
        };
        assert_eq!(
            reply.outcome,
            Outcome::Error(ProtocolError {
                code: ErrorCode::Unknown,
                message: "no space left".into()
            })
        );
    }

    #[test]
    fn list_reply_wire_format() {
        assert_wire(
            result(7, ReplyBody::List { servers: vec![] }),
            json!({"type": "reply", "id": 7, "result": {"kind": "list", "servers": []}}),
        );
    }

    #[test]
    fn spawn_reply_wire_format() {
        let body = ReplyBody::Spawn {
            server_id: "s-4k2m9x7q1b3z".into(),
        };
        assert_wire(
            result(1, body),
            json!({"type": "reply", "id": 1, "result": {"kind": "spawn", "server_id": "s-4k2m9x7q1b3z"}}),
        );
    }

    #[test]
    fn stop_reply_wire_format() {
        assert_wire(
            result(2, ReplyBody::Stop),
            json!({"type": "reply", "id": 2, "result": {"kind": "stop"}}),
        );
    }

    #[test]
    fn command_reply_wire_format() {
        let body = ReplyBody::Command {
            output: "map oa_dm2\n".into(),
        };
        assert_wire(
            result(3, body),
            json!({"type": "reply", "id": 3, "result": {"kind": "command", "output": "map oa_dm2\n"}}),
        );
    }

    #[test]
    fn status_reply_wire_format() {
        let body = ReplyBody::Status(ServerStatus {
            name: Some("Final".into()),
            map: Some("oa_dm1".into()),
            max_players: Some(8),
            players: vec![Player {
                name: "Anarki".into(),
                score: Some(3),
                ping: Some(40),
            }],
        });
        assert_wire(
            result(4, body),
            json!({"type": "reply", "id": 4, "result": {"kind": "status", "name": "Final",
                   "map": "oa_dm1", "max_players": 8,
                   "players": [{"name": "Anarki", "score": 3, "ping": 40}]}}),
        );
    }

    #[test]
    fn error_reply_wire_format() {
        let msg = AgentMessage::Reply(Reply {
            id: 7,
            outcome: Outcome::Error(ProtocolError {
                code: ErrorCode::UnknownRequest,
                message: "no such request: frobnicate".into(),
            }),
        });
        assert_wire(
            msg,
            json!({"type": "reply", "id": 7,
                   "error": {"code": "unknown_request", "message": "no such request: frobnicate"}}),
        );
    }

    #[test]
    fn error_codes_wire_values() {
        let codes = [
            (ErrorCode::UnknownRequest, "unknown_request"),
            (ErrorCode::BadRequest, "bad_request"),
            (ErrorCode::Internal, "internal"),
            (ErrorCode::Busy, "busy"),
            (ErrorCode::UnknownGame, "unknown_game"),
            (ErrorCode::ServerLimit, "server_limit"),
            (ErrorCode::NoFreePort, "no_free_port"),
            (ErrorCode::RequestKeyConflict, "request_key_conflict"),
            (ErrorCode::MissingFile, "missing_file"),
            (ErrorCode::FileNotAllowed, "file_not_allowed"),
            (ErrorCode::SettingNotAllowed, "setting_not_allowed"),
            (ErrorCode::UnknownServer, "unknown_server"),
            (ErrorCode::NotReady, "not_ready"),
            (ErrorCode::Timeout, "timeout"),
            (ErrorCode::ConsoleLocked, "console_locked"),
        ];
        for (code, wire) in codes {
            assert_eq!(serde_json::to_value(&code).unwrap(), json!(wire));
            assert_eq!(
                serde_json::from_value::<ErrorCode>(json!(wire)).unwrap(),
                code
            );
        }
    }

    #[test]
    fn ready_server_state_event_wire_format() {
        let mut server = server(ServerState::Ready);
        server.address = Some("192.0.2.10".into());
        server.port = Some(27960);
        assert_wire(
            AgentMessage::Event(Event::ServerState { server }),
            json!({"type": "server_state", "server": {"server_id": "s-4k2m9x7q1b3z",
                   "label": "Final", "game": "openarena", "state": "ready",
                   "address": "192.0.2.10", "port": 27960}}),
        );
    }

    #[test]
    fn crashed_server_state_event_wire_format() {
        let mut server = server(ServerState::Crashed);
        server.address = Some("192.0.2.10".into());
        server.port = Some(27960);
        server.exit_code = Some(139);
        server.log_tail = Some(vec!["Sys_Error: boom".into()]);
        assert_wire(
            AgentMessage::Event(Event::ServerState { server }),
            json!({"type": "server_state", "server": {"server_id": "s-4k2m9x7q1b3z",
                   "label": "Final", "game": "openarena", "state": "crashed",
                   "address": "192.0.2.10", "port": 27960,
                   "exit_code": 139, "log_tail": ["Sys_Error: boom"]}}),
        );
    }

    #[test]
    fn hello_wire_format() {
        let msg = AgentMessage::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            agent_id: "agent-1".into(),
            agent_version: "0.1.0".into(),
            arch: "x86_64".into(),
            cores: 8,
            memory_bytes: 17179869184,
            max_servers: 4,
            games: vec![GameInfo {
                name: "valheim".into(),
                version: "1.2".into(),
            }],
            servers: vec![server(ServerState::Fetching)],
        });
        assert_wire(
            msg,
            json!({
                "type": "hello",
                "protocol": "0.3",
                "agent_id": "agent-1",
                "agent_version": "0.1.0",
                "arch": "x86_64",
                "cores": 8,
                "memory_bytes": 17179869184u64,
                "max_servers": 4,
                "games": [{"name": "valheim", "version": "1.2"}],
                "servers": [{"server_id": "s-4k2m9x7q1b3z", "label": "Final",
                             "game": "openarena", "state": "fetching"}]
            }),
        );
    }
}
