/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The enrollment token and the credentials issued for it.

use std::collections::HashMap;
use std::sync::Mutex;

use axum::extract::{Json, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gspawn_protocol::{EnrollRefusal, EnrollRequest, EnrollResponse};
use rand::distr::{Alphanumeric, SampleString};
use tokio::sync::broadcast;

use crate::{App, BrokerEvent};

pub(crate) struct Enrollment {
    token: String,
    events: broadcast::Sender<BrokerEvent>,
    issued: Mutex<Issued>,
}

#[derive(Default)]
struct Issued {
    /// Credential to the agent ID it was issued for.
    credentials: HashMap<String, String>,
    count: u64,
}

impl Enrollment {
    pub(crate) fn new(token: String, events: broadcast::Sender<BrokerEvent>) -> Enrollment {
        Enrollment {
            token,
            events,
            issued: Mutex::default(),
        }
    }

    /// The agent ID a credential was issued for.
    pub(crate) fn agent_for(&self, credential: &str) -> Option<String> {
        self.issued
            .lock()
            .unwrap()
            .credentials
            .get(credential)
            .cloned()
    }

    /// Issues a new agent ID and credential and emits `Enrolled` in the order of issue.
    pub(crate) fn issue(&self) -> EnrollResponse {
        let credential = new_credential();
        let mut issued = self.issued.lock().unwrap();
        issued.count += 1;
        let agent_id = format!("agent-{}", issued.count);
        issued
            .credentials
            .insert(credential.clone(), agent_id.clone());
        let _ = self.events.send(BrokerEvent::Enrolled {
            agent_id: agent_id.clone(),
        });
        EnrollResponse {
            agent_id,
            credential,
        }
    }

    /// Drops every credential of the agent but the one it connected with.
    pub(crate) fn settle(&self, agent_id: &str, credential: &str) {
        let mut issued = self.issued.lock().unwrap();
        issued
            .credentials
            .retain(|held, owner| owner != agent_id || held == credential);
    }

    /// One more credential for an agent that has an ID. The earlier ones keep working.
    pub(crate) fn reissue(&self, agent_id: &str) -> EnrollResponse {
        let credential = new_credential();
        let mut issued = self.issued.lock().unwrap();
        issued
            .credentials
            .insert(credential.clone(), agent_id.into());
        EnrollResponse {
            agent_id: agent_id.into(),
            credential,
        }
    }
}

fn new_credential() -> String {
    Alphanumeric.sample_string(&mut rand::rng(), 32)
}

/// The `POST /enroll` handler.
pub(crate) async fn enroll(
    State(app): State<App>,
    body: Result<Json<EnrollRequest>, JsonRejection>,
) -> Response {
    let enrollment = &app.shared.enrollment;
    match body {
        Ok(Json(request)) if request.token == enrollment.token => {
            Json(enrollment.issue()).into_response()
        }
        _ => {
            let status = StatusCode::UNAUTHORIZED;
            let _ = enrollment.events.send(BrokerEvent::Rejected {
                why: status.as_str().into(),
            });
            (
                status,
                Json(EnrollRefusal {
                    error: "invalid token".into(),
                }),
            )
                .into_response()
        }
    }
}
