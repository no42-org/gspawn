/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Wire types shared by gspawn and its brokers.
//!
//! Every message is a JSON text frame.
//! The checked-in `docs/protocol.schema.json` is generated from these types.

mod account_link;
mod agent;
mod broker;
mod close;
mod enroll;
mod name;
mod package;
mod schema;
mod server;
mod version;

pub use account_link::{AccountLinkOffer, AccountLinkPoll, AccountLinkRequest, AccountLinkState};
pub use agent::{
    AgentMessage, Artifact, ErrorCode, Event, Hello, Outcome, ProtocolError, Reply, ReplyBody,
    UploadOutcome,
};
pub use broker::{
    BrokerMessage, Call, DEFAULT_MAX_LIFETIME_SECS, RegistryLogin, Request, Spawn, Unreadable,
    UploadUrl, Welcome,
};
pub use close::CloseReason;
pub use enroll::{EnrollRefusal, EnrollRequest, EnrollResponse};
pub use name::{is_server_name, is_server_ref, unmanaged_name};
pub use package::is_package_name;
pub use schema::schema;
pub use server::{EndReason, GameStatus, Player, Server, ServerSpec, ServerState, ServerStatus};
pub use version::{PROTOCOL_VERSION, ProtocolVersion};
