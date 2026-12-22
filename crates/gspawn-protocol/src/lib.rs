/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Wire types shared by gspawn and its brokers.
//!
//! Every message is a JSON text frame.
//! The checked-in `docs/protocol.schema.json` is generated from these types.

mod agent;
mod broker;
mod close;
mod enroll;
mod package;
mod schema;
mod server;
mod version;

pub use agent::{
    AgentMessage, ErrorCode, Event, GameInfo, Hello, Outcome, ProtocolError, Reply, ReplyBody,
};
pub use broker::{BrokerMessage, Call, Request, Spawn, SpawnFile, Unreadable, Welcome};
pub use close::CloseReason;
pub use enroll::{EnrollRefusal, EnrollRequest, EnrollResponse};
pub use package::is_package_name;
pub use schema::schema;
pub use server::{EndReason, Player, ServerState, ServerStatus, ServerSummary};
pub use version::{PROTOCOL_VERSION, ProtocolVersion};
