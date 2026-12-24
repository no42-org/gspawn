/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The file in which the running agent tells `gspawn status` how it is.

use std::io;
use std::path::{Path, PathBuf};

use gspawn_protocol::{Server, ServerState};
use serde::{Deserialize, Serialize};

use crate::packages::host_of;
use crate::store::{Unreadable, missing_is_ok, present, staged};

/// What `gspawn status` shows: the agent's own account of itself. Holds no secret.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub agent_id: String,
    pub agent_version: String,
    pub broker: String,
    pub link: Link,
    /// Unix seconds since `link` has its value.
    pub link_since: u64,
    /// The protocol version of the last welcome, when it named one.
    pub protocol: Option<String>,
    pub registries: Vec<String>,
    /// The hosts the agent holds a registry login for.
    pub login_hosts: Vec<String>,
    pub servers: Vec<ServerLine>,
}

/// Whether the agent is connected to the broker.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    Connected,
    Connecting,
}

/// One server as `gspawn status` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerLine {
    pub name: String,
    pub package: String,
    pub state: ServerState,
    pub port: Option<u16>,
}

impl From<&Server> for ServerLine {
    fn from(server: &Server) -> ServerLine {
        ServerLine {
            name: server.spec.name.clone(),
            package: server.spec.package.clone(),
            state: server.status.state.clone(),
            port: server.status.port,
        }
    }
}

/// `<state_dir>/status.json`.
/// Beside `meta`, not in it, so the store never takes it for a server record.
pub struct StatusFile {
    state_dir: PathBuf,
}

impl StatusFile {
    pub fn in_dir(state_dir: &Path) -> StatusFile {
        StatusFile {
            state_dir: state_dir.to_owned(),
        }
    }

    /// Replaces the file in one step, mode 0600.
    pub fn write(&self, status: &Status) -> io::Result<()> {
        let json = serde_json::to_vec(status).expect("a status serialises");
        // Not synced: a status that a crash loses is worth nothing.
        staged(&self.state_dir, &json, 0o600)?.persist(self.path())?;
        Ok(())
    }

    /// `None` when the file is missing or is no status, such as one cut short.
    pub fn read(&self) -> Result<Option<Status>, Unreadable> {
        let path = self.path();
        let json = present(&path, std::fs::read(&path))?;
        Ok(json.and_then(|json| serde_json::from_slice(&json).ok()))
    }

    /// Whether there is a file, also one that is no status.
    pub fn exists(&self) -> Result<bool, Unreadable> {
        let path = self.path();
        Ok(present(&path, path.symlink_metadata())?.is_some())
    }

    /// A missing file is not an error.
    pub fn remove(&self) -> io::Result<()> {
        missing_is_ok(std::fs::remove_file(self.path()))
    }

    fn path(&self) -> PathBuf {
        self.state_dir.join("status.json")
    }
}

/// Where the box shows its processes. Only Linux has it.
pub(crate) const PROCESSES: &str = "/proc";

/// Whether the process a status names is a running gspawn.
/// On Linux the process must exist and be named `gspawn`. Elsewhere it must exist.
pub fn agent_runs(status: &Status) -> bool {
    let Some(pid) = i32::try_from(status.pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    // EPERM means the process exists and belongs to another user.
    let exists = match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(e) => e == rustix::io::Errno::PERM,
    };
    // Without `/proc` the name cannot be known, so existing is enough.
    let named_gspawn = || gspawn_subcommand(Path::new(PROCESSES), status.pid).is_some();
    exists && (!cfg!(target_os = "linux") || named_gspawn())
}

/// The first argument of the process `pid` when it is named `gspawn`, such as `run`.
/// Empty when it has none.
/// `None` when the process is not named `gspawn`, or `processes` has no entry for it with
/// the files `comm` and `cmdline`, as for a process that ended.
/// `processes` is laid out as `/proc` is.
pub(crate) fn gspawn_subcommand(processes: &Path, pid: u32) -> Option<Vec<u8>> {
    let entry = processes.join(pid.to_string());
    let comm = std::fs::read_to_string(entry.join("comm")).ok()?;
    let cmdline = std::fs::read(entry.join("cmdline")).ok()?;
    if comm.trim_end() != "gspawn" {
        return None;
    }
    // NUL-separated, the program first.
    let first = cmdline.split(|&b| b == 0).nth(1).unwrap_or_default();
    Some(first.to_vec())
}

/// The text `gspawn status` prints: one fact per line, then one line per server.
/// `now` is in Unix seconds.
pub fn render(status: &Status, now: u64) -> String {
    let age = duration(now.saturating_sub(status.link_since));
    let link = match (status.link, &status.protocol) {
        (Link::Connected, Some(protocol)) => format!("connected for {age}, protocol {protocol}"),
        (Link::Connected, None) => format!("connected for {age}"),
        (Link::Connecting, _) => format!("connecting for {age}"),
    };
    let registries = if status.registries.is_empty() {
        "none".to_string()
    } else {
        let named = |prefix: &String| {
            let host = host_of(prefix);
            match status.login_hosts.iter().any(|login| login == host) {
                true => format!("{prefix} (login)"),
                false => prefix.clone(),
            }
        };
        status
            .registries
            .iter()
            .map(named)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut text = String::new();
    let mut fact = |label: &str, value: &dyn std::fmt::Display| {
        text.push_str(&format!("{label:<12}{value}\n"));
    };
    fact("agent id", &status.agent_id);
    fact("version", &status.agent_version);
    fact("pid", &status.pid);
    fact("broker", &status.broker);
    fact("link", &link);
    fact("registries", &registries);
    fact("servers", &status.servers.len());
    for server in &status.servers {
        let state = serde_json::to_value(&server.state).expect("a state serialises");
        let port = server.port.map_or("-".to_string(), |port| port.to_string());
        let state = state.as_str().expect("a state is a string");
        text.push_str(&format!(
            "  {}  {}  {state}  {port}\n",
            server.name, server.package
        ));
    }
    text
}

/// Whole seconds below a minute, whole minutes below an hour, then whole hours.
fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} m", seconds / 60),
        _ => format!("{} h", seconds / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dirs::while_unreadable;
    use std::os::unix::fs::PermissionsExt;

    fn status() -> Status {
        Status {
            pid: 4242,
            agent_id: "agent-1".into(),
            agent_version: "0.1.0".into(),
            broker: "https://broker.example.org/".into(),
            link: Link::Connected,
            link_since: 1_790_000_000,
            protocol: Some("0.6".into()),
            registries: vec!["registry.example.org/games".into()],
            login_hosts: vec!["registry.example.org".into()],
            servers: vec![ServerLine {
                name: "match-7".into(),
                package: "openarena:1".into(),
                state: ServerState::Ready,
                port: Some(27960),
            }],
        }
    }

    #[test]
    fn a_written_status_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = StatusFile::in_dir(dir.path());
        file.write(&status()).unwrap();
        assert_eq!(file.read().unwrap(), Some(status()));
        let mut later = status();
        later.link = Link::Connecting;
        file.write(&later).unwrap();
        assert_eq!(file.read().unwrap(), Some(later));
    }

    #[test]
    fn the_file_has_mode_0600() {
        let dir = tempfile::tempdir().unwrap();
        StatusFile::in_dir(dir.path()).write(&status()).unwrap();
        let mode = std::fs::metadata(dir.path().join("status.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_missing_or_cut_short_file_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = StatusFile::in_dir(dir.path());
        assert_eq!(file.read().unwrap(), None);
        std::fs::write(dir.path().join("status.json"), r#"{"pid":1,"agent"#).unwrap();
        assert_eq!(file.read().unwrap(), None);
    }

    #[test]
    fn a_status_file_that_cannot_be_read_is_an_error_that_asks_for_sudo() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let file = StatusFile::in_dir(&state);
        file.write(&status()).unwrap();
        let Some((read, exists)) = while_unreadable(&state, || (file.read(), file.exists())) else {
            return;
        };
        let named = format!("cannot read {}: ", state.join("status.json").display());
        for text in [
            read.unwrap_err().to_string(),
            exists.unwrap_err().to_string(),
        ] {
            assert!(text.starts_with(&named), "{text}");
            assert!(text.ends_with(", run it with sudo"), "{text}");
        }
    }

    #[test]
    fn remove_of_a_missing_file_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let file = StatusFile::in_dir(dir.path());
        file.remove().unwrap();
        file.write(&status()).unwrap();
        file.remove().unwrap();
        assert!(!dir.path().join("status.json").exists());
        file.remove().unwrap();
    }

    #[test]
    fn the_json_names_the_link_in_snake_case() {
        let json = serde_json::to_value(status()).unwrap();
        assert_eq!(json["link"], "connected");
        assert_eq!(json["servers"][0]["state"], "ready");
        let connecting = serde_json::to_value(Link::Connecting).unwrap();
        assert_eq!(connecting, "connecting");
    }

    fn two_servers() -> Status {
        let mut status = status();
        status.registries.push("ghcr.io/no42-org".into());
        status.servers.push(ServerLine {
            name: "match-8".into(),
            package: "openarena:2".into(),
            state: ServerState::Starting,
            port: None,
        });
        status
    }

    #[test]
    fn render_shows_each_fact_and_each_server() {
        let now = status().link_since + 180;
        let text = "\
agent id    agent-1
version     0.1.0
pid         4242
broker      https://broker.example.org/
link        connected for 3 m, protocol 0.6
registries  registry.example.org/games (login), ghcr.io/no42-org
servers     2
  match-7  openarena:1  ready  27960
  match-8  openarena:2  starting  -
";
        assert_eq!(render(&two_servers(), now), text);
    }

    #[test]
    fn durations_read_as_seconds_minutes_and_hours() {
        assert_eq!(duration(59), "59 s");
        assert_eq!(duration(60), "1 m");
        assert_eq!(duration(3599), "59 m");
        assert_eq!(duration(7200), "2 h");
    }

    #[test]
    fn a_connecting_link_names_no_protocol() {
        let mut connecting = status();
        connecting.link = Link::Connecting;
        let text = render(&connecting, connecting.link_since + 12);
        assert!(text.contains("link        connecting for 12 s\n"), "{text}");
    }

    #[test]
    fn a_process_that_does_not_exist_does_not_run() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let mut gone = status();
        gone.pid = child.id();
        child.wait().unwrap();
        assert!(!agent_runs(&gone));
    }

    #[test]
    fn the_subcommand_is_read_from_a_gspawn_entry_only() {
        let processes = tempfile::tempdir().unwrap();
        let entry = |pid: u32, comm: &str, cmdline: &[u8]| {
            let path = processes.path().join(pid.to_string());
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("comm"), comm).unwrap();
            std::fs::write(path.join("cmdline"), cmdline).unwrap();
        };
        entry(
            1,
            "gspawn\n",
            b"/usr/local/bin/gspawn\0run\0--config\0a.toml\0",
        );
        entry(2, "gspawn\n", b"gspawn\0status\0");
        entry(3, "gspawn\n", b"");
        entry(4, "sh\n", b"sh\0run\0");
        let read = |pid| gspawn_subcommand(processes.path(), pid);
        assert_eq!(read(1).as_deref(), Some(b"run".as_slice()));
        assert_eq!(read(2).as_deref(), Some(b"status".as_slice()));
        assert_eq!(read(3).as_deref(), Some(b"".as_slice()));
        assert_eq!(read(4), None);
        assert_eq!(read(5), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_is_no_gspawn_on_linux() {
        let mut other = status();
        other.pid = std::process::id();
        assert!(!agent_runs(&other));
    }
}
