/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Directories a test makes unreadable.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// What `read` returns while `dir` has mode 0000.
/// `None` when the test runs as root, which reads the directory anyway.
/// Gives `dir` mode 0700 again before it returns, so its temporary directory can be removed.
pub(crate) fn while_unreadable<T>(dir: &Path, read: impl FnOnce() -> T) -> Option<T> {
    if rustix::process::geteuid().is_root() {
        return None;
    }
    let mode = |mode| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode));
    mode(0o000).unwrap();
    let found = read();
    mode(0o700).unwrap();
    Some(found)
}
