/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{GameStatus, ProtocolVersion, Server};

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
    /// A server changed state. `server` is the whole server after the change.
    ServerState { server: Server },
    /// An upload the broker asked for has ended. Sent once.
    UploadDone {
        name: String,
        artifact: String,
        #[serde(flatten)]
        outcome: UploadOutcome,
    },
}

/// How an upload ended: what was sent, or why it failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum UploadOutcome {
    /// The receiver answered with a status of 200 to 299.
    Sent {
        /// The number of bytes sent.
        size_bytes: u64,
        /// The SHA-256 of the bytes sent, hashed while sending, as 64 lower-case hex digits.
        sha256: String,
    },
    /// The upload failed: no answer in time, a status outside 200 to 299, or a file the agent
    /// could not send whole.
    Failed {
        /// One short line in the agent's words. It never holds the URL or a response body.
        error: String,
    },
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
    /// The packages this agent has on the box, as `repository:tag`.
    pub packages: Vec<String>,
    /// Every game server the agent knows, whatever its state.
    pub servers: Vec<Server>,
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
    List { servers: Vec<Server> },
    /// The new server, or the one the name already has for a repeated spawn, as it is now.
    Spawn { server: Server },
    /// The server has stopped, or had already ended.
    Stop,
    /// The ended server is gone, with its container and its files.
    Purge,
    /// What the server's console printed in answer to the command.
    Command { output: String },
    /// What the server reports about itself.
    Status(GameStatus),
    /// The newest lines of the server's log, oldest first, each cleaned as `log_tail` is.
    /// Empty when the server has no log.
    Logs { lines: Vec<String> },
    /// The files the ended server left, sorted by name, at most 256.
    Artifacts {
        artifacts: Vec<Artifact>,
        /// True when more than 256 files matched. Left out otherwise.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
    },
    /// The upload has begun. Its outcome follows as an `upload_done` event.
    Upload,
}

/// One file an ended server left, as it was when the agent read it for the listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Artifact {
    /// The path below the server's directory, with `/`. `server.log` is the server log.
    pub name: String,
    /// The size of the file, in bytes.
    pub size_bytes: u64,
    /// The SHA-256 of the file's content, as 64 lower-case hex digits.
    pub sha256: String,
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
    /// The agent already runs as many servers as it may.
    ServerLimit,
    /// The name of a `spawn` is taken by a server with another spec, or by an `unmanaged`
    /// server.
    NameConflict,
    /// The agent has no server with this name.
    UnknownServer,
    /// The server is not in a state that takes this request. The message names the state.
    NotReady,
    /// The game server did not answer in time. The command may still have run.
    Timeout,
    /// The game server refused the agent's console password.
    ConsoleLocked,
    /// The ended server has no artifact of this name now.
    UnknownArtifact,
    /// A code this version of the protocol does not know. Never sent.
    /// A receiver reads any value a newer peer adds as this one.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{GameStatus, PROTOCOL_VERSION, Player, ServerSpec, ServerState, ServerStatus};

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
    fn server(state: ServerState) -> Server {
        Server {
            spec: ServerSpec {
                name: "match-7".into(),
                package: "openarena:1".into(),
                settings: Default::default(),
                max_lifetime_secs: None,
                port: None,
            },
            status: ServerStatus {
                state,
                address: None,
                port: None,
                reason: None,
                message: None,
                exit_code: None,
                log_tail: None,
                container_id: None,
            },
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
            server: server(ServerState::Fetching),
        };
        assert_wire(
            result(1, body),
            json!({"type": "reply", "id": 1, "result": {"kind": "spawn", "server": {
                   "spec": {"name": "match-7", "package": "openarena:1"},
                   "status": {"state": "fetching"}}}}),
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
    fn purge_reply_wire_format() {
        assert_wire(
            result(2, ReplyBody::Purge),
            json!({"type": "reply", "id": 2, "result": {"kind": "purge"}}),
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
        let body = ReplyBody::Status(GameStatus {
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
    fn logs_reply_wire_format() {
        let body = ReplyBody::Logs {
            lines: vec!["a".into()],
        };
        assert_wire(
            result(5, body),
            json!({"type": "reply", "id": 5, "result": {"kind": "logs", "lines": ["a"]}}),
        );
    }

    #[test]
    fn artifacts_reply_wire_format() {
        let body = ReplyBody::Artifacts {
            artifacts: vec![
                Artifact {
                    name: "baseoa/games.log".into(),
                    size_bytes: 18234,
                    sha256: "9f2c".into(),
                },
                Artifact {
                    name: "server.log".into(),
                    size_bytes: 40961,
                    sha256: "03ab".into(),
                },
            ],
            more: false,
        };
        assert_wire(
            result(6, body),
            json!({"type": "reply", "id": 6, "result": {"kind": "artifacts", "artifacts": [
                   {"name": "baseoa/games.log", "size_bytes": 18234, "sha256": "9f2c"},
                   {"name": "server.log", "size_bytes": 40961, "sha256": "03ab"}]}}),
        );
    }

    #[test]
    fn an_artifacts_reply_says_more_only_when_true() {
        let body = ReplyBody::Artifacts {
            artifacts: vec![],
            more: true,
        };
        assert_wire(
            result(6, body),
            json!({"type": "reply", "id": 6,
                   "result": {"kind": "artifacts", "artifacts": [], "more": true}}),
        );
    }

    #[test]
    fn upload_reply_wire_format() {
        assert_wire(
            result(7, ReplyBody::Upload),
            json!({"type": "reply", "id": 7, "result": {"kind": "upload"}}),
        );
    }

    #[test]
    fn upload_done_event_wire_format() {
        let sent = Event::UploadDone {
            name: "duel-1".into(),
            artifact: "baseoa/games.log".into(),
            outcome: UploadOutcome::Sent {
                size_bytes: 18234,
                sha256: "9f2c".into(),
            },
        };
        assert_wire(
            AgentMessage::Event(sent),
            json!({"type": "upload_done", "name": "duel-1", "artifact": "baseoa/games.log",
                   "size_bytes": 18234, "sha256": "9f2c"}),
        );
        let failed = Event::UploadDone {
            name: "duel-1".into(),
            artifact: "baseoa/games.log".into(),
            outcome: UploadOutcome::Failed {
                error: "the server answered 403".into(),
            },
        };
        assert_wire(
            AgentMessage::Event(failed),
            json!({"type": "upload_done", "name": "duel-1", "artifact": "baseoa/games.log",
                   "error": "the server answered 403"}),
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
            (ErrorCode::ServerLimit, "server_limit"),
            (ErrorCode::NameConflict, "name_conflict"),
            (ErrorCode::UnknownServer, "unknown_server"),
            (ErrorCode::NotReady, "not_ready"),
            (ErrorCode::Timeout, "timeout"),
            (ErrorCode::ConsoleLocked, "console_locked"),
            (ErrorCode::UnknownArtifact, "unknown_artifact"),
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
        server.status.address = Some("192.0.2.10".into());
        server.status.port = Some(27960);
        assert_wire(
            AgentMessage::Event(Event::ServerState { server }),
            json!({"type": "server_state", "server": {
                   "spec": {"name": "match-7", "package": "openarena:1"},
                   "status": {"state": "ready", "address": "192.0.2.10", "port": 27960}}}),
        );
    }

    #[test]
    fn crashed_server_state_event_wire_format() {
        let mut server = server(ServerState::Crashed);
        server.status.address = Some("192.0.2.10".into());
        server.status.port = Some(27960);
        server.status.exit_code = Some(139);
        server.status.log_tail = Some(vec!["Sys_Error: boom".into()]);
        assert_wire(
            AgentMessage::Event(Event::ServerState { server }),
            json!({"type": "server_state", "server": {
                   "spec": {"name": "match-7", "package": "openarena:1"},
                   "status": {"state": "crashed", "address": "192.0.2.10", "port": 27960,
                              "exit_code": 139, "log_tail": ["Sys_Error: boom"]}}}),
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
            packages: vec!["arena:1".into()],
            servers: vec![server(ServerState::Fetching)],
        });
        assert_wire(
            msg,
            json!({
                "type": "hello",
                "protocol": "0.7",
                "agent_id": "agent-1",
                "agent_version": "0.1.0",
                "arch": "x86_64",
                "cores": 8,
                "memory_bytes": 17179869184u64,
                "max_servers": 4,
                "packages": ["arena:1"],
                "servers": [{"spec": {"name": "match-7", "package": "openarena:1"},
                             "status": {"state": "fetching"}}]
            }),
        );
    }
}
