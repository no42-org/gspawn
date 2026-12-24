/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The systemd service of the agent on this box.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::AgentConfig;
use crate::printable::printable;
use crate::store::Store;

/// Where the unit file is installed.
const UNIT_PATH: &str = "/etc/systemd/system/gspawn.service";

/// The systemd service of the agent on this box.
pub struct Service {
    systemctl: PathBuf,
}

impl Service {
    /// The command a person runs to start it by hand.
    pub const START_BY_HAND: &str = "systemctl enable --now gspawn";

    /// The service, when it manages an agent with these paths: both are the defaults
    /// and the unit file is installed. `None` otherwise.
    pub fn managing(config: &Path, state_dir: &Path) -> Option<Service> {
        Service::managing_unit(Path::new(UNIT_PATH), config, state_dir)
    }

    /// The rule of `managing`, with the unit file's path as an argument.
    fn managing_unit(unit: &Path, config: &Path, state_dir: &Path) -> Option<Service> {
        let defaults = config == Path::new(AgentConfig::DEFAULT_PATH)
            && state_dir == Path::new(Store::DEFAULT_ROOT);
        (defaults && unit.is_file()).then(|| Service::with_program("systemctl"))
    }

    /// Enables the service and starts it now. The error is one line a person can read.
    pub fn start(&self) -> Result<(), String> {
        self.systemctl(&["enable", "--now", "gspawn"])
    }

    /// Stops the service and disables it.
    pub fn stop(&self) -> Result<(), String> {
        self.systemctl(&["disable", "--now", "gspawn"])
    }

    /// A service that runs `systemctl` as the program at this path.
    fn with_program(systemctl: impl Into<PathBuf>) -> Service {
        Service {
            systemctl: systemctl.into(),
        }
    }

    fn systemctl(&self, args: &[&str]) -> Result<(), String> {
        let output = Command::new(&self.systemctl)
            .args(args)
            .output()
            .map_err(|e| format!("cannot run {}: {e}", self.systemctl.display()))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        match stderr.lines().next().filter(|line| !line.trim().is_empty()) {
            Some(line) => Err(printable(line.trim())),
            None => Err(format!("{} {}", self.systemctl.display(), output.status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Writes an executable script into `dir` and returns a service that runs it.
    fn script(dir: &Path, body: &str) -> Service {
        let path = dir.join("systemctl");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Service::with_program(path)
    }

    #[test]
    fn managing_needs_both_default_paths_and_the_unit_file() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("gspawn.service");
        let config = Path::new(AgentConfig::DEFAULT_PATH);
        let state = Path::new(Store::DEFAULT_ROOT);
        assert!(Service::managing_unit(&unit, config, state).is_none());
        std::fs::write(&unit, "").unwrap();
        assert!(Service::managing_unit(&unit, config, state).is_some());
        assert!(Service::managing_unit(&unit, Path::new("/tmp/other.toml"), state).is_none());
        assert!(Service::managing_unit(&unit, config, Path::new("/tmp/other-state")).is_none());
    }

    #[test]
    fn start_runs_enable_now_and_stop_runs_disable_now() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let service = script(dir.path(), &format!("echo \"$@\" >> {}", log.display()));
        service.start().unwrap();
        service.stop().unwrap();
        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            "enable --now gspawn\ndisable --now gspawn\n"
        );
    }

    #[test]
    fn a_failing_program_gives_its_first_line_of_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let service = script(
            dir.path(),
            "echo 'Unit gspawn.service not found.' >&2\necho 'second line' >&2\nexit 1",
        );
        assert_eq!(
            service.start().unwrap_err(),
            "Unit gspawn.service not found."
        );
    }

    #[test]
    fn a_missing_program_is_an_error_that_names_it() {
        let service = Service::with_program("/nonexistent/systemctl");
        let error = service.start().unwrap_err();
        assert!(error.contains("/nonexistent/systemctl"), "{error}");
    }

    #[test]
    fn the_unit_file_runs_the_agent_and_spares_status_2() {
        let unit = include_str!("../../../packaging/gspawn.service");
        for line in [
            "ExecStart=/usr/local/bin/gspawn run",
            "Restart=always",
            "RestartSec=5",
            "RestartPreventExitStatus=2",
        ] {
            assert!(unit.lines().any(|l| l == line), "missing {line}");
        }
    }
}
