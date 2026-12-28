/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The bodies of `POST <broker>/link` and `POST <broker>/link/poll`, sent as
//! `Content-Type: application/json`.
//! With them a person links a box to their account at the broker, in a browser.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::EnrollResponse;

/// What the agent posts to `/link`: the box a person is about to link.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AccountLinkRequest {
    /// The box's own host name. Empty when it has none. Untrusted text for the broker.
    pub hostname: String,
    /// CPU architecture, for example `x86_64`.
    pub arch: String,
    /// Logical cores.
    pub cores: u32,
    /// Total physical memory in bytes.
    pub memory_bytes: u64,
    /// The agent's own version.
    pub agent_version: String,
}

/// The broker's answer to an `AccountLinkRequest`, with status 200. Debug redacts `poll_secret`.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AccountLinkOffer {
    /// The page where the owner approves the link.
    /// It has the scheme, host and port of the broker URL.
    pub url: String,
    /// What the terminal and the page both show, for the owner to compare. Such as `KDWP-TRXM`.
    pub code: String,
    /// The secret the agent polls with.
    pub poll_secret: String,
    /// How long the owner has to decide, in seconds.
    pub expires_in_secs: u32,
    /// How long the agent waits between two polls, in seconds.
    pub poll_interval_secs: u32,
}

/// What the agent posts to `/link/poll`. Debug redacts `poll_secret`.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AccountLinkPoll {
    /// The secret of the `AccountLinkOffer`.
    pub poll_secret: String,
}

/// The broker's answer to an `AccountLinkPoll`, with status 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AccountLinkState {
    /// The owner has not decided yet.
    Pending,
    /// The box is linked. Until the agent connects, each poll answers with a new credential.
    /// They all work until the agent connects with one.
    Approved {
        enrollment: EnrollResponse,
        /// The name of the account the box belongs to now.
        account: String,
        /// The name of the box in that account.
        box_name: String,
    },
    /// The owner refused.
    Rejected,
    /// The time is over without a decision, or the broker does not know the poll secret.
    Expired,
}

impl fmt::Debug for AccountLinkOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountLinkOffer")
            .field("url", &self.url)
            .field("code", &self.code)
            .field("poll_secret", &"<redacted>")
            .field("expires_in_secs", &self.expires_in_secs)
            .field("poll_interval_secs", &self.poll_interval_secs)
            .finish()
    }
}

impl fmt::Debug for AccountLinkPoll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountLinkPoll")
            .field("poll_secret", &"<redacted>")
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

    fn offer() -> AccountLinkOffer {
        AccountLinkOffer {
            url: "https://broker.example/link/KDWP-TRXM".into(),
            code: "KDWP-TRXM".into(),
            poll_secret: "s3cret".into(),
            expires_in_secs: 600,
            poll_interval_secs: 2,
        }
    }

    #[test]
    fn account_link_request_wire_format() {
        assert_wire(
            AccountLinkRequest {
                hostname: "scummbar".into(),
                arch: "x86_64".into(),
                cores: 2,
                memory_bytes: 1 << 31,
                agent_version: "0.3.0".into(),
            },
            json!({"hostname": "scummbar", "arch": "x86_64", "cores": 2,
                   "memory_bytes": 2147483648u64, "agent_version": "0.3.0"}),
        );
    }

    #[test]
    fn account_link_offer_wire_format() {
        assert_wire(
            offer(),
            json!({"url": "https://broker.example/link/KDWP-TRXM", "code": "KDWP-TRXM",
                   "poll_secret": "s3cret", "expires_in_secs": 600, "poll_interval_secs": 2}),
        );
    }

    #[test]
    fn account_link_poll_wire_format() {
        assert_wire(
            AccountLinkPoll {
                poll_secret: "s3cret".into(),
            },
            json!({"poll_secret": "s3cret"}),
        );
    }

    #[test]
    fn account_link_state_wire_format() {
        assert_wire(AccountLinkState::Pending, json!({"state": "pending"}));
        assert_wire(AccountLinkState::Rejected, json!({"state": "rejected"}));
        assert_wire(AccountLinkState::Expired, json!({"state": "expired"}));
        assert_wire(
            AccountLinkState::Approved {
                enrollment: EnrollResponse {
                    agent_id: "agent-1".into(),
                    credential: "s3cret".into(),
                },
                account: "ronny".into(),
                box_name: "scummbar".into(),
            },
            json!({"state": "approved", "account": "ronny", "box_name": "scummbar",
                   "enrollment": {"agent_id": "agent-1", "credential": "s3cret"}}),
        );
    }

    #[test]
    fn debug_hides_the_poll_secret() {
        let poll = AccountLinkPoll {
            poll_secret: "s3cret".into(),
        };
        assert!(!format!("{poll:?}").contains("s3cret"));
        let shown = format!("{:?}", offer());
        assert!(
            shown.contains("KDWP-TRXM") && !shown.contains("s3cret"),
            "{shown}"
        );
    }
}
