/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What the agent keeps about its servers in the state directory.

use crate::beneath::{self, Beneath};
use crate::printable::printable;
use gspawn_protocol::{EndReason, Server, is_server_ref};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// What the agent remembers about one server across a restart.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// The server as the broker sees it. Its name names the record's files.
    pub server: Server,
    /// SHA-256 of the spawn's package, config, lifetime, settings and port, hex.
    /// Tells a retry from a conflict.
    pub spec_digest: String,
    pub password: String,
    pub container_id: Option<String>,
    /// Why a stop was asked for, from the moment it was.
    /// Tells a stop from a crash after a restart, and gives the end its reason.
    pub stop_asked: Option<StopReason>,
    /// When the server reaches its lifetime, in Unix seconds, as the wall clock read at the
    /// spawn. `None` for a server without a limit.
    #[serde(default)]
    pub deadline: Option<u64>,
    /// The package the server runs. `None` until the server leaves `fetching`.
    #[serde(default)]
    pub package: Option<Packaged>,
    /// The broker's config text, which may hold a join password. Kept from the spawn until
    /// the server reaches `starting`, so a restart in `fetching` can start it. `None` from then on,
    /// and when the server ends in `fetching`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
}

/// Why the agent stops a server. A record holds `"requested"` or `"lifetime"`.
/// Any other value makes the record unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The broker sent `stop`.
    Requested,
    /// The server reached its `max_lifetime_secs`.
    Lifetime,
}

impl From<StopReason> for EndReason {
    fn from(reason: StopReason) -> EndReason {
        match reason {
            StopReason::Requested => EndReason::Requested,
            StopReason::Lifetime => EndReason::Lifetime,
        }
    }
}

/// The package a server started from, as its record keeps it.
/// A restart handles the server by this definition and reads no image.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Packaged {
    /// The full image name, prefix included.
    pub image: String,
    /// The ID of the image the container started from.
    pub image_id: String,
    /// The definition text as the image's label carried it. It holds no secret.
    pub definition: String,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("server", &self.server)
            .field("spec_digest", &self.spec_digest)
            .field("password", &"<redacted>")
            .field("container_id", &self.container_id)
            .field("stop_asked", &self.stop_asked)
            .field("deadline", &self.deadline)
            .field("package", &self.package)
            .field("config", &self.config.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The most of a server log that `log_tail` reads, from its end, in bytes.
const LOG_TAIL_WINDOW: u64 = 1 << 20;

/// The directories `open` creates below the root. `meta` is last, so a `clear` that fails
/// leaves the records, which tell `gspawn up` that the directory is in use, and leaves `meta`,
/// which marks the directory as the store's.
const STORE_DIRS: [&str; 3] = ["servers", "secrets", "meta"];

/// Why `Store::holds_anything` gives no answer.
#[derive(Debug, thiserror::Error)]
pub enum StateDirError {
    #[error(transparent)]
    Unreadable(#[from] Unreadable),
    /// The directory holds `servers` or `secrets` without `meta`, so the store did not make them.
    #[error("{}: not a gspawn state directory", .0.display())]
    NotState(PathBuf),
}

/// The agent's files under the state directory.
pub struct Store {
    meta: PathBuf,
    secrets: PathBuf,
    servers: PathBuf,
}

impl Store {
    /// Where the agent keeps its files unless told otherwise.
    pub const DEFAULT_ROOT: &str = "/var/lib/gspawn";

    /// Whether `root` holds a server record, readable or not. Creates nothing.
    /// A missing directory holds none.
    pub fn holds_records(root: &Path) -> Result<bool, Unreadable> {
        let meta = root.join("meta");
        let Some(entries) = present(&meta, fs::read_dir(&meta))? else {
            return Ok(false);
        };
        Ok(entries
            .flatten()
            .any(|entry| entry.path().extension() == Some("json".as_ref())))
    }

    /// Deletes every record, server log, secret and server directory below `root`.
    /// Leaves `root` itself, and any file in it that the store did not make.
    /// A missing directory is not an error. Follows no link, so a link a game left in its
    /// server directory is removed itself and its target stays.
    pub fn clear(root: &Path) -> io::Result<()> {
        for dir in STORE_DIRS {
            missing_is_ok(fs::remove_dir_all(root.join(dir)))?;
        }
        Ok(())
    }

    /// Whether `clear` would delete anything. Creates nothing.
    /// Refuses a directory that holds `servers` or `secrets` without `meta`, so that `clear`
    /// never deletes directories of those names that the store did not make.
    pub fn holds_anything(root: &Path) -> Result<bool, StateDirError> {
        let there = |dir: &str| {
            let path = root.join(dir);
            present(&path, path.symlink_metadata()).map(|found| found.is_some())
        };
        if there("meta")? {
            return Ok(true);
        }
        for dir in STORE_DIRS {
            if there(dir)? {
                return Err(StateDirError::NotState(root.to_owned()));
            }
        }
        Ok(false)
    }

    /// Creates `<root>/meta`, `<root>/secrets` and `<root>/servers` with mode 0700 when missing.
    /// A relative `root` starts at the current directory. Every path the store returns is
    /// absolute, because Docker mounts no relative path.
    pub fn open(root: &Path) -> io::Result<Store> {
        let root = std::path::absolute(root)?;
        let store = Store {
            meta: root.join("meta"),
            secrets: root.join("secrets"),
            servers: root.join("servers"),
        };
        for dir in [&store.meta, &store.secrets, &store.servers] {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        Ok(store)
    }

    /// Every readable record, and the file stem of every record file that is not readable.
    /// A record is readable when it parses and names the server its file is named for,
    /// and that name can address a server.
    pub fn load(&self) -> (Vec<Record>, Vec<String>) {
        let (mut records, mut unreadable) = (Vec::new(), Vec::new());
        let Ok(entries) = fs::read_dir(&self.meta) else {
            return (records, unreadable);
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            // Temporary files from an interrupted save have no extension and are skipped.
            if path.extension() != Some("json".as_ref()) {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let record = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
                .filter(|r| r.server.spec.name == stem && is_server_ref(stem));
            match record {
                Some(record) => records.push(record),
                None => unreadable.push(stem.to_owned()),
            }
        }
        (records, unreadable)
    }

    /// Replaces the record on disk in one step. A crash leaves the old file or the new one.
    pub fn save(&self, record: &Record) -> io::Result<()> {
        let json = serde_json::to_vec(record)?;
        let name = format!("{}.json", record.server.spec.name);
        write_file(&self.meta, &name, &json, 0o600, None)?;
        Ok(())
    }

    /// Creates the writable directory of a new server, owned by `owner` when given.
    /// `AlreadyExists` when the name has a directory. A new server never takes over the
    /// files of an earlier one: a container wrote them, and the agent writes below this
    /// directory as root.
    pub fn create_server_dir(&self, name: &str, owner: Option<(u32, u32)>) -> io::Result<PathBuf> {
        let dir = self.server_dir(name);
        DirBuilder::new().mode(0o700).create(&dir)?;
        if let Some((uid, gid)) = owner {
            std::os::unix::fs::chown(&dir, Some(uid), Some(gid))?;
        }
        Ok(dir)
    }

    /// Where the writable directory of a server is, whether or not it exists.
    pub fn server_dir(&self, name: &str) -> PathBuf {
        self.servers.join(name)
    }

    /// Writes the agent's own config file for a server, mode 0400, owned by `owner` when given.
    /// Returns its path, which is outside the server directory.
    pub fn write_secret(
        &self,
        name: &str,
        text: &str,
        owner: Option<(u32, u32)>,
    ) -> io::Result<PathBuf> {
        write_file(
            &self.secrets,
            &format!("{name}.cfg"),
            text.as_bytes(),
            0o400,
            owner,
        )
    }

    /// Deletes the file `write_secret` wrote for a server. A missing file is not an error.
    pub fn remove_secret(&self, name: &str) -> io::Result<()> {
        missing_is_ok(fs::remove_file(self.secrets.join(format!("{name}.cfg"))))
    }

    /// Deletes the config file the agent wrote into a server's directory, at `relative` below
    /// it, and never touches a file outside that directory. A link in place of the file is
    /// removed itself. A link in place of a directory on the way is an error, and the file
    /// stays. A missing file or directory is not an error. `relative` is read as the package
    /// parser reads `config_path`: a `.` component is skipped, and an absolute path or one
    /// with `..` is `InvalidInput`.
    pub fn remove_config(&self, name: &str, relative: &Path) -> io::Result<()> {
        beneath::check_relative(relative)?;
        match Beneath::open(&self.server_dir(name))? {
            Some(dir) => dir.remove_file(relative),
            None => Ok(()),
        }
    }

    /// Where the server log of a server is kept: `<name>.log` beside its record.
    /// The game cannot write there.
    pub fn log_path(&self, name: &str) -> PathBuf {
        self.meta.join(format!("{name}.log"))
    }

    /// Deletes the server log of a server. A missing file is not an error.
    pub fn remove_log(&self, name: &str) -> io::Result<()> {
        missing_is_ok(fs::remove_file(self.log_path(name)))
    }

    /// The last `lines` lines of a server log, oldest first, each made printable.
    /// Reads at most the last 1 MiB of the file. A missing file has no lines.
    pub fn log_tail(&self, name: &str, lines: usize) -> io::Result<Vec<String>> {
        let mut file = match File::open(self.log_path(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            opened => opened?,
        };
        let start = file.metadata()?.len().saturating_sub(LOG_TAIL_WINDOW);
        // From one byte earlier, which tells whether the window starts a line.
        file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut window = &bytes[..];
        if start > 0 {
            let first = window
                .iter()
                .position(|&b| b == b'\n')
                .map_or(window.len(), |i| i + 1);
            window = &window[first..];
        }
        let text = String::from_utf8_lossy(window);
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(lines);
        Ok(all[start..].iter().map(|line| printable(line)).collect())
    }

    /// Deletes everything the store holds for a server: its directory, its secret, its
    /// server log and its record. Missing pieces are not an error.
    /// On an error the record is still there, so a later call can finish the work.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        missing_is_ok(fs::remove_dir_all(self.server_dir(name)))?;
        self.remove_secret(name)?;
        self.remove_log(name)?;
        // Last, because the record is what tells the agent that the server has files.
        missing_is_ok(fs::remove_file(self.meta.join(format!("{name}.json"))))
    }
}

/// A path that is there, or may be, and cannot be read.
/// Display names the path and the cause, and asks for root when the cause is a missing
/// permission, because the default paths belong to root.
#[derive(Debug, thiserror::Error)]
#[error("cannot read {}: {source}{}", path.display(), sudo_hint(source))]
pub struct Unreadable {
    pub path: PathBuf,
    pub source: io::Error,
}

fn sudo_hint(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::PermissionDenied => ", run it with sudo",
        _ => "",
    }
}

/// What a read of `path` gave, with a missing path as `None`.
/// Only a missing path is absence, so a path that cannot be read is never taken for one.
pub(crate) fn present<T>(path: &Path, read: io::Result<T>) -> Result<Option<T>, Unreadable> {
    match read {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Unreadable {
            path: path.to_owned(),
            source,
        }),
    }
}

/// `removed`, with a file that was not there counted as removed.
pub(crate) fn missing_is_ok(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Writes `bytes` to `<dir>/<name>` with `mode`, owned by `owner` when given, and returns the path.
/// Replaces an existing file in one step: a crash leaves the old file or the new one,
/// and the new one is on disk, name included, when this returns.
fn write_file(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    mode: u32,
    owner: Option<(u32, u32)>,
) -> io::Result<PathBuf> {
    let path = dir.join(name);
    let file = staged(dir, bytes, mode)?;
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::fchown(file.as_file(), Some(uid), Some(gid))?;
    }
    file.as_file().sync_all()?;
    file.persist(&path)?;
    // The rename is durable only once the directory is synced.
    File::open(dir)?.sync_all()?;
    Ok(path)
}

/// A temporary file in `dir` that holds `bytes` and has `mode`.
/// Its `persist` to a path in `dir` replaces the file there in one step.
pub(crate) fn staged(dir: &Path, bytes: &[u8], mode: u32) -> io::Result<NamedTempFile> {
    // Beside the target, so the rename stays on one filesystem.
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dirs::while_unreadable;
    use gspawn_protocol::{ServerSpec, ServerState, ServerStatus};

    fn record(name: &str) -> Record {
        Record {
            server: Server {
                spec: ServerSpec {
                    name: name.into(),
                    package: "openarena:1".into(),
                    settings: Default::default(),
                    max_lifetime_secs: Some(43200),
                    port: None,
                },
                status: ServerStatus {
                    state: ServerState::Starting,
                    address: Some("192.0.2.10".into()),
                    port: Some(27960),
                    reason: None,
                    message: None,
                    exit_code: None,
                    log_tail: None,
                    container_id: None,
                },
            },
            spec_digest: "ab".repeat(32),
            password: "Pa55wordPa55wordPa55word".into(),
            container_id: Some("c0ffee".into()),
            stop_asked: None,
            deadline: None,
            package: Some(Packaged {
                image: "registry.test/games/openarena:1".into(),
                image_id: "sha256:0a".into(),
                definition: "password_line = \"set rconpassword {password}\"\n".into(),
            }),
            config: None,
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_missing_or_empty_state_directory_holds_no_record() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!Store::holds_records(&dir.path().join("missing")).unwrap());
        assert!(!Store::holds_records(dir.path()).unwrap());
        Store::open(dir.path()).unwrap();
        assert!(!Store::holds_records(dir.path()).unwrap());
    }

    #[test]
    fn a_record_file_counts_even_when_it_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        Store::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("meta/m1.json"), "{").unwrap();
        assert!(Store::holds_records(dir.path()).unwrap());
    }

    #[test]
    fn a_server_log_alone_is_no_record() {
        let dir = tempfile::tempdir().unwrap();
        Store::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("meta/m1.log"), "hello").unwrap();
        std::fs::write(dir.path().join("meta/m2.json.tmp"), "{}").unwrap();
        assert!(!Store::holds_records(dir.path()).unwrap());
    }

    #[test]
    fn clear_deletes_records_logs_secrets_and_directories_and_keeps_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save(&record("s-one")).unwrap();
        std::fs::write(store.log_path("s-one"), "log").unwrap();
        store
            .write_secret("s-one", "rcon_password x", None)
            .unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        std::fs::create_dir(server_dir.join("baseoa")).unwrap();
        std::fs::write(server_dir.join("baseoa/qconsole.log"), "log").unwrap();
        // A file the store did not make stays.
        std::fs::write(dir.path().join("notes.txt"), "kept").unwrap();
        Store::clear(dir.path()).unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["notes.txt"]);
    }

    #[test]
    fn clear_removes_a_link_and_not_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("passwd"), "keep").unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        std::os::unix::fs::symlink(outside.path(), server_dir.join("baseoa")).unwrap();
        std::fs::remove_dir(dir.path().join("secrets")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("secrets")).unwrap();
        Store::clear(dir.path()).unwrap();
        assert!(!Store::holds_anything(dir.path()).unwrap());
        let read = std::fs::read_to_string(outside.path().join("passwd"));
        assert_eq!(read.unwrap(), "keep");
    }

    #[test]
    fn clear_of_a_missing_directory_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        Store::clear(&missing).unwrap();
        assert!(!missing.exists());
    }

    #[test]
    fn a_state_directory_that_cannot_be_read_is_an_error_that_asks_for_sudo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        Store::open(&root).unwrap();
        let read = || (Store::holds_records(&root), Store::holds_anything(&root));
        let Some((records, anything)) = while_unreadable(&root, read) else {
            return;
        };
        for text in [
            records.unwrap_err().to_string(),
            anything.unwrap_err().to_string(),
        ] {
            let named = format!("cannot read {}/", root.display());
            assert!(text.starts_with(&named), "{text}");
            assert!(text.ends_with(", run it with sudo"), "{text}");
        }
    }

    #[test]
    fn meta_marks_a_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("meta")).unwrap();
        assert!(Store::holds_anything(dir.path()).unwrap());
        std::fs::remove_dir(dir.path().join("meta")).unwrap();
        std::fs::create_dir(dir.path().join("servers")).unwrap();
        let refused = Store::holds_anything(dir.path()).unwrap_err();
        let named = format!("{}: not a gspawn state directory", dir.path().display());
        assert_eq!(refused.to_string(), named);
    }

    #[test]
    fn holds_anything_is_false_for_a_cleared_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!Store::holds_anything(&dir.path().join("missing")).unwrap());
        assert!(!Store::holds_anything(dir.path()).unwrap());
        // Empty directories count, because `clear` deletes them.
        Store::open(dir.path()).unwrap();
        assert!(Store::holds_anything(dir.path()).unwrap());
        Store::clear(dir.path()).unwrap();
        assert!(!Store::holds_anything(dir.path()).unwrap());
    }

    #[test]
    fn remove_deletes_the_directory_the_secret_and_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save(&record("s-one")).unwrap();
        store.save(&record("s-two")).unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        std::fs::write(server_dir.join("qconsole.log"), "log").unwrap();
        let secret = store
            .write_secret("s-one", "rcon_password x", None)
            .unwrap();
        store.remove("s-one").unwrap();
        assert!(!server_dir.exists());
        assert!(!secret.exists());
        assert_eq!(store.load(), (vec![record("s-two")], vec![]));
    }

    #[test]
    fn the_log_file_is_beside_the_record_and_is_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let log = store.log_path("s-one");
        assert_eq!(
            log,
            std::path::absolute(dir.path())
                .unwrap()
                .join("meta/s-one.log")
        );
        store.save(&record("s-one")).unwrap();
        std::fs::write(&log, "one\n").unwrap();
        assert_eq!(store.load(), (vec![record("s-one")], vec![]));
        store.remove("s-one").unwrap();
        assert!(!log.exists());
        assert_eq!(store.load(), (vec![], vec![]));
    }

    /// The store in `dir` with a log of `bytes` for the server `s-one`.
    fn store_with_log(dir: &Path, bytes: &[u8]) -> Store {
        let store = Store::open(dir).unwrap();
        std::fs::write(store.log_path("s-one"), bytes).unwrap();
        store
    }

    #[test]
    fn log_tail_of_a_missing_log_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.log_tail("s-one", 50).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn log_tail_returns_the_newest_lines_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_log(dir.path(), b"a\nb\nc\n");
        assert_eq!(store.log_tail("s-one", 2).unwrap(), ["b", "c"]);
        let store = store_with_log(dir.path(), b"a\nb\nc");
        assert_eq!(store.log_tail("s-one", 1).unwrap(), ["c"]);
    }

    #[test]
    fn log_tail_makes_each_line_printable() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_log(dir.path(), b"a\x1b[2Jb\n");
        assert_eq!(store.log_tail("s-one", 1).unwrap(), ["a\\u{1b}[2Jb"]);
    }

    #[test]
    fn log_tail_reads_only_the_last_mebibyte() {
        let dir = tempfile::tempdir().unwrap();
        // Empty lines, so the cap on line text does not apply.
        let mut log = b"old\n".repeat(2 << 20 >> 2);
        log.extend(b"\n".repeat(1 << 20));
        let store = store_with_log(dir.path(), &log);
        let tail = store.log_tail("s-one", usize::MAX).unwrap();
        assert_eq!(tail.len(), 1 << 20);
        assert!(tail.iter().all(String::is_empty));

        // A line cut by the start of the window is dropped.
        let mut log = b"o".repeat((2 << 20) + 10);
        log.extend(b"\n".repeat((1 << 20) - 10));
        let store = store_with_log(dir.path(), &log);
        let tail = store.log_tail("s-one", usize::MAX).unwrap();
        assert_eq!(tail.len(), (1 << 20) - 11);
        assert!(tail.iter().all(String::is_empty));
    }

    #[test]
    fn remove_of_a_server_with_no_files_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.remove("s-none").unwrap();
        store.remove_secret("s-none").unwrap();
    }

    #[test]
    fn remove_secret_leaves_the_record_and_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save(&record("s-one")).unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        let secret = store
            .write_secret("s-one", "rcon_password x", None)
            .unwrap();
        store.remove_secret("s-one").unwrap();
        assert!(!secret.exists());
        assert!(server_dir.exists());
        assert_eq!(store.load().0, vec![record("s-one")]);
    }

    #[test]
    fn a_saved_record_loads_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save(&record("s-one")).unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.load(), (vec![record("s-one")], vec![]));
    }

    #[test]
    fn a_relative_root_gives_absolute_paths() {
        // Below the current directory, so the root can be named relative to it.
        let dir = tempfile::tempdir_in(".").unwrap();
        let here = std::env::current_dir().unwrap();
        let relative = dir.path().strip_prefix(&here).unwrap();
        assert!(relative.is_relative());
        let store = Store::open(relative).unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        assert_eq!(server_dir, dir.path().join("servers/s-one"));
        let secret = store
            .write_secret("s-one", "rcon_password x", None)
            .unwrap();
        assert_eq!(secret, dir.path().join("secrets/s-one.cfg"));
    }

    #[test]
    fn save_replaces_without_a_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut r = record("s-one");
        store.save(&r).unwrap();
        r.stop_asked = Some(StopReason::Requested);
        store.save(&r).unwrap();
        let files: Vec<_> = std::fs::read_dir(dir.path().join("meta"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, ["s-one.json"]);
        assert_eq!(store.load(), (vec![r], vec![]));
    }

    /// `record("s-one")` as JSON, with `stop_asked` and `deadline` changed by `edit`.
    fn record_json(edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) -> Vec<u8> {
        let mut json = serde_json::to_value(record("s-one")).unwrap();
        edit(json.as_object_mut().unwrap());
        serde_json::to_vec(&json).unwrap()
    }

    #[test]
    fn a_record_without_a_stop_or_a_deadline_loads_with_neither() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let json = record_json(|r| {
            r.remove("stop_asked");
            r.remove("deadline");
        });
        std::fs::write(dir.path().join("meta/s-one.json"), json).unwrap();
        let (records, unreadable) = store.load();
        assert_eq!(unreadable, Vec::<String>::new());
        assert_eq!(records[0].stop_asked, None);
        assert_eq!(records[0].deadline, None);
    }

    #[test]
    fn a_stop_is_read_as_requested_or_lifetime_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let meta = dir.path().join("meta/s-one.json");
        for (value, read) in [
            ("requested", Some(StopReason::Requested)),
            ("lifetime", Some(StopReason::Lifetime)),
        ] {
            std::fs::write(
                &meta,
                record_json(|r| _ = r.insert("stop_asked".into(), value.into())),
            )
            .unwrap();
            assert_eq!(store.load().0[0].stop_asked, read, "{value}");
        }
        for value in ["start_timeout", "unknown", "later"] {
            std::fs::write(
                &meta,
                record_json(|r| _ = r.insert("stop_asked".into(), value.into())),
            )
            .unwrap();
            assert_eq!(store.load(), (vec![], vec!["s-one".into()]), "{value}");
        }
    }

    #[test]
    fn an_unreadable_record_is_reported_by_its_file_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save(&record("s-good")).unwrap();
        std::fs::write(dir.path().join("meta/s-bad.json"), "{ not json").unwrap();
        assert_eq!(store.load(), (vec![record("s-good")], vec!["s-bad".into()]));
    }

    #[test]
    fn a_record_under_another_name_or_a_bad_one_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let other = serde_json::to_vec(&record("s-one")).unwrap();
        std::fs::write(dir.path().join("meta/s-two.json"), other).unwrap();
        let bad = serde_json::to_vec(&record("S_1")).unwrap();
        std::fs::write(dir.path().join("meta/S_1.json"), bad).unwrap();
        let (records, mut unreadable) = store.load();
        unreadable.sort();
        assert_eq!(
            (records, unreadable),
            (vec![], vec!["S_1".into(), "s-two".into()])
        );
    }

    #[test]
    fn files_and_directories_have_private_modes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for sub in ["meta", "secrets", "servers"] {
            assert_eq!(mode(&dir.path().join(sub)), 0o700, "{sub}");
        }
        store.save(&record("s-one")).unwrap();
        assert_eq!(mode(&dir.path().join("meta/s-one.json")), 0o600);
        let secret = store
            .write_secret("s-one", "rcon_password x", None)
            .unwrap();
        assert_eq!(mode(&secret), 0o400);
        // A second write replaces the read-only file.
        let secret = store
            .write_secret("s-one", "rcon_password y", None)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "rcon_password y");
        assert_eq!(mode(&secret), 0o400);
        assert_eq!(
            mode(&store.create_server_dir("s-one", None).unwrap()),
            0o700
        );
    }

    #[test]
    fn a_record_saved_before_packages_loads_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut old = serde_json::to_value(record("s-old")).unwrap();
        old.as_object_mut().unwrap().remove("package");
        std::fs::write(dir.path().join("meta/s-old.json"), old.to_string()).unwrap();
        let (records, unreadable) = store.load();
        assert!(unreadable.is_empty());
        assert_eq!(records[0].package, None);
    }

    #[test]
    fn the_config_is_saved_only_while_a_record_holds_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save(&record("s-none")).unwrap();
        let saved = std::fs::read_to_string(dir.path().join("meta/s-none.json")).unwrap();
        assert!(!saved.contains("config"), "{saved}");
        let mut held = record("s-held");
        held.config = Some("set g_password \"secret\"\n".into());
        store.save(&held).unwrap();
        let (mut records, _) = store.load();
        records.sort_by(|a, b| a.server.spec.name.cmp(&b.server.spec.name));
        assert_eq!(records, vec![held, record("s-none")]);
    }

    #[test]
    fn a_record_in_debug_output_hides_the_password() {
        let shown = format!("{:?}", record("s-one"));
        assert!(!shown.contains("Pa55word"), "{shown}");
        assert!(shown.contains("{password}"), "{shown}");
        assert!(
            shown.contains("<redacted>") && shown.contains("s-one"),
            "{shown}"
        );
    }

    #[test]
    fn the_secret_file_is_outside_the_server_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        assert!(server_dir.is_dir());
        let secret = store
            .write_secret("s-one", "rcon_password x", None)
            .unwrap();
        assert!(!secret.starts_with(&server_dir), "{}", secret.display());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "rcon_password x");
    }

    /// A store in `dir` whose server `s-one` has the config file `baseoa/server.cfg`.
    fn store_with_config(dir: &Path) -> (Store, PathBuf) {
        let store = Store::open(dir).unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        std::fs::create_dir(server_dir.join("baseoa")).unwrap();
        std::fs::write(server_dir.join("baseoa/server.cfg"), "set g_password x").unwrap();
        (store, server_dir)
    }

    const CONFIG_PATH: &str = "baseoa/server.cfg";

    #[test]
    fn remove_config_deletes_the_file_and_leaves_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (store, server_dir) = store_with_config(dir.path());
        std::fs::write(server_dir.join("baseoa/qconsole.log"), "log").unwrap();
        store.remove_config("s-one", CONFIG_PATH.as_ref()).unwrap();
        assert!(!server_dir.join(CONFIG_PATH).exists());
        assert!(server_dir.join("baseoa/qconsole.log").exists());
        // The package parser takes a leading `./`, so this does too.
        std::fs::write(server_dir.join(CONFIG_PATH), "set g_password x").unwrap();
        let dotted = format!("./{CONFIG_PATH}");
        store.remove_config("s-one", dotted.as_ref()).unwrap();
        assert!(!server_dir.join(CONFIG_PATH).exists());
    }

    #[test]
    fn remove_config_of_a_missing_file_or_directory_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let (store, server_dir) = store_with_config(dir.path());
        std::fs::remove_file(server_dir.join(CONFIG_PATH)).unwrap();
        store.remove_config("s-one", CONFIG_PATH.as_ref()).unwrap();
        std::fs::remove_dir(server_dir.join("baseoa")).unwrap();
        store.remove_config("s-one", CONFIG_PATH.as_ref()).unwrap();
        store.remove_config("s-none", CONFIG_PATH.as_ref()).unwrap();
    }

    #[test]
    fn remove_config_does_not_follow_a_linked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (store, server_dir) = store_with_config(dir.path());
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("server.cfg"), "keep").unwrap();
        std::fs::remove_dir_all(server_dir.join("baseoa")).unwrap();
        std::os::unix::fs::symlink(outside.path(), server_dir.join("baseoa")).unwrap();
        assert!(store.remove_config("s-one", CONFIG_PATH.as_ref()).is_err());
        assert!(outside.path().join("server.cfg").exists());
    }

    #[test]
    fn remove_config_removes_a_link_and_not_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let (store, server_dir) = store_with_config(dir.path());
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("passwd");
        std::fs::write(&target, "keep").unwrap();
        let config = server_dir.join(CONFIG_PATH);
        std::fs::remove_file(&config).unwrap();
        std::os::unix::fs::symlink(&target, &config).unwrap();
        store.remove_config("s-one", CONFIG_PATH.as_ref()).unwrap();
        assert!(config.symlink_metadata().is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    #[test]
    fn remove_config_refuses_a_path_that_leaves_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (store, server_dir) = store_with_config(dir.path());
        for relative in [
            "../s-two/server.cfg",
            "baseoa/../server.cfg",
            "/etc/server.cfg",
        ] {
            let refused = store.remove_config("s-one", relative.as_ref()).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{relative}");
        }
        assert!(server_dir.join(CONFIG_PATH).exists());
    }

    #[test]
    fn remove_config_refuses_a_path_that_leaves_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for relative in ["../s-two/server.cfg", "/etc/server.cfg"] {
            let refused = store
                .remove_config("s-none", relative.as_ref())
                .unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{relative}");
        }
    }

    #[test]
    fn a_directory_left_under_a_name_is_not_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        std::fs::write(server_dir.join("left"), "").unwrap();
        let refused = store.create_server_dir("s-one", None).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert!(server_dir.join("left").exists());
        // Once the old server's files are removed, the name has a directory again.
        store.remove("s-one").unwrap();
        store.create_server_dir("s-one", None).unwrap();
        assert!(!server_dir.join("left").exists());
    }
}
