/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The file in which the running agent tells `gspawn status` how it is.

use std::io;
use std::path::{Path, PathBuf};

use gspawn_protocol::{Server, ServerState};
use serde::{Deserialize, Serialize};

use crate::store::{missing_is_ok, staged};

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

    /// `None` when the file is missing or is no status.
    pub fn read(&self) -> Option<Status> {
        let json = std::fs::read(self.path()).ok()?;
        serde_json::from_slice(&json).ok()
    }

    /// A missing file is not an error.
    pub fn remove(&self) -> io::Result<()> {
        missing_is_ok(std::fs::remove_file(self.path()))
    }

    fn path(&self) -> PathBuf {
        self.state_dir.join("status.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(file.read(), Some(status()));
        let mut later = status();
        later.link = Link::Connecting;
        file.write(&later).unwrap();
        assert_eq!(file.read(), Some(later));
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
        assert_eq!(file.read(), None);
        std::fs::write(dir.path().join("status.json"), r#"{"pid":1,"agent"#).unwrap();
        assert_eq!(file.read(), None);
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
}
