/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A message the broker sends to the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrokerMessage {
    /// The broker accepted the agent's hello.
    Welcome,
    /// Ask for the servers the agent knows. The agent answers with a reply carrying the same `id`.
    List { id: u64 },
}

impl BrokerMessage {
    /// The request ID, or None for a message that expects no reply.
    pub fn id(&self) -> Option<u64> {
        match self {
            BrokerMessage::Welcome => None,
            BrokerMessage::List { id } => Some(*id),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn list_request_wire_format() {
        let msg = BrokerMessage::List { id: 7 };
        assert_eq!(
            serde_json::to_value(&msg).unwrap(),
            json!({"type": "list", "id": 7})
        );
        assert_eq!(
            serde_json::from_value::<BrokerMessage>(json!({"type": "list", "id": 7})).unwrap(),
            msg
        );
        assert_eq!(msg.id(), Some(7));
    }

    #[test]
    fn welcome_wire_format() {
        let msg = BrokerMessage::Welcome;
        assert_eq!(
            serde_json::to_value(&msg).unwrap(),
            json!({"type": "welcome"})
        );
        assert_eq!(
            serde_json::from_value::<BrokerMessage>(json!({"type": "welcome"})).unwrap(),
            msg
        );
        assert_eq!(msg.id(), None);
    }
}
