/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Trading a one-time enrollment token for a long-lived credential.

use std::error::Error;
use std::time::Duration;

use gspawn_protocol::{EnrollRefusal, EnrollRequest, EnrollResponse};

use crate::config::BrokerUrl;
use crate::tls::Trust;

/// Display for `Refused` carries the broker's message.
/// Display for `Unreachable` carries the cause, such as a certificate the agent does not trust.
/// No variant prints the token.
#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    #[error("broker refused enrollment: {0}")]
    Refused(String),
    #[error("cannot reach broker: {0}")]
    Unreachable(String),
    #[error("unexpected answer from broker: {0}")]
    BadResponse(String),
}

/// Trades a one-time token for the agent ID and long-lived credential the broker issues.
/// Gives up after 10 seconds. Never follows a redirect.
pub async fn enroll(
    broker: &BrokerUrl,
    token: &str,
    trust: &Trust,
) -> Result<EnrollResponse, EnrollError> {
    let client = trust
        .http_client_builder()
        .timeout(Duration::from_secs(10))
        // A redirect would resend the POST body, which holds the token, to another place.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("a client with preconfigured TLS builds");
    let response = client
        .post(broker.enroll())
        .json(&EnrollRequest {
            token: token.into(),
        })
        .send()
        .await
        .map_err(unreachable)?;
    let status = response.status();
    let body = response.bytes().await.map_err(unreachable)?;
    if status != reqwest::StatusCode::OK {
        let message = serde_json::from_slice::<EnrollRefusal>(&body)
            .map_or_else(|_| status.to_string(), |r| r.error);
        return Err(EnrollError::Refused(message));
    }
    serde_json::from_slice(&body)
        .map_err(|_| EnrollError::BadResponse("the answer is not the expected JSON".into()))
}

/// Keeps the whole cause chain: reqwest's own message names only the URL,
/// and the reason, such as `UnknownIssuer`, sits in its sources.
/// The URL holds no secret, and the token travels in the body, which no cause shows.
fn unreachable(error: reqwest::Error) -> EnrollError {
    let mut shown = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        shown.push_str(": ");
        shown.push_str(&e.to_string());
        cause = e.source();
    }
    EnrollError::Unreachable(shown)
}
