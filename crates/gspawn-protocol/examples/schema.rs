/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Prints the protocol JSON Schema. `make schema` redirects it to `docs/protocol.schema.json`.

fn main() {
    print!("{}", gspawn_protocol::schema());
}
