/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Wire types shared by gspawn and its brokers.
//!
//! Every message is a JSON text frame.
//! The checked-in `docs/protocol.schema.json` is generated from these types.

/// Close reason that goes with `CLOSE_PROTOCOL_MISMATCH`.
pub const CLOSE_REASON_PROTOCOL_MISMATCH: &str = "protocol_mismatch";

/// Close reason that goes with `CLOSE_UNAUTHORIZED`.
pub const CLOSE_REASON_UNAUTHORIZED: &str = "unauthorized";

mod agent;
mod broker;
mod schema;
mod server;
mod version;

pub use agent::{
    AgentMessage, ErrorCode, GameInfo, Hello, Outcome, ProtocolError, Reply, ReplyBody,
};
pub use broker::BrokerMessage;
pub use schema::schema;
pub use server::{ServerState, ServerSummary};
pub use version::{CLOSE_PROTOCOL_MISMATCH, CLOSE_UNAUTHORIZED, PROTOCOL_VERSION, ProtocolVersion};
