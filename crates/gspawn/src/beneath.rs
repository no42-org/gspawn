/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Paths below a directory, resolved without following a symbolic link.
//!
//! The game writes a server's directory, and the agent may read and delete there as root.
//! Each component is opened relative to the descriptor of the one before it, so a link the
//! game swaps in at any moment is refused at the open and never leads outside.

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, fstat, openat, statat, unlinkat,
};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// The text of the error `Beneath::files` returns when the walk passes one of its bounds.
pub const WALK_TOO_LARGE: &str = "the directory is too deep or holds too many entries";

/// True when `error` is the one `Beneath::files` returns past one of its bounds.
pub fn is_walk_too_large(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<WalkTooLarge>())
}

/// The error behind `WALK_TOO_LARGE`, so that `is_walk_too_large` needs no text compare.
#[derive(Debug)]
struct WalkTooLarge;

impl fmt::Display for WalkTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(WALK_TOO_LARGE)
    }
}

impl std::error::Error for WalkTooLarge {}

/// How many directories below the root `files` enters.
const MAX_DEPTH: usize = 16;
/// How many directory entries `files` reads in all, `.` and `..` not counted.
const MAX_ENTRIES: usize = 65536;

/// A directory whose paths are resolved one component at a time, without following a
/// symbolic link. `root` itself is trusted and may be reached through links.
pub struct Beneath {
    root: OwnedFd,
}

impl Beneath {
    /// `Ok(None)` when `root` does not exist.
    pub fn open(root: &Path) -> io::Result<Option<Beneath>> {
        // The root is trusted and may be a link, so it alone is opened following links.
        match openat(CWD, root, dir_flags() - OFlags::NOFOLLOW, Mode::empty()) {
            Err(Errno::NOENT) => Ok(None),
            opened => Ok(Some(Beneath { root: opened? })),
        }
    }

    /// The regular file at `relative`, opened for reading, with its size at this moment.
    /// `Ok(None)` when it is missing, when it or a directory on the way is a link, and when
    /// it is anything but a regular file. Never blocks on a FIFO.
    /// `InvalidInput` when `relative` is absolute or has a `..` component. `.` is skipped.
    pub fn open_file(&self, relative: &Path) -> io::Result<Option<(File, u64)>> {
        let (dirs, name) = split(relative)?;
        let Parent::Open(parent) = self.open_parent(&dirs)? else {
            return Ok(None);
        };
        // A look before the open, so that a device node is not even opened in the common
        // case. The `fstat` after the open is what holds against a swap in between.
        match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if kind(&stat) == FileType::RegularFile => {}
            Ok(_) | Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        // NONBLOCK, because a FIFO swapped in after the look would block the open.
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let file = match openat(&parent, name, flags, Mode::empty()) {
            Err(Errno::NOENT | Errno::LOOP) => return Ok(None),
            opened => opened?,
        };
        let stat = fstat(&file)?;
        if kind(&stat) != FileType::RegularFile {
            return Ok(None);
        }
        let size = u64::try_from(stat.st_size).unwrap_or(0);
        Ok(Some((File::from(file), size)))
    }

    /// Deletes the entry at `relative`. A link in its place is removed itself.
    /// A link in place of a directory on the way is an error, and nothing is deleted.
    /// So is a file of any other kind in place of a directory on the way.
    /// A missing entry or directory is not an error. `relative` is read as `open_file` reads it.
    pub fn remove_file(&self, relative: &Path) -> io::Result<()> {
        let (dirs, name) = split(relative)?;
        let parent = match self.open_parent(&dirs)? {
            Parent::Open(parent) => parent,
            Parent::Missing => return Ok(()),
            Parent::NotADirectory => {
                let message = "a directory on the way is a link or not a directory";
                return Err(io::Error::other(message));
            }
        };
        match unlinkat(&parent, name, AtFlags::empty()) {
            Err(Errno::NOENT) => Ok(()),
            removed => Ok(removed?),
        }
    }

    /// The relative path of every regular file below the directory, in no fixed order.
    /// Links are not followed and not reported. Other kinds of files are not reported.
    /// Past 16 levels or 65536 entries, an error that `is_walk_too_large` tells apart, with
    /// the text of `WALK_TOO_LARGE`.
    pub fn files(&self) -> io::Result<Vec<PathBuf>> {
        let mut walk = Walk {
            entries: 0,
            files: Vec::new(),
        };
        walk.dir(self.root.as_fd(), Path::new(""), 0)?;
        Ok(walk.files)
    }

    /// Opens the directory at the path `dirs` below the root.
    fn open_parent(&self, dirs: &[&OsStr]) -> io::Result<Parent> {
        let mut at = rustix::io::dup(&self.root)?;
        for dir in dirs {
            at = match openat(&at, *dir, dir_flags(), Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => return Ok(Parent::Missing),
                // Linux answers a link with ELOOP, macOS with ENOTDIR as for a file.
                Err(Errno::LOOP | Errno::NOTDIR) => return Ok(Parent::NotADirectory),
                Err(e) => return Err(e.into()),
            };
        }
        Ok(Parent::Open(at))
    }
}

/// What `open_parent` found on the way to an entry.
enum Parent {
    Open(OwnedFd),
    /// A directory on the way does not exist.
    Missing,
    /// A directory on the way is a link, or a file of another kind.
    NotADirectory,
}

/// The state of one `files` walk: what it found, and how many entries it read so far.
struct Walk {
    entries: usize,
    files: Vec<PathBuf>,
}

impl Walk {
    /// Adds the regular files of `dir`, which is `prefix` below the root and `depth`
    /// directories deep, and those of every directory below it.
    fn dir(&mut self, dir: BorrowedFd<'_>, prefix: &Path, depth: usize) -> io::Result<()> {
        // `read_from` reads through a descriptor of its own, so `dir` stays free for `openat`.
        // A directory removed since its open reads as empty: rustix ends the entries on
        // ENOENT from `getdents`, and on macOS on ENOENT from its reopen of `.`.
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                return Err(io::Error::other(WalkTooLarge));
            }
            let entry_kind = match entry.file_type() {
                // Some filesystems do not say in the entry.
                FileType::Unknown => match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => kind(&stat),
                    Err(Errno::NOENT) => continue,
                    Err(e) => return Err(e.into()),
                },
                known => known,
            };
            match entry_kind {
                FileType::RegularFile => self.files.push(prefix.join(name)),
                FileType::Directory if depth == MAX_DEPTH => {
                    return Err(io::Error::other(WalkTooLarge));
                }
                FileType::Directory => match openat(dir, name, dir_flags(), Mode::empty()) {
                    Ok(sub) => self.dir(sub.as_fd(), &prefix.join(name), depth + 1)?,
                    // Gone, or swapped for a link or a file since the entry was read.
                    Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => {}
                    Err(e) => return Err(e.into()),
                },
                _ => {}
            }
        }
        Ok(())
    }
}

/// Opens a directory for reading, and fails on a link in its place.
/// NONBLOCK, so that the open never blocks, whichever check the kernel makes first.
fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

fn kind(stat: &Stat) -> FileType {
    // `st_mode` is 16 bits wide on macOS and 32 on Linux.
    FileType::from_raw_mode(stat.st_mode as _)
}

/// Refuses `relative` as `Beneath::open_file` and `Beneath::remove_file` do: `InvalidInput`
/// when it is absolute, has a `..` component or names no entry. For a caller that must
/// refuse such a path even when the directory it is below does not exist.
pub fn check_relative(relative: &Path) -> io::Result<()> {
    split(relative).map(|_| ())
}

/// The directories on the way to `relative` and its last component, `.` left out.
/// `InvalidInput` when `relative` is absolute, has a `..` component or names no entry.
fn split(relative: &Path) -> io::Result<(Vec<&OsStr>, &OsStr)> {
    let mut parts = Vec::new();
    for part in relative.components() {
        match part {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                let message = "the path is absolute or leaves the directory";
                return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
            }
        }
    }
    let Some(name) = parts.pop() else {
        let message = "the path names no entry";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
    };
    Ok((parts, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    // rustix has no `mkfifoat` on macOS.
    fn mkfifo(path: &Path) {
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.unwrap().success());
    }

    fn opened(beneath: &Beneath, relative: &str) -> Option<(String, u64)> {
        let (mut file, size) = beneath.open_file(relative.as_ref()).unwrap()?;
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        Some((text, size))
    }

    fn sorted_files(beneath: &Beneath) -> Vec<PathBuf> {
        let mut files = beneath.files().unwrap();
        files.sort();
        files
    }

    #[test]
    fn open_of_a_missing_root_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Beneath::open(&dir.path().join("none")).unwrap().is_none());
    }

    #[test]
    fn open_file_returns_the_file_and_its_size() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/games.log"), "kill").unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        assert_eq!(opened(&beneath, "a/games.log"), Some(("kill".into(), 4)));
        assert_eq!(opened(&beneath, "a/none.log"), None);
        assert_eq!(opened(&beneath, "none/games.log"), None);
    }

    #[test]
    fn open_file_is_none_for_a_link_to_a_file_outside() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("passwd"), "secret").unwrap();
        symlink(outside.path().join("passwd"), dir.path().join("games.log")).unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        assert_eq!(opened(&beneath, "games.log"), None);
    }

    #[test]
    fn open_file_is_none_below_a_linked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("file"), "secret").unwrap();
        symlink(outside.path(), dir.path().join("dir")).unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        assert_eq!(opened(&beneath, "dir/file"), None);
    }

    #[test]
    fn open_file_is_none_for_a_directory_and_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("dir")).unwrap();
        mkfifo(&dir.path().join("fifo"));
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        let (sent, received) = mpsc::channel();
        std::thread::spawn(move || {
            let kinds = ["dir", "fifo"].map(|name| opened(&beneath, name));
            sent.send(kinds).unwrap();
        });
        let kinds = received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(kinds, [None, None]);
    }

    #[test]
    fn open_file_refuses_an_absolute_path_and_dot_dot() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/b"), "b").unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        for relative in ["/etc/passwd", "../x", "a/../../x"] {
            let refused = beneath.open_file(relative.as_ref()).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{relative}");
        }
        assert_eq!(opened(&beneath, "./a/b"), Some(("b".into(), 1)));
    }

    #[test]
    fn remove_file_deletes_the_file_and_never_outside() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("file"), "keep").unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/file"), "gone").unwrap();
        symlink(outside.path().join("file"), dir.path().join("a/link")).unwrap();
        symlink(outside.path(), dir.path().join("dir")).unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();

        beneath.remove_file("a/file".as_ref()).unwrap();
        assert!(dir.path().join("a/file").symlink_metadata().is_err());
        beneath.remove_file("a/link".as_ref()).unwrap();
        assert!(dir.path().join("a/link").symlink_metadata().is_err());
        assert!(beneath.remove_file("dir/file".as_ref()).is_err());
        assert_eq!(
            fs::read_to_string(outside.path().join("file")).unwrap(),
            "keep"
        );

        beneath.remove_file("a/file".as_ref()).unwrap();
        beneath.remove_file("none/file".as_ref()).unwrap();
    }

    #[test]
    fn remove_file_refuses_a_file_in_place_of_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "keep").unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        assert!(beneath.remove_file("a/file".as_ref()).is_err());
        assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "keep");
    }

    #[test]
    fn files_lists_regular_files_at_every_level_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "secret").unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("top.txt"), "").unwrap();
        fs::write(root.join("a/mid.txt"), "").unwrap();
        fs::write(root.join("a/b/deep.txt"), "").unwrap();
        symlink(outside.path().join("secret"), root.join("link-file")).unwrap();
        symlink(outside.path(), root.join("a/link-dir")).unwrap();
        mkfifo(&root.join("a/fifo"));
        let beneath = Beneath::open(root).unwrap().unwrap();
        let expected: Vec<PathBuf> = ["a/b/deep.txt", "a/mid.txt", "top.txt"]
            .map(PathBuf::from)
            .into();
        assert_eq!(sorted_files(&beneath), expected);
    }

    #[test]
    fn files_leaves_out_a_directory_removed_after_its_open() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("gone")).unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        let gone = openat(&beneath.root, "gone", dir_flags(), Mode::empty()).unwrap();
        fs::remove_dir(dir.path().join("gone")).unwrap();
        let mut walk = Walk {
            entries: 0,
            files: Vec::new(),
        };
        walk.dir(gone.as_fd(), "gone".as_ref(), 1).unwrap();
        assert!(walk.files.is_empty());
    }

    #[test]
    fn files_gives_up_past_16_levels() {
        let dir = tempfile::tempdir().unwrap();
        let deepest: PathBuf = (1..=16).map(|level| format!("d{level}")).collect();
        fs::create_dir_all(dir.path().join(&deepest)).unwrap();
        fs::write(dir.path().join(&deepest).join("file"), "").unwrap();
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        assert_eq!(sorted_files(&beneath), vec![deepest.join("file")]);

        fs::create_dir(dir.path().join(&deepest).join("d17")).unwrap();
        let refused = beneath.files().unwrap_err();
        assert!(is_walk_too_large(&refused), "{refused}");
    }

    #[test]
    fn files_gives_up_past_65536_entries() {
        let dir = tempfile::tempdir().unwrap();
        for entry in 0..65536 {
            fs::File::create(dir.path().join(entry.to_string())).unwrap();
        }
        let beneath = Beneath::open(dir.path()).unwrap().unwrap();
        assert_eq!(beneath.files().unwrap().len(), 65536);

        fs::File::create(dir.path().join("one-more")).unwrap();
        let refused = beneath.files().unwrap_err();
        assert!(is_walk_too_large(&refused), "{refused}");
    }
}
