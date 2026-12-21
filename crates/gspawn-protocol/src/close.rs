/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

/// Why a broker ends a connection it does not accept.
/// Each reason has a fixed WebSocket close code and reason string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The first frame is not a valid hello, or its protocol major differs from the broker's.
    ProtocolMismatch,
    /// The credential is unknown, or the hello's `agent_id` is not the one the credential belongs to.
    Unauthorized,
}

impl CloseReason {
    /// The WebSocket close code.
    pub fn code(self) -> u16 {
        match self {
            CloseReason::ProtocolMismatch => 4000,
            CloseReason::Unauthorized => 4001,
        }
    }

    /// The reason string sent with the close code.
    pub fn as_str(self) -> &'static str {
        match self {
            CloseReason::ProtocolMismatch => "protocol_mismatch",
            CloseReason::Unauthorized => "unauthorized",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_reasons_wire_values() {
        assert_eq!(CloseReason::ProtocolMismatch.code(), 4000);
        assert_eq!(CloseReason::ProtocolMismatch.as_str(), "protocol_mismatch");
        assert_eq!(CloseReason::Unauthorized.code(), 4001);
        assert_eq!(CloseReason::Unauthorized.as_str(), "unauthorized");
    }
}
