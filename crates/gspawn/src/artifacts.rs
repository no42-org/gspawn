/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The files a server leaves behind, named by the globs of a package's `artifacts` key.

/// The most globs a definition lists.
const MAX_GLOBS: usize = 16;
/// The longest glob, in bytes.
const MAX_GLOB_BYTES: usize = 255;

/// The globs of a package's `artifacts` key.
///
/// A glob is split at `/`. The component `**` matches zero or more path components, except
/// at the end of a glob, where it matches one or more. In any other component `*` matches
/// any run of characters and `?` exactly one. Every other character stands for itself.
/// `*` and `?` match a leading dot too.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Globs {
    globs: Vec<Vec<Part>>,
}

/// One component of a glob.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    /// `**`.
    Any,
    Name(Vec<char>),
}

impl Globs {
    /// The reason a list is refused, in the words the other definition errors use
    /// ("has an artifacts glob that ...").
    pub fn parse(globs: &[String]) -> Result<Globs, String> {
        if globs.len() > MAX_GLOBS {
            return Err(format!("has more than {MAX_GLOBS} artifacts globs"));
        }
        let globs = globs
            .iter()
            .map(|g| parse_glob(g))
            .collect::<Result<_, _>>()?;
        Ok(Globs { globs })
    }

    /// True when `path`, a relative path with `/`, matches one of the globs.
    pub fn matches(&self, path: &str) -> bool {
        if path.is_empty() {
            return false;
        }
        let path: Vec<&str> = path.split('/').collect();
        self.globs.iter().any(|glob| components(glob, &path))
    }
}

fn parse_glob(glob: &str) -> Result<Vec<Part>, String> {
    if glob.is_empty() {
        return Err("has an artifacts glob that is empty".into());
    }
    if glob.len() > MAX_GLOB_BYTES {
        return Err(format!(
            "has an artifacts glob that is longer than {MAX_GLOB_BYTES} bytes"
        ));
    }
    if glob.chars().any(char::is_control) {
        return Err("has an artifacts glob with a control character".into());
    }
    if glob.starts_with('/') {
        return Err("has an artifacts glob that is absolute".into());
    }
    let mut parts: Vec<Part> = glob
        .split('/')
        .map(|part| match part {
            "" => Err("has an artifacts glob with an empty component".into()),
            ".." => Err("has an artifacts glob that leaves the server directory".into()),
            "**" => Ok(Part::Any),
            _ if part.contains("**") => {
                Err("has an artifacts glob with ** beside other characters".into())
            }
            _ => Ok(Part::Name(part.chars().collect())),
        })
        .collect::<Result<_, String>>()?;
    // `**/**` means `**`, and one component keeps the matcher's work small.
    parts.dedup_by(|a, b| *a == Part::Any && *b == Part::Any);
    Ok(parts)
}

/// True when the path components match the glob components.
/// Tracks the set of path positions reachable after each glob component, so the work is
/// bounded by glob components times path components times the cost of one name match.
fn components(glob: &[Part], path: &[&str]) -> bool {
    let n = path.len();
    let mut reach = vec![false; n + 1];
    reach[0] = true;
    for (i, part) in glob.iter().enumerate() {
        let mut next = vec![false; n + 1];
        match part {
            Part::Any => {
                // A trailing `**` needs a component, so `demos/**` does not name `demos`.
                let needs_one = i + 1 == glob.len();
                if let Some(first) = reach.iter().position(|&r| r) {
                    let from = if needs_one { first + 1 } else { first };
                    for slot in next.iter_mut().skip(from) {
                        *slot = true;
                    }
                }
            }
            Part::Name(pattern) => {
                for k in (0..n).filter(|&k| reach[k]) {
                    let name: Vec<char> = path[k].chars().collect();
                    next[k + 1] = name_matches(pattern, &name);
                }
            }
        }
        reach = next;
    }
    reach[n]
}

/// True when `name` matches `pattern`, where `*` is any run and `?` one character.
/// Greedy scan with one backtrack point, so it takes at most pattern times name steps.
fn name_matches(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    // The pattern position after the last `*` and the name position it has consumed up to.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p + 1, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    star = Some((sp, sn + 1));
                    p = sp;
                    n = sn + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn globs(list: &[&str]) -> Result<Globs, String> {
        Globs::parse(&list.iter().map(|g| g.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_glob_matches_as_the_contract_says() {
        let table = [
            ("baseoa/games.log", "baseoa/games.log", true),
            ("baseoa/games.log", "baseoa/games.log.1", false),
            ("baseoa/*.log", "baseoa/games.log", true),
            ("baseoa/*.log", "baseoa/sub/games.log", false),
            ("*/games.log", "baseoa/games.log", true),
            ("*/games.log", "games.log", false),
            ("*/games.log", "a/b/games.log", false),
            ("**/games.log", "games.log", true),
            ("**/games.log", "baseoa/games.log", true),
            ("**/games.log", "a/b/games.log", true),
            ("demos/**", "demos/a", true),
            ("demos/**", "demos/a/b", true),
            ("demos/**", "demos", false),
            ("a/**/b", "a/b", true),
            ("a/**/b", "a/x/y/b", true),
            ("?.log", "a.log", true),
            ("?.log", "ab.log", false),
            ("*", ".hidden", true),
            ("?", "é", true),
            ("*.log", "é.log", true),
        ];
        for (glob, path, expected) in table {
            assert_eq!(
                globs(&[glob]).unwrap().matches(path),
                expected,
                "{glob} on {path}"
            );
        }
    }

    #[test]
    fn each_refused_glob_names_its_fault() {
        let long = "a".repeat(256);
        let cases = [
            ("", "empty"),
            ("/abs", "absolute"),
            ("a/../b", "leaves the server directory"),
            ("..", "leaves the server directory"),
            ("a//b", "empty component"),
            ("a/", "empty component"),
            ("a**b", "beside other characters"),
            ("a\nb", "control character"),
            (long.as_str(), "longer than 255 bytes"),
        ];
        for (glob, fault) in cases {
            let reason = globs(&[glob]).unwrap_err();
            assert!(reason.starts_with("has an artifacts glob"), "{reason}");
            assert!(reason.contains(fault), "{glob:?}: {reason}");
        }
        let seventeen = ["a"; 17];
        assert!(globs(&seventeen).unwrap_err().contains("more than 16"));
        assert!(globs(&seventeen[..16]).is_ok());
    }

    #[test]
    fn an_empty_list_matches_nothing() {
        let none = globs(&[]).unwrap();
        assert_eq!(none, Globs::default());
        assert!(!none.matches("baseoa/games.log"));
    }

    #[test]
    fn an_empty_path_matches_nothing() {
        assert!(!globs(&["*"]).unwrap().matches(""));
        assert!(!globs(&["**"]).unwrap().matches(""));
    }

    #[test]
    fn a_pathological_glob_and_path_finish_fast() {
        let started = std::time::Instant::now();
        // The largest allowed globs: 255 bytes, 16 of them.
        let stars = format!("{}b", "*a".repeat(127));
        let deep = format!("{}x", "**/".repeat(84));
        let set = globs(&[&stars, &deep]).unwrap();
        let long_name = "a".repeat(5000);
        assert!(!set.matches(&long_name));
        let deep_path = "a/".repeat(5000);
        assert!(!set.matches(&deep_path));
        let both = format!("{}/{}", "a".repeat(5000), "a/".repeat(2000));
        assert!(!set.matches(&both));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn adjacent_double_stars_mean_one() {
        let set = globs(&["a/**/**/b"]).unwrap();
        assert!(set.matches("a/b"));
        assert!(set.matches("a/x/y/b"));
        assert!(!set.matches("a/x"));
    }
}
