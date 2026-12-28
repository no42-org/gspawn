/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The open requests to link a box to an account, from the first call to the agent's connect.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{Json, State};
use axum::http::{HeaderMap, StatusCode, header::HOST};
use gspawn_protocol::{AccountLinkOffer, AccountLinkPoll, AccountLinkRequest, AccountLinkState};
use rand::distr::{Alphanumeric, SampleString};
use tokio::sync::broadcast;

use crate::enroll::Enrollment;
use crate::{App, BrokerEvent};

/// The consonants RFC 8628 suggests: no digit and no vowel, so no look-alikes and no words.
const CODE_LETTERS: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";

const POLL_INTERVAL_SECS: u32 = 1;

/// How long a decision stays there for the agent after the time to decide is over.
/// The agent's last poll comes late: its clock starts after the broker's, and a poll may take
/// 10 seconds.
const COLLECT_WITHIN: Duration = Duration::from_secs(90);

pub(crate) struct AccountLinks {
    lifetime: Duration,
    events: broadcast::Sender<BrokerEvent>,
    open: Mutex<Vec<Link>>,
}

struct Link {
    hostname: String,
    code: String,
    poll_secret: String,
    /// When the time to decide is over.
    expires: Instant,
    decision: Decision,
}

enum Decision {
    Waiting,
    Approved {
        agent_id: String,
        account: String,
        box_name: String,
    },
    Rejected,
}

impl Link {
    fn is_expired(&self) -> bool {
        Instant::now() >= self.expires
    }
}

impl AccountLinks {
    pub(crate) fn new(lifetime: Duration, events: broadcast::Sender<BrokerEvent>) -> AccountLinks {
        AccountLinks {
            lifetime,
            events,
            open: Mutex::default(),
        }
    }

    /// Opens a link for a box and emits `AccountLinkRequested`.
    /// `base` is the broker's URL without a trailing slash.
    fn offer(&self, base: &str, request: AccountLinkRequest) -> AccountLinkOffer {
        let code = new_code();
        let poll_secret = Alphanumeric.sample_string(&mut rand::rng(), 32);
        self.with_links(|links| {
            links.push(Link {
                hostname: request.hostname.clone(),
                code: code.clone(),
                poll_secret: poll_secret.clone(),
                expires: Instant::now() + self.lifetime,
                decision: Decision::Waiting,
            });
        });
        let _ = self.events.send(BrokerEvent::AccountLinkRequested {
            code: code.clone(),
            request,
        });
        AccountLinkOffer {
            url: format!("{base}/link/{code}"),
            code,
            poll_secret,
            expires_in_secs: self.lifetime.as_secs().try_into().unwrap_or(u32::MAX),
            poll_interval_secs: POLL_INTERVAL_SECS,
        }
    }

    /// Enrolls the box of an undecided link with this code. False when there is none.
    /// `box_name` is the box's host name when left out.
    pub(crate) fn approve(
        &self,
        enrollment: &Enrollment,
        code: &str,
        account: &str,
        box_name: Option<&str>,
    ) -> bool {
        self.decide(code, |hostname| Decision::Approved {
            agent_id: enrollment.issue().agent_id,
            account: account.into(),
            box_name: box_name.unwrap_or(hostname).into(),
        })
    }

    /// False when there is no undecided link with this code.
    pub(crate) fn reject(&self, code: &str) -> bool {
        self.decide(code, |_| Decision::Rejected)
    }

    /// Ends the link the agent came from: it has a credential that works.
    pub(crate) fn agent_connected(&self, connected: &str) {
        self.with_links(|links| {
            links.retain(|link| {
                !matches!(&link.decision, Decision::Approved { agent_id, .. } if agent_id == connected)
            });
        });
    }

    fn poll(&self, enrollment: &Enrollment, poll_secret: &str) -> AccountLinkState {
        self.with_links(|links| {
            let Some(link) = links.iter().find(|link| link.poll_secret == poll_secret) else {
                return AccountLinkState::Expired;
            };
            match &link.decision {
                Decision::Waiting if link.is_expired() => AccountLinkState::Expired,
                Decision::Waiting => AccountLinkState::Pending,
                Decision::Rejected => AccountLinkState::Rejected,
                // A new credential each time, because the answer before may have been lost.
                // The ones before keep working, because a poll may arrive late, after the agent
                // stored the answer to a newer one.
                Decision::Approved {
                    agent_id,
                    account,
                    box_name,
                } => AccountLinkState::Approved {
                    enrollment: enrollment.reissue(agent_id),
                    account: account.clone(),
                    box_name: box_name.clone(),
                },
            }
        })
    }

    /// `decision` gets the host name of the box.
    fn decide(&self, code: &str, decision: impl FnOnce(&str) -> Decision) -> bool {
        self.with_links(|links| {
            let undecided = links.iter_mut().find(|link| {
                link.code == code
                    && matches!(link.decision, Decision::Waiting)
                    && !link.is_expired()
            });
            match undecided {
                Some(link) => {
                    link.decision = decision(&link.hostname);
                    true
                }
                None => false,
            }
        })
    }

    /// Runs `work` on the links an agent may still ask for.
    fn with_links<T>(&self, work: impl FnOnce(&mut Vec<Link>) -> T) -> T {
        let mut links = self.open.lock().unwrap();
        links.retain(|link| link.expires.elapsed() < COLLECT_WITHIN);
        work(&mut links)
    }
}

/// Eight random letters as `XXXX-XXXX`.
fn new_code() -> String {
    let mut code = String::from_utf8(
        (0..8)
            .map(|_| CODE_LETTERS[rand::random_range(0..CODE_LETTERS.len())])
            .collect(),
    )
    .expect("the letters are ASCII");
    code.insert(4, '-');
    code
}

/// The `POST /link` handler.
/// The page is on the host the agent called, because the agent refuses any other.
pub(crate) async fn start(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<AccountLinkRequest>,
) -> Result<Json<AccountLinkOffer>, StatusCode> {
    let host = headers.get(HOST).and_then(|host| host.to_str().ok());
    let host = host.ok_or(StatusCode::BAD_REQUEST)?;
    let base = format!("{}://{host}", app.scheme);
    Ok(Json(app.shared.account_links.offer(&base, request)))
}

/// The `POST /link/poll` handler.
pub(crate) async fn poll(
    State(app): State<App>,
    Json(poll): Json<AccountLinkPoll>,
) -> Json<AccountLinkState> {
    let shared = &app.shared;
    Json(
        shared
            .account_links
            .poll(&shared.enrollment, &poll.poll_secret),
    )
}
