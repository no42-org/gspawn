/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// The protocol version this build speaks.
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// WebSocket close code a side sends when the other side's protocol major is incompatible.
pub const CLOSE_PROTOCOL_MISMATCH: u16 = 4000;

/// WebSocket close code the broker sends when it rejects the agent's credential.
pub const CLOSE_UNAUTHORIZED: u16 = 4001;

/// Serialises as the string "MAJOR.MINOR".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    /// True when both sides can talk: the majors are equal.
    pub fn is_compatible_with(self, other: ProtocolVersion) -> bool {
        self.major == other.major
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl Serialize for ProtocolVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ProtocolVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let parse = |part: &str| {
            // Digits only: u16::from_str would also accept a leading "+".
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse::<u16>().ok()
        };
        text.split_once('.')
            .and_then(|(major, minor)| {
                Some(ProtocolVersion {
                    major: parse(major)?,
                    minor: parse(minor)?,
                })
            })
            .ok_or_else(|| {
                de::Error::custom(format!(
                    "invalid protocol version {text:?}, expected MAJOR.MINOR"
                ))
            })
    }
}

impl JsonSchema for ProtocolVersion {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ProtocolVersion".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Protocol version as \"MAJOR.MINOR\".",
            "type": "string",
            "pattern": "^[0-9]+\\.[0-9]+$"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compatibility() {
        let v = |major, minor| ProtocolVersion { major, minor };
        assert!(v(0, 1).is_compatible_with(v(0, 9)));
        assert!(!v(0, 1).is_compatible_with(v(1, 0)));
        assert!(serde_json::from_str::<ProtocolVersion>("\"1\"").is_err());
        assert!(serde_json::from_str::<ProtocolVersion>("\"1.x\"").is_err());
        assert!(serde_json::from_str::<ProtocolVersion>("\"+1.2\"").is_err());
        assert!(serde_json::from_str::<ProtocolVersion>("1.2").is_err());
    }

    #[test]
    fn version_round_trip() {
        let json = serde_json::to_string(&PROTOCOL_VERSION).unwrap();
        assert_eq!(json, "\"0.1\"");
        assert_eq!(
            serde_json::from_str::<ProtocolVersion>(&json).unwrap(),
            PROTOCOL_VERSION
        );
    }
}
