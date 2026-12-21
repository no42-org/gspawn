/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Text from the broker, made safe to show to the operator.

/// The longest text shown, in characters.
const MAX_SHOWN: usize = 200;

/// Returns `text` with control characters escaped and anything past 200 characters cut.
/// The result cannot move the cursor, clear the screen or start a line of its own in a log.
pub(crate) fn printable(text: &str) -> String {
    let mut shown = String::new();
    for c in text.chars().take(MAX_SHOWN) {
        if c.is_control() {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    if text.chars().nth(MAX_SHOWN).is_some() {
        shown.push('…');
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_stays_as_it_is() {
        assert_eq!(printable("ungültiges Token"), "ungültiges Token");
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(printable("a\u{1b}[2J\r\nb"), "a\\u{1b}[2J\\r\\nb");
    }

    #[test]
    fn long_text_is_cut_and_marked() {
        let shown = printable(&"x".repeat(201));
        assert_eq!(shown, format!("{}…", "x".repeat(200)));
        assert_eq!(printable(&"x".repeat(200)), "x".repeat(200));
    }
}
