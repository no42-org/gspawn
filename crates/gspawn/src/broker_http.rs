/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's HTTP calls to its broker, before there is a WebSocket connection.

use std::error::Error;
use std::time::Duration;

use gspawn_protocol::EnrollRefusal;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::printable::printable;
use crate::tls::Trust;

/// The largest answer the agent reads, in bytes. A real answer is a few hundred.
const MAX_ANSWER: usize = 64 * 1024;

/// POSTs JSON to the broker. Gives up after 10 seconds, never follows a redirect,
/// and reads at most 64 KiB of an answer.
pub(crate) struct BrokerHttp {
    client: reqwest::Client,
}

/// Why a call gave no answer. No variant repeats the body that was sent or received,
/// except the broker's own refusal text.
#[derive(Debug)]
pub(crate) enum PostError {
    /// The broker answered with a status other than 200. `message` is printable.
    Refused {
        status: u16,
        message: String,
    },
    /// Carries the cause, such as a certificate the agent does not trust.
    Unreachable(String),
    BadResponse(String),
}

impl BrokerHttp {
    pub(crate) fn new(trust: &Trust) -> BrokerHttp {
        let client = trust
            .http_client_builder()
            .timeout(Duration::from_secs(10))
            // A redirect would resend the POST body, which holds a secret, to another place.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a client with preconfigured TLS builds");
        BrokerHttp { client }
    }

    pub(crate) async fn post<Q: Serialize, A: DeserializeOwned>(
        &self,
        url: Url,
        body: &Q,
    ) -> Result<A, PostError> {
        let mut response = self
            .client
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status();
        let mut answer = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
            if answer.len() + chunk.len() > MAX_ANSWER {
                return Err(PostError::BadResponse(
                    "the answer is larger than 64 KiB".into(),
                ));
            }
            answer.extend_from_slice(&chunk);
        }
        if status != reqwest::StatusCode::OK {
            let message = serde_json::from_slice::<EnrollRefusal>(&answer)
                .map_or_else(|_| status.to_string(), |r| printable(&r.error));
            return Err(PostError::Refused {
                status: status.as_u16(),
                message,
            });
        }
        serde_json::from_slice(&answer)
            .map_err(|_| PostError::BadResponse("the answer is not the expected JSON".into()))
    }
}

/// Keeps the whole cause chain: reqwest's own message names only the URL,
/// and the reason, such as `UnknownIssuer`, sits in its sources.
/// The URL holds no secret, and secrets travel in the body, which no cause shows.
fn unreachable(error: reqwest::Error) -> PostError {
    let mut shown = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        shown.push_str(": ");
        shown.push_str(&e.to_string());
        cause = e.source();
    }
    PostError::Unreachable(shown)
}
