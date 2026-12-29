/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! A text frame from the broker. A message the agent accepts survives the way back to the wire,
//! and a refusal never carries a control character into a log.

#![no_main]

use gspawn_protocol::{BrokerMessage, Outcome, Unreadable};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    match BrokerMessage::parse(text) {
        Ok(message) => {
            let wire = serde_json::to_string(&message).expect("a message serializes");
            assert_eq!(BrokerMessage::parse(&wire), Ok(message));
        }
        Err(Unreadable::Answer(reply)) => {
            let Outcome::Error(error) = reply.outcome else {
                panic!("a refusal is an error");
            };
            assert!(!error.message.chars().any(char::is_control));
        }
        Err(Unreadable::Drop(reason)) => assert!(!reason.chars().any(char::is_control)),
    }
});
