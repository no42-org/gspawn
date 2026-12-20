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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Hello {
    pub protocol: ProtocolVersion,
    pub agent_id: String,
    pub agent_version: String,
    /// CPU architecture, such as "x86_64" or "aarch64".
    pub arch: String,
    pub cores: u32,
    pub memory_bytes: u64,
    pub max_servers: u32,
    pub games: Vec<GameInfo>,
    pub servers: Vec<ServerSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GameInfo {
    pub name: String,
    pub version: String,
}

/// Answer to the request with the same `id`.
/// Carries either a `result` or an `error` member.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Reply {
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnknownRequest,
    Internal,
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
