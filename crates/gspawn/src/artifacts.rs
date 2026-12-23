/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The files a server leaves behind, named by the globs of a package's `artifacts` key.

use crate::beneath::Beneath;
use gspawn_protocol::Artifact;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// The name of the server log in a listing.
pub const SERVER_LOG: &str = "server.log";
/// The most artifacts a listing holds, the server log counted.
pub const MAX_ARTIFACTS: usize = 256;
/// The longest artifact name, in bytes.
const MAX_NAME_BYTES: usize = 255;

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

/// The files an ended server left: what its package's globs match below its directory,
/// and its server log.
///
/// The server log is listed and opened whatever the game wrote to its directory: the game
/// can neither push it out of a full listing nor block it with a directory the walk refuses.
pub struct Artifacts {
    server_dir: PathBuf,
    server_log: PathBuf,
    globs: Globs,
}

/// One artifact, open. Size and content belong to this one file, whatever happens to its name.
pub struct Opened {
    pub file: File,
    /// The size of the file when it was opened.
    /// A game that still writes the file may grow it past this size. A reader stops here.
    pub size_bytes: u64,
}

impl Artifacts {
    /// The artifacts below `server_dir` that `globs` match, and `server_log`, which the agent
    /// writes, under the name `SERVER_LOG`.
    pub fn new(server_dir: PathBuf, server_log: PathBuf, globs: Globs) -> Artifacts {
        Artifacts {
            server_dir,
            server_log,
            globs,
        }
    }

    /// At most `MAX_ARTIFACTS` artifacts sorted by name, each hashed now, and whether more of
    /// the game's files matched. The server log is always among them when its file exists,
    /// so the game's files then fill one place less. Blocks on file reads: call it off the
    /// async threads.
    pub fn list(&self) -> io::Result<(Vec<Artifact>, bool)> {
        let found = self.find()?;
        let mut artifacts = Vec::new();
        for name in &found.names {
            // Gone, or no longer a regular file, since the walk.
            let Some(opened) = self.open_found(&found, name)? else {
                continue;
            };
            let (size_bytes, sha256) = digest(opened)?;
            artifacts.push(Artifact {
                name: name.clone(),
                size_bytes,
                sha256,
            });
        }
        Ok((artifacts, found.more))
    }

    /// The artifact `name`, if `list` would return it now.
    /// `SERVER_LOG` opens without a walk, so it opens even when a listing would fail.
    pub fn open(&self, name: &str) -> io::Result<Option<Opened>> {
        if name == SERVER_LOG {
            return self.open_log();
        }
        let found = self.find()?;
        // The name opened is the one the walk found, never a path made from `name`.
        match found.names.iter().find(|listed| *listed == name) {
            Some(listed) => self.open_found(&found, listed),
            None => Ok(None),
        }
    }

    /// The names a listing holds now, sorted, at most `MAX_ARTIFACTS` with the server log.
    /// Each was a regular file when it was found. Blocks on the walk.
    fn find(&self) -> io::Result<Found> {
        let beneath = Beneath::open(&self.server_dir)?;
        let mut names = Vec::new();
        if let Some(beneath) = &beneath {
            for path in beneath.files()? {
                // A name that cannot go on the wire is skipped.
                let Some(name) = path.to_str() else {
                    continue;
                };
                if name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
                    continue;
                }
                // `SERVER_LOG` names the agent's log, never a file of the game.
                if name != SERVER_LOG && self.globs.matches(name) {
                    names.push(name.to_owned());
                }
            }
        }
        names.sort_unstable();
        // The server log keeps its place however many files of the game matched.
        let has_log = self.server_log.is_file();
        let room = MAX_ARTIFACTS - usize::from(has_log);
        let more = names.len() > room;
        names.truncate(room);
        if has_log {
            names.push(SERVER_LOG.to_owned());
            names.sort_unstable();
        }
        Ok(Found {
            beneath,
            names,
            more,
        })
    }

    /// Opens `listed`, one of `found.names`. `None` when it is gone or no longer a regular file.
    fn open_found(&self, found: &Found, listed: &str) -> io::Result<Option<Opened>> {
        if listed == SERVER_LOG {
            return self.open_log();
        }
        let Some(beneath) = &found.beneath else {
            return Ok(None);
        };
        let opened = beneath.open_file(Path::new(listed))?;
        Ok(opened.map(|(file, size_bytes)| Opened { file, size_bytes }))
    }

    /// Opens the server log. `None` when it does not exist.
    fn open_log(&self) -> io::Result<Option<Opened>> {
        // The agent writes the log outside the directory the game can write.
        let file = match File::open(&self.server_log) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            opened => opened?,
        };
        let size_bytes = file.metadata()?.len();
        Ok(Some(Opened { file, size_bytes }))
    }
}

/// What `find` saw: the open server directory, if it exists, and the names of a listing.
struct Found {
    beneath: Option<Beneath>,
    names: Vec<String>,
    /// More names matched than `names` holds.
    more: bool,
}

/// The number of bytes read and their SHA-256 in lower-case hex, for at most the size the
/// file had when it was opened. So a file the game still writes is read as it was then,
/// and one that shrank since is reported at the size actually read.
fn digest(opened: Opened) -> io::Result<(u64, String)> {
    let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
    let mut file = io::Read::take(opened.file, opened.size_bytes);
    let mut buffer = vec![0; 64 << 10];
    let mut read = 0;
    loop {
        let n = match io::Read::read(&mut file, &mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        sha.update(&buffer[..n]);
        read += n as u64;
    }
    let hex = sha
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((read, hex))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    /// SHA-256 of no bytes.
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    /// SHA-256 of `abc`.
    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    /// A server directory and a log path beside it, in one temporary directory.
    struct Dirs {
        root: tempfile::TempDir,
    }

    impl Dirs {
        fn new() -> Dirs {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir(root.path().join("server")).unwrap();
            Dirs { root }
        }

        fn server(&self) -> PathBuf {
            self.root.path().join("server")
        }

        fn log(&self) -> PathBuf {
            self.root.path().join("server.log")
        }

        /// Writes `text` at `relative` below the server directory, making the directories.
        fn write(&self, relative: &str, text: &str) {
            let path = self.server().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn artifacts(&self, list: &[&str]) -> Artifacts {
            Artifacts::new(self.server(), self.log(), globs(list).unwrap())
        }
    }

    fn artifact(name: &str, size_bytes: u64, sha256: &str) -> Artifact {
        Artifact {
            name: name.into(),
            size_bytes,
            sha256: sha256.into(),
        }
    }

    fn names(artifacts: &Artifacts) -> Vec<String> {
        let (listed, _) = artifacts.list().unwrap();
        listed.into_iter().map(|a| a.name).collect()
    }

    // rustix has no `mkfifoat` on macOS.
    fn mkfifo(path: &Path) {
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.unwrap().success());
    }

    #[test]
    fn a_listing_holds_the_matched_files_and_the_server_log_sorted() {
        let dirs = Dirs::new();
        dirs.write("baseoa/games.log", "abc");
        dirs.write("baseoa/empty.log", "");
        dirs.write("baseoa/q3config_server.cfg", "seta x 1");
        fs::write(dirs.log(), "abc").unwrap();
        let listing = dirs.artifacts(&["baseoa/*.log"]).list().unwrap();
        assert_eq!(
            listing,
            (
                vec![
                    artifact("baseoa/empty.log", 0, EMPTY_SHA256),
                    artifact("baseoa/games.log", 3, ABC_SHA256),
                    artifact(SERVER_LOG, 3, ABC_SHA256),
                ],
                false
            )
        );
    }

    #[test]
    fn a_listing_skips_links_directories_fifos_and_unmatched_files() {
        let dirs = Dirs::new();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("games.log"), "secret").unwrap();
        dirs.write("games.log", "kept");
        dirs.write("other.txt", "unmatched");
        symlink(
            outside.path().join("games.log"),
            dirs.server().join("link.log"),
        )
        .unwrap();
        symlink(outside.path(), dirs.server().join("linked")).unwrap();
        fs::create_dir(dirs.server().join("dir.log")).unwrap();
        mkfifo(&dirs.server().join("fifo.log"));
        let artifacts = dirs.artifacts(&["*.log", "**/games.log"]);
        let (sent, received) = mpsc::channel();
        std::thread::spawn(move || sent.send(names(&artifacts)).unwrap());
        let listed = received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(listed, ["games.log"]);
    }

    #[test]
    fn the_agents_log_wins_over_a_game_file_named_server_log() {
        let dirs = Dirs::new();
        dirs.write(SERVER_LOG, "forged");
        dirs.write("baseoa/server.log", "");
        fs::write(dirs.log(), "abc").unwrap();
        let (listed, more) = dirs.artifacts(&["**"]).list().unwrap();
        assert_eq!(
            listed,
            [
                artifact("baseoa/server.log", 0, EMPTY_SHA256),
                artifact(SERVER_LOG, 3, ABC_SHA256),
            ]
        );
        assert!(!more);
    }

    #[test]
    fn a_name_that_is_not_utf8_or_holds_a_control_character_is_skipped() {
        let dirs = Dirs::new();
        dirs.write("games.log", "");
        dirs.write("a\nb.log", "");
        dirs.write(&format!("{}.log", "n".repeat(251)), "");
        let not_utf8 = std::ffi::OsStr::from_bytes(b"x\xff.log");
        match fs::write(dirs.server().join(not_utf8), "") {
            Ok(()) => {}
            // APFS refuses a name that is not UTF-8.
            Err(_) if cfg!(target_os = "macos") => {}
            Err(e) => panic!("{e}"),
        }
        let artifacts = dirs.artifacts(&["*"]);
        let long = format!("{}.log", "n".repeat(251));
        assert_eq!(names(&artifacts), ["games.log", long.as_str()]);
        // 256 bytes with the directory.
        let longer = "n".repeat(254);
        dirs.write(&format!("d/{longer}"), "");
        assert_eq!(names(&dirs.artifacts(&["**"])).len(), 2);
    }

    #[test]
    fn a_listing_stops_at_256_and_says_more() {
        let dirs = Dirs::new();
        for n in 0..256 {
            dirs.write(&format!("{n:03}.log"), "");
        }
        let artifacts = dirs.artifacts(&["*.log"]);
        let (listed, more) = artifacts.list().unwrap();
        assert_eq!(listed.len(), 256);
        assert!(!more);

        dirs.write("256.log", "");
        let (listed, more) = artifacts.list().unwrap();
        assert_eq!(listed.len(), 256);
        assert_eq!(listed[0].name, "000.log");
        assert_eq!(listed[255].name, "255.log");
        assert!(more);

        // The server log takes one of the 256 places.
        fs::write(dirs.log(), "").unwrap();
        fs::remove_file(dirs.server().join("256.log")).unwrap();
        let (listed, more) = artifacts.list().unwrap();
        assert_eq!(listed.len(), 256);
        assert_eq!(listed[254].name, "254.log");
        assert_eq!(listed[255].name, SERVER_LOG);
        assert!(more);
        fs::remove_file(dirs.server().join("255.log")).unwrap();
        let (listed, more) = artifacts.list().unwrap();
        assert_eq!(listed.len(), 256);
        assert_eq!(listed[255].name, SERVER_LOG);
        assert!(!more);
    }

    #[test]
    fn the_server_log_stays_listed_past_many_game_files_that_sort_before_it() {
        let dirs = Dirs::new();
        for n in 0..300 {
            dirs.write(&format!("a{n:03}.log"), "");
        }
        fs::write(dirs.log(), "abc").unwrap();
        let (listed, more) = dirs.artifacts(&["*.log"]).list().unwrap();
        assert_eq!(listed.len(), 256);
        assert_eq!(listed[254].name, "a254.log");
        assert_eq!(listed[255], artifact(SERVER_LOG, 3, ABC_SHA256));
        assert!(more);
    }

    #[test]
    fn the_server_log_opens_when_the_walk_fails() {
        let dirs = Dirs::new();
        dirs.write(&format!("{}games.log", "d/".repeat(20)), "");
        fs::write(dirs.log(), "abc").unwrap();
        let artifacts = dirs.artifacts(&["**"]);
        let refused = artifacts.list().unwrap_err();
        assert!(crate::beneath::is_walk_too_large(&refused), "{refused}");
        assert_eq!(opened(&artifacts, SERVER_LOG), Some(("abc".into(), 3)));
    }

    #[test]
    fn a_missing_directory_and_a_missing_log_give_an_empty_listing() {
        let dirs = Dirs::new();
        let artifacts = Artifacts::new(
            dirs.root.path().join("none"),
            dirs.log(),
            globs(&["**"]).unwrap(),
        );
        assert_eq!(artifacts.list().unwrap(), (vec![], false));
        assert!(artifacts.open(SERVER_LOG).unwrap().is_none());
    }

    fn opened(artifacts: &Artifacts, name: &str) -> Option<(String, u64)> {
        let Opened {
            mut file,
            size_bytes,
        } = artifacts.open(name).unwrap()?;
        let mut text = String::new();
        io::Read::read_to_string(&mut file, &mut text).unwrap();
        Some((text, size_bytes))
    }

    #[test]
    fn open_returns_a_listed_file_and_nothing_else() {
        let dirs = Dirs::new();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("x"), "secret").unwrap();
        fs::write(dirs.root.path().join("x"), "secret").unwrap();
        // With the two below and the server log, 257 names, the last of them `zz/254.log`.
        for n in 0..255 {
            dirs.write(&format!("zz/{n:03}.log"), "");
        }
        dirs.write("baseoa/games.log", "kill");
        dirs.write("baseoa/other.txt", "unlisted");
        symlink(
            outside.path().join("x"),
            dirs.server().join("baseoa/link.log"),
        )
        .unwrap();
        fs::write(dirs.log(), "abc").unwrap();
        let artifacts = dirs.artifacts(&["baseoa/*.log", "zz/*.log"]);

        assert_eq!(
            opened(&artifacts, "baseoa/games.log"),
            Some(("kill".into(), 4))
        );
        assert_eq!(opened(&artifacts, SERVER_LOG), Some(("abc".into(), 3)));
        assert!(opened(&artifacts, "zz/253.log").is_some());
        let absolute = outside.path().join("x");
        for name in [
            "baseoa/other.txt",
            "../x",
            absolute.to_str().unwrap(),
            "baseoa/link.log",
            "zz/254.log",
            "baseoa/./games.log",
        ] {
            assert!(opened(&artifacts, name).is_none(), "{name}");
        }
    }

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
