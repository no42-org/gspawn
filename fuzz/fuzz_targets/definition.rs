/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The definition a package image carries. An accepted one fills every placeholder of its
//! command from its default settings, runs it as a user other than root and writes its config
//! below the server directory.

#![no_main]

use std::collections::BTreeMap;
use std::path::Component;

use gspawn::packages::Definition;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let Ok(definition) = Definition::parse(text) else {
        return;
    };
    let Ok(command) = definition.command(&BTreeMap::new()) else {
        panic!("the default settings are refused");
    };
    let args = command.on(27960);
    assert!(!args.is_empty());
    assert!(
        !args.iter().any(|arg| arg.contains(['{', '}'])),
        "a placeholder is left in {args:?}"
    );
    assert!(definition.user.0 != 0 && definition.user.1 != 0);
    assert!(
        (definition.config_path.components())
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
    );
});
