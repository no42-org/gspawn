/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use schemars::{SchemaGenerator, generate::SchemaSettings};
use serde_json::{Map, Value};

use crate::{
    AgentMessage, BrokerMessage, EnrollRefusal, EnrollRequest, EnrollResponse, PROTOCOL_VERSION,
};

/// The JSON Schema of every message, as pretty-printed JSON with a trailing newline.
///
/// The top-level definitions are `AgentMessage` and `BrokerMessage` for the WebSocket,
/// and `EnrollRequest`, `EnrollResponse` and `EnrollRefusal` for the enrollment request.
/// The root member `x-protocol-version` names the protocol version the schema describes.
/// It is deterministic, so a checked-in copy can be compared byte for byte.
pub fn schema() -> String {
    let mut generator = SchemaGenerator::new(SchemaSettings::draft2020_12());
    // Named types land in the generator's definitions, which is all we publish.
    generator.subschema_for::<AgentMessage>();
    generator.subschema_for::<BrokerMessage>();
    generator.subschema_for::<EnrollRequest>();
    generator.subschema_for::<EnrollResponse>();
    generator.subschema_for::<EnrollRefusal>();
    let defs = generator.take_definitions(true);

    // serde_json maps are sorted by key (no preserve_order), so the output is stable.
    let mut root = Map::new();
    root.insert(
        "$schema".into(),
        "https://json-schema.org/draft/2020-12/schema".into(),
    );
    root.insert("title".into(), "gspawn protocol".into());
    root.insert(
        "x-protocol-version".into(),
        PROTOCOL_VERSION.to_string().into(),
    );
    root.insert("$defs".into(), Value::Object(defs));
    let mut text =
        serde_json::to_string_pretty(&Value::Object(root)).expect("schema is valid JSON");
    text.push('\n');
    text
}
