/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Trading a one-time enrollment token for a long-lived credential.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::BrokerUrl;
use crate::tls::Trust;

/// What the broker issued to a newly enrolled agent. Debug redacts `credential`.
pub struct Enrollment {
    pub agent_id: String,
    pub credential: String,
}

impl fmt::Debug for Enrollment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Enrollment")
            .field("agent_id", &self.agent_id)
            .field("credential", &"<redacted>")
            .finish()
    }
}

/// Display for `Refused` carries the broker's message. No variant prints the token.
#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    #[error("broker refused enrollment: {0}")]
    Refused(String),
    #[error("cannot reach broker: {0}")]
    Unreachable(String),
    #[error("unexpected answer from broker: {0}")]
    BadResponse(String),
}

#[derive(Serialize)]
struct Request<'a> {
    token: &'a str,
}

#[derive(Deserialize)]
struct Issued {
    agent_id: String,
    credential: String,
}

#[derive(Deserialize)]
struct Refusal {
    error: String,
}

/// Trades a one-time token for a long-lived credential.
pub async fn enroll(
    broker: &BrokerUrl,
    token: &str,
    trust: &Trust,
) -> Result<Enrollment, EnrollError> {
    let response = trust
        .http_client()
        .post(broker.enroll())
        .json(&Request { token })
        .send()
        .await
        .map_err(|e| EnrollError::Unreachable(e.to_string()))?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|e| EnrollError::Unreachable(e.to_string()))?;
    if status != reqwest::StatusCode::OK {
        let message = serde_json::from_slice::<Refusal>(&body)
            .map_or_else(|_| status.to_string(), |r| r.error);
        return Err(EnrollError::Refused(message));
    }
    let issued: Issued = serde_json::from_slice(&body)
        .map_err(|_| EnrollError::BadResponse("the answer is not the expected JSON".into()))?;
    Ok(Enrollment {
        agent_id: issued.agent_id,
        credential: issued.credential,
    })
}
