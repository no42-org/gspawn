/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Trading a one-time enrollment token for a long-lived credential.

use gspawn_protocol::{EnrollRequest, EnrollResponse};

use crate::broker_http::{BrokerHttp, PostError};
use crate::config::BrokerUrl;
use crate::tls::Trust;

/// Display for `Refused` carries the broker's message, made printable and cut to 200 characters.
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

impl From<PostError> for EnrollError {
    fn from(error: PostError) -> EnrollError {
        match error {
            PostError::Refused { message, .. } => EnrollError::Refused(message),
            PostError::Unreachable(cause) => EnrollError::Unreachable(cause),
            PostError::BadResponse(what) => EnrollError::BadResponse(what),
        }
    }
}

/// Trades a one-time token for the agent ID and long-lived credential the broker issues.
/// Gives up after 10 seconds. Never follows a redirect.
/// The agent ID it returns is not empty and holds no whitespace or control character.
/// The credential is not empty and is visible ASCII, so it fits an `Authorization` header.
pub async fn enroll(
    broker: &BrokerUrl,
    token: &str,
    trust: &Trust,
) -> Result<EnrollResponse, EnrollError> {
    let request = EnrollRequest {
        token: token.into(),
    };
    usable(
        BrokerHttp::new(trust)
            .post(broker.enroll(), &request)
            .await?,
    )
}

/// Refuses an agent ID or a credential the agent could never connect with,
/// before anything is stored.
pub(crate) fn usable(answer: EnrollResponse) -> Result<EnrollResponse, EnrollError> {
    let id = &answer.agent_id;
    if id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(EnrollError::BadResponse(
            "the agent ID is empty or holds whitespace or a control character".into(),
        ));
    }
    let credential = &answer.credential;
    if credential.is_empty() || !credential.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(EnrollError::BadResponse(
            "the credential is empty or holds something other than visible ASCII".into(),
        ));
    }
    Ok(answer)
}
