/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

#[test]
fn checked_in_schema_is_current() {
    let on_disk = include_str!("../../../docs/protocol.schema.json");
    assert_eq!(on_disk, gspawn_protocol::schema(), "run `make schema`");
}

#[test]
fn every_top_level_body_has_a_definition() {
    let schema: serde_json::Value = serde_json::from_str(&gspawn_protocol::schema()).unwrap();
    for name in [
        "AgentMessage",
        "BrokerMessage",
        "EnrollRequest",
        "EnrollResponse",
        "EnrollRefusal",
        "AccountLinkRequest",
        "AccountLinkOffer",
        "AccountLinkPoll",
        "AccountLinkState",
    ] {
        assert!(schema["$defs"].get(name).is_some(), "{name} is missing");
    }
}

#[test]
fn the_schema_names_the_protocol_version() {
    let schema: serde_json::Value = serde_json::from_str(&gspawn_protocol::schema()).unwrap();
    assert_eq!(
        schema["x-protocol-version"],
        gspawn_protocol::PROTOCOL_VERSION.to_string()
    );
}
