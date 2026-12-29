/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The broker URL an operator passes. An accepted one reads back as the same URL from the config
//! file, holds no user name or password, and every address made from it stays at the broker.

#![no_main]

use gspawn::config::BrokerUrl;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let Ok(broker) = BrokerUrl::parse(text, true) else {
        return;
    };
    let shown = broker.to_string();
    let again = BrokerUrl::parse(&shown, true).expect("an accepted URL reads back");
    assert_eq!(again.to_string(), shown);
    for url in [
        broker.enroll(),
        broker.account_link(),
        broker.account_link_poll(),
    ] {
        assert!(broker.is_origin_of(&url), "{url} leaves {shown}");
    }
    assert!(matches!(broker.agent().scheme(), "ws" | "wss"));
});
