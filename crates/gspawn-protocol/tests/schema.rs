/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

#[test]
fn checked_in_schema_is_current() {
    let on_disk = include_str!("../../../docs/protocol.schema.json");
    assert_eq!(on_disk, gspawn_protocol::schema(), "run `make schema`");
}
