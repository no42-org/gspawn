/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Enrolling by approval: the owner links the box to their account at the broker, in a browser.
//! This is not the WebSocket link of [`crate::link`], which needs the enrollment first.

use std::time::Duration;

use gspawn_protocol::{
    AccountLinkOffer, AccountLinkPoll, AccountLinkRequest, AccountLinkState, EnrollResponse,
};
use tokio::time::{Instant, sleep_until};
use url::Url;

use crate::broker_http::{BrokerHttp, PostError};
use crate::config::BrokerUrl;
use crate::enroll::{EnrollError, usable};
use crate::host::HostFacts;
use crate::printable::printable;
use crate::tls::Trust;

/// The longest the agent waits for the owner, whatever the broker says, in seconds.
const MAX_LIFETIME_SECS: u32 = 60 * 60;

/// The longest pause between two polls, whatever the broker says, in seconds.
const MAX_INTERVAL_SECS: u32 = 60;

/// What the owner needs to approve the link. Both texts are safe to print.
#[derive(Debug, Clone)]
pub struct Invitation {
    pub url: String,
    pub code: String,
}

/// An approved link. `account` and `box_name` are safe to print.
#[derive(Debug)]
pub struct Linked {
    pub enrollment: EnrollResponse,
    pub account: String,
    pub box_name: String,
}

/// Why the box is not linked. No variant prints a secret.
#[derive(Debug, thiserror::Error)]
pub enum AccountLinkError {
    #[error("this broker offers no links, pass an enrollment token in GSPAWN_TOKEN")]
    NotOffered,
    #[error("the broker sent a link to another site, expected one at {expected}")]
    ForeignUrl {
        /// The broker's own scheme, host and port.
        expected: String,
    },
    #[error("the link was rejected in the browser")]
    Rejected,
    #[error(
        "the link expired, run gspawn up again{}",
        .last_failure.as_ref().map(|why| format!("; the last poll failed: {why}")).unwrap_or_default()
    )]
    Expired {
        /// Why the last poll gave no answer, when it gave none.
        last_failure: Option<String>,
    },
    #[error(transparent)]
    Enroll(#[from] EnrollError),
}

/// Asks the broker for a link, hands it to `show`, and waits until the owner decides.
/// A link to any other site than the broker's is an error and never shown.
/// While it waits, a broker that does not answer or answers with an error is asked again.
/// Waits as long as the broker says, and at most an hour.
pub async fn link_account(
    broker: &BrokerUrl,
    host: &HostFacts,
    trust: &Trust,
    show: impl FnOnce(&Invitation),
) -> Result<Linked, AccountLinkError> {
    let http = BrokerHttp::new(trust);
    let request = AccountLinkRequest {
        hostname: host.hostname.clone(),
        arch: host.arch.clone(),
        cores: host.cores,
        memory_bytes: host.memory_bytes,
        agent_version: env!("CARGO_PKG_VERSION").into(),
    };
    let offer: AccountLinkOffer =
        http.post(broker.account_link(), &request)
            .await
            .map_err(|e| match e {
                PostError::Refused { status: 404, .. } => AccountLinkError::NotOffered,
                e => EnrollError::from(e).into(),
            })?;
    let url = Url::parse(&offer.url)
        .ok()
        .filter(|url| broker.is_origin_of(url))
        .ok_or_else(|| AccountLinkError::ForeignUrl {
            expected: broker.origin(),
        })?;

    let lifetime = offer.expires_in_secs.clamp(1, MAX_LIFETIME_SECS);
    let interval = offer.poll_interval_secs.clamp(1, MAX_INTERVAL_SECS);
    let deadline = Instant::now() + Duration::from_secs(lifetime.into());
    let interval = Duration::from_secs(interval.into());
    show(&Invitation {
        url: url.into(),
        code: printable(&offer.code),
    });

    let poll = AccountLinkPoll {
        poll_secret: offer.poll_secret,
    };
    loop {
        let next = (Instant::now() + interval).min(deadline);
        sleep_until(next).await;
        let last_failure = match http.post(broker.account_link_poll(), &poll).await {
            Ok(AccountLinkState::Approved {
                enrollment,
                account,
                box_name,
            }) => {
                return Ok(Linked {
                    enrollment: usable(enrollment)?,
                    account: printable(&account),
                    box_name: printable(&box_name),
                });
            }
            Ok(AccountLinkState::Rejected) => return Err(AccountLinkError::Rejected),
            Ok(AccountLinkState::Expired) => {
                return Err(AccountLinkError::Expired { last_failure: None });
            }
            Ok(AccountLinkState::Pending) => None,
            // The broker may be restarting, or a proxy may answer in its place.
            Err(e) => Some(EnrollError::from(e).to_string()),
        };
        // An approval in the last seconds counts, so the poll at the deadline comes first.
        if next == deadline {
            return Err(AccountLinkError::Expired { last_failure });
        }
    }
}
