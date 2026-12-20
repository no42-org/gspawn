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
mod schema;
mod server;
mod version;

pub use agent::{
    AgentMessage, ErrorCode, GameInfo, Hello, Outcome, ProtocolError, Reply, ReplyBody,
};
pub use broker::BrokerMessage;
pub use close::CloseReason;
pub use schema::schema;
pub use server::{ServerState, ServerSummary};
pub use version::{PROTOCOL_VERSION, ProtocolVersion};
