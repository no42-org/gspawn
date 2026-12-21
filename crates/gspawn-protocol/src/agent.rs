/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{ProtocolVersion, ServerSummary};

/// A message the agent sends to the broker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessage {
    /// First message on a connection. Describes the agent and what it runs.
    Hello(Hello),
    /// The answer to one broker request.
    Reply(Reply),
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplyBody {
    List { servers: Vec<ServerSummary> },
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
pub enum ErrorCode {
    /// The request `type` is not one this agent knows. The message names it.
    UnknownRequest,
    /// The agent failed while handling a request it understood.
    Internal,
    /// A code this version of the protocol does not know. Never sent.
    /// A receiver reads any value a newer peer adds as this one.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{PROTOCOL_VERSION, ServerState};

    fn assert_wire(msg: AgentMessage, wire: Value) {
        assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
        assert_eq!(serde_json::from_value::<AgentMessage>(wire).unwrap(), msg);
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
        let msg = AgentMessage::Reply(Reply {
            id: 7,
            outcome: Outcome::Result(ReplyBody::List { servers: vec![] }),
        });
        assert_wire(
            msg,
            json!({"type": "reply", "id": 7, "result": {"kind": "list", "servers": []}}),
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
            servers: vec![ServerSummary {
                id: "s1".into(),
                label: "Main".into(),
                game: "valheim".into(),
                state: ServerState::Ready,
            }],
        });
        assert_wire(
            msg,
            json!({
                "type": "hello",
                "protocol": "0.1",
                "agent_id": "agent-1",
                "agent_version": "0.1.0",
                "arch": "x86_64",
                "cores": 8,
                "memory_bytes": 17179869184u64,
                "max_servers": 4,
                "games": [{"name": "valheim", "version": "1.2"}],
                "servers": [{"id": "s1", "label": "Main", "game": "valheim", "state": "ready"}]
            }),
        );
    }
}
