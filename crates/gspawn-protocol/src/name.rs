/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

const UNMANAGED_PREFIX: &str = "unmanaged.";
const UNMANAGED_ID_LEN: usize = 12;

fn is_name_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

/// True when `name` is a server name a broker can pick.
/// It is 1 to 63 characters from `a-z`, `0-9` and `-`, and starts and ends with a letter or digit.
pub fn is_server_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.starts_with(is_name_char)
        && name.ends_with(is_name_char)
        && name.chars().all(|c| is_name_char(c) || c == '-')
}

/// The name of an unmanaged server that has no name of its own:
/// `unmanaged.` plus the first 12 characters of `container_id` that are in `a-z0-9`.
/// The `.` makes it a name no broker can pick.
/// `None` when the ID has no such character.
pub fn unmanaged_name(container_id: &str) -> Option<String> {
    let id: String = container_id
        .chars()
        .filter(|&c| is_name_char(c))
        .take(UNMANAGED_ID_LEN)
        .collect();
    (!id.is_empty()).then(|| format!("{UNMANAGED_PREFIX}{id}"))
}

/// True when `name` can address a server: a server name, or an `unmanaged.` name that
/// `unmanaged_name` can make.
pub fn is_server_ref(name: &str) -> bool {
    is_server_name(name)
        || name.strip_prefix(UNMANAGED_PREFIX).is_some_and(|id| {
            (1..=UNMANAGED_ID_LEN).contains(&id.len()) && id.chars().all(is_name_char)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_name_follows_the_rule() {
        for good in ["a", "0", "match-4711-map1", "a-b", &"a".repeat(63)] {
            assert!(is_server_name(good), "{good}");
        }
        for bad in [
            "",
            "-a",
            "a-",
            "A",
            "a_b",
            "a.b",
            "a/b",
            "..",
            "a b",
            "ä",
            &"a".repeat(64),
        ] {
            assert!(!is_server_name(bad), "{bad}");
        }
    }

    #[test]
    fn an_unmanaged_name_is_none_a_broker_can_pick() {
        let name = unmanaged_name("0123ABCdef456789abcd").unwrap();
        assert_eq!(name, "unmanaged.0123def45678");
        assert!(!is_server_name(&name));
        assert!(is_server_ref(&name));
        assert!(is_server_ref("match-1"));
        assert_eq!(unmanaged_name("ABC-_"), None);
        for bad in [
            "unmanaged.",
            "unmanaged.ABC",
            "unmanaged.a/b",
            "unmanaged.0123456789abc",
            "x.y",
        ] {
            assert!(!is_server_ref(bad), "{bad}");
        }
    }
}
