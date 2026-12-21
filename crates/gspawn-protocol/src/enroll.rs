/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The bodies of `POST <broker>/enroll`, sent as `Content-Type: application/json`.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What the agent posts to enroll. Debug redacts `token`.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollRequest {
    /// The one-time enrollment token the operator gave the agent.
    pub token: String,
}

/// The broker's answer to an accepted enrollment, with status 200. Debug redacts `credential`.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollResponse {
    /// The agent's ID from now on. The agent sends it in every hello.
    /// Not empty, and without whitespace or control characters.
    pub agent_id: String,
    /// The secret the agent presents as `Authorization: Bearer <credential>` on every connection.
    /// Not empty, and visible ASCII only.
    pub credential: String,
}

/// The broker's answer to a refused enrollment, with a status other than 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollRefusal {
    /// Why the broker refused, for the operator to read.
    pub error: String,
}

impl fmt::Debug for EnrollRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollRequest")
            .field("token", &"<redacted>")
            .finish()
    }
}

impl fmt::Debug for EnrollResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollResponse")
            .field("agent_id", &self.agent_id)
            .field("credential", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use super::*;

    fn assert_wire<T>(value: T, wire: Value)
    where
        T: Serialize + DeserializeOwned + PartialEq + fmt::Debug,
    {
        assert_eq!(serde_json::to_value(&value).unwrap(), wire);
        assert_eq!(serde_json::from_value::<T>(wire).unwrap(), value);
    }

    #[test]
    fn enroll_request_wire_format() {
        let request = EnrollRequest {
            token: "t0ken".into(),
        };
        assert_wire(request, json!({"token": "t0ken"}));
    }

    #[test]
    fn enroll_response_wire_format() {
        let response = EnrollResponse {
            agent_id: "agent-1".into(),
            credential: "Zq8rX2vLk9TnWb4YcHs7JmPd3FgA6eRu".into(),
        };
        assert_wire(
            response,
            json!({"agent_id": "agent-1", "credential": "Zq8rX2vLk9TnWb4YcHs7JmPd3FgA6eRu"}),
        );
    }

    #[test]
    fn enroll_refusal_wire_format() {
        let refusal = EnrollRefusal {
            error: "invalid token".into(),
        };
        assert_wire(refusal, json!({"error": "invalid token"}));
    }

    #[test]
    fn debug_hides_the_token_and_the_credential() {
        let request = EnrollRequest {
            token: "s3cret-token".into(),
        };
        let response = EnrollResponse {
            agent_id: "agent-1".into(),
            credential: "s3cret-credential".into(),
        };
        assert!(!format!("{request:?}").contains("s3cret"));
        let shown = format!("{response:?}");
        assert!(
            shown.contains("agent-1") && !shown.contains("s3cret"),
            "{shown}"
        );
    }
}
