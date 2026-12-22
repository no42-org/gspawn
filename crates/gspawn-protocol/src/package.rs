/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

/// True when `name` is a package name: `repository:tag`.
/// Each part is 1 to 64 characters from `a-z`, `0-9`, `.`, `_` and `-`, and starts with a
/// letter or digit.
/// There is no `/`, no digest and no default tag.
pub fn is_package_name(name: &str) -> bool {
    let part = |part: &str| {
        (1..=64).contains(&part.len())
            && part.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && part
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
    };
    name.split_once(':')
        .is_some_and(|(repository, tag)| part(repository) && part(tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_name_is_a_repository_and_a_tag() {
        for good in [
            "quake3-ioq3:1",
            "gspawn-openarena:1",
            "a:b",
            "q3.cpma_x:1.52-r2",
        ] {
            assert!(is_package_name(good), "{good}");
        }
        let long = format!("{}:1", "a".repeat(65));
        for bad in [
            "",
            "quake3",
            "quake3:",
            ":1",
            "quake3:1:2",
            "mcl2k/quake3:1",
            "Quake3:1",
            "quake3:latest ",
            "-quake3:1",
            "quake3:.1",
            "quake3@sha256:00",
            long.as_str(),
        ] {
            assert!(!is_package_name(bad), "{bad}");
        }
    }
}
