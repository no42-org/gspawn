/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The artifact globs of a package, one per line, matched against the path on the first line.
//! The path comes from the game, so matching has to end for each pair.
//! Every glob matches its own text, because `*`, `?` and `**` match themselves too.

#![no_main]

use gspawn::artifacts::Globs;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let mut lines = text.split('\n').map(String::from);
    let path = lines.next().unwrap_or_default();
    let texts: Vec<String> = lines.collect();
    let Ok(globs) = Globs::parse(&texts) else {
        return;
    };
    globs.matches(&path);
    for text in &texts {
        assert!(globs.matches(text), "{text:?} does not match itself");
    }
});
