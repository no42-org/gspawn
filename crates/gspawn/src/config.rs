/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What the agent keeps between runs: the broker URL and the agent config file.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use url::Url;

/// A broker base URL. Knows the URLs an agent needs.
#[derive(Clone, Debug, PartialEq)]
pub struct BrokerUrl(Url);

impl BrokerUrl {
    /// Accepts https, and http only when `insecure` is true.
    /// Refuses a user name, a password, a query and a fragment,
    /// because the URL is saved in the config file and shown in messages.
    /// An error repeats the input only once it is known to hold none of them.
    pub fn parse(input: &str, insecure: bool) -> Result<BrokerUrl, ConfigError> {
        let url = Url::parse(input).map_err(|e| ConfigError::Url(e.to_string()))?;
        // Checked first and named alone: input without a scheme, such as `user:password@host`,
        // parses as a scheme and a path, so the checks below would not see the password.
        let scheme = url.scheme();
        if scheme != "https" && scheme != "http" {
            return Err(ConfigError::Url(format!("unsupported scheme {scheme}")));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ConfigError::Url(
                "a user name or password is not allowed".into(),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(ConfigError::Url(
                "a query or fragment is not allowed".into(),
            ));
        }
        if scheme == "http" && !insecure {
            return Err(ConfigError::Url(format!(
                "{url}: plain http needs --insecure"
            )));
        }
        Ok(BrokerUrl(url))
    }

    /// `<base>/enroll`, same scheme.
    pub fn enroll(&self) -> Url {
        self.join(&["enroll"])
    }

    /// `<base>/link`, same scheme.
    pub fn account_link(&self) -> Url {
        self.join(&["link"])
    }

    /// `<base>/link/poll`, same scheme.
    pub fn account_link_poll(&self) -> Url {
        self.join(&["link", "poll"])
    }

    /// The broker's scheme, host and port, such as `https://broker.example`.
    pub fn origin(&self) -> String {
        self.0.origin().ascii_serialization()
    }

    /// True when `url` has the broker's scheme, host and port, and no user name or password.
    pub fn is_origin_of(&self, url: &Url) -> bool {
        url.origin() == self.0.origin() && url.username().is_empty() && url.password().is_none()
    }

    /// `<base>/agent`, with https mapped to wss and http to ws.
    pub fn agent(&self) -> Url {
        let mut url = self.join(&["agent"]);
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        // Switching between special schemes never fails.
        url.set_scheme(scheme).expect("http(s) to ws(s)");
        url
    }

    /// The address of this box on its route to the broker.
    /// Resolves the broker's host, then asks the kernel which local address a UDP socket
    /// connected to it would use. No packet is sent.
    pub fn local_address(&self) -> io::Result<IpAddr> {
        let broker = self
            .0
            .socket_addrs(|| None)?
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the host has no address"))?;
        let any: SocketAddr = if broker.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(any)?;
        socket.connect(broker)?;
        Ok(socket.local_addr()?.ip())
    }

    fn join(&self, segments: &[&str]) -> Url {
        let mut url = self.0.clone();
        // The scheme check in `parse` guarantees a base that can have a path.
        url.path_segments_mut()
            .expect("http(s) URLs have path segments")
            .pop_if_empty()
            .extend(segments);
        url
    }
}

impl fmt::Display for BrokerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Everything the agent keeps between runs. Debug redacts `credential`.
#[derive(Clone, PartialEq)]
pub struct AgentConfig {
    pub broker: BrokerUrl,
    pub agent_id: String,
    pub credential: String,
    pub ca_cert: Option<PathBuf>,
    pub insecure: bool,
    /// `None` means the number of cores.
    pub max_servers: Option<u32>,
    /// The image name prefixes this box trusts, as the owner wrote them.
    pub registries: Vec<String>,
    /// `None` means the local address of the route to the broker.
    pub advertise_addr: Option<String>,
    /// `None` means 4.
    pub keep_ended_hours: Option<u32>,
}

impl fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentConfig")
            .field("broker", &self.broker)
            .field("agent_id", &self.agent_id)
            .field("credential", &"<redacted>")
            .field("ca_cert", &self.ca_cert)
            .field("insecure", &self.insecure)
            .field("max_servers", &self.max_servers)
            .field("registries", &self.registries)
            .field("advertise_addr", &self.advertise_addr)
            .field("keep_ended_hours", &self.keep_ended_hours)
            .finish()
    }
}

/// The on-disk shape: `broker` is the URL string.
#[derive(Serialize, Deserialize)]
struct FileConfig {
    broker: String,
    agent_id: String,
    credential: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ca_cert: Option<PathBuf>,
    #[serde(default)]
    insecure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_servers: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    registries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    advertise_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keep_ended_hours: Option<u32>,
}

impl AgentConfig {
    pub const DEFAULT_PATH: &str = "/etc/gspawn/agent.toml";

    /// Reads and validates the file. The broker URL follows the file's own `insecure` value.
    pub fn load(path: &Path) -> Result<AgentConfig, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| match source.kind() {
            std::io::ErrorKind::NotFound => ConfigError::Missing(path.to_path_buf()),
            _ => ConfigError::Io {
                path: path.to_path_buf(),
                source,
            },
        })?;
        // The deserializer's message can echo the offending value, which may be
        // the credential. Report only where the problem is.
        let file: FileConfig = toml::from_str(&text).map_err(|e| ConfigError::Invalid {
            path: path.to_path_buf(),
            detail: e.span().map_or_else(String::new, |s| {
                let before = &text[..s.start];
                let line = before.matches('\n').count() + 1;
                let column = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
                format!(" at line {line}, column {column}")
            }),
        })?;
        let broker =
            BrokerUrl::parse(&file.broker, file.insecure).map_err(|e| ConfigError::Invalid {
                path: path.to_path_buf(),
                detail: format!(": {e}"),
            })?;
        Ok(AgentConfig {
            broker,
            agent_id: file.agent_id,
            credential: file.credential,
            ca_cert: file.ca_cert,
            insecure: file.insecure,
            max_servers: file.max_servers,
            registries: file.registries,
            advertise_addr: file.advertise_addr,
            keep_ended_hours: file.keep_ended_hours,
        })
    }

    /// Claims `path` for a new config file, before anything is spent on its content.
    /// Creates missing parent directories with mode 0700
    /// and a temporary file beside `path` with mode 0600.
    /// Fails with `Exists` when `path` exists and with `Write` when it cannot be written.
    /// Dropping the reservation removes the temporary file and keeps the directories.
    pub fn reserve(path: &Path) -> Result<Reservation, ConfigError> {
        let io = |source: io::Error| ConfigError::Write {
            path: path.to_path_buf(),
            source: without_temp_path(source),
        };
        if path.symlink_metadata().is_ok() {
            return Err(ConfigError::Exists(path.to_path_buf()));
        }
        // The temp file sits beside the target so the rename stays on one filesystem.
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(io)?;
        let file = NamedTempFile::new_in(dir).map_err(io)?;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(io)?;
        Ok(Reservation {
            path: path.to_path_buf(),
            file,
        })
    }
}

/// A claim on a config path, from [`AgentConfig::reserve`].
pub struct Reservation {
    path: PathBuf,
    file: NamedTempFile,
}

impl Reservation {
    /// Writes `config` to the reserved path, mode 0600.
    /// Never replaces a file that appeared since `reserve`: that fails with `Exists`.
    pub fn commit(mut self, config: &AgentConfig) -> Result<(), ConfigError> {
        let path = self.path;
        let io = |source: io::Error| ConfigError::Write {
            path: path.clone(),
            source: without_temp_path(source),
        };
        let file = FileConfig {
            broker: config.broker.to_string(),
            agent_id: config.agent_id.clone(),
            credential: config.credential.clone(),
            ca_cert: config.ca_cert.clone(),
            insecure: config.insecure,
            max_servers: config.max_servers,
            registries: config.registries.clone(),
            advertise_addr: config.advertise_addr.clone(),
            keep_ended_hours: config.keep_ended_hours,
        };
        let text =
            toml::to_string(&file).map_err(|_| io(io::Error::from(io::ErrorKind::InvalidData)))?;
        self.file.write_all(text.as_bytes()).map_err(io)?;
        // On disk before the name appears, so a crash never leaves an empty config behind.
        self.file.as_file().sync_all().map_err(io)?;
        match self.file.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                Err(ConfigError::Exists(path))
            }
            Err(e) => Err(io(e.error)),
        }
    }
}

/// tempfile appends the temporary file's name to some errors.
/// The operator knows only the config path, which the caller's error names.
fn without_temp_path(error: io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(_) => error,
        None => io::Error::from(error.kind()),
    }
}

/// Display names the path and, for a missing or unreadable file, says: run `gspawn up`.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{}: no config file, run `gspawn up`", .0.display())]
    Missing(PathBuf),
    /// `detail` is empty or starts with a separator, such as " at line 3, column 1".
    #[error("{}: invalid config{detail}", path.display())]
    Invalid { path: PathBuf, detail: String },
    #[error("{}: cannot access config, run `gspawn up`: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{}: cannot write config: {source}", path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "{}: a config file already exists, run `gspawn down` to enroll again",
        .0.display()
    )]
    Exists(PathBuf),
    #[error("invalid broker URL: {0}")]
    Url(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_to_a_broker_on_this_box_starts_at_loopback() {
        let url = BrokerUrl::parse("http://127.0.0.1:9", true).unwrap();
        assert_eq!(url.local_address().unwrap().to_string(), "127.0.0.1");
    }

    fn sample() -> AgentConfig {
        AgentConfig {
            broker: BrokerUrl::parse("https://lan.example/gspawn", false).unwrap(),
            agent_id: "agent-1".into(),
            credential: "s3cret-token".into(),
            ca_cert: Some(PathBuf::from("/etc/gspawn/ca.pem")),
            insecure: false,
            max_servers: Some(4),
            registries: vec![],
            advertise_addr: None,
            keep_ended_hours: None,
        }
    }

    #[test]
    fn only_a_url_on_the_brokers_own_site_shares_its_origin() {
        let broker = BrokerUrl::parse("https://broker.example/gspawn", false).unwrap();
        for (url, same) in [
            ("https://broker.example/link/BCDF-GHJK", true),
            ("https://broker.example:443/x", true),
            ("http://broker.example/x", false),
            ("https://broker.example:8443/x", false),
            ("https://broker.example.evil.example/x", false),
            ("https://broker.example@evil.example/x", false),
            ("https://user@broker.example/x", false),
            ("https://:secret@broker.example/x", false),
        ] {
            let parsed = Url::parse(url).unwrap();
            assert_eq!(broker.is_origin_of(&parsed), same, "{url}");
        }
    }

    #[test]
    fn urls_keep_the_path_prefix() {
        for input in ["https://lan.example/gspawn", "https://lan.example/gspawn/"] {
            let b = BrokerUrl::parse(input, false).unwrap();
            assert_eq!(b.enroll().as_str(), "https://lan.example/gspawn/enroll");
            assert_eq!(b.agent().as_str(), "wss://lan.example/gspawn/agent");
            assert_eq!(b.account_link().as_str(), "https://lan.example/gspawn/link");
            assert_eq!(
                b.account_link_poll().as_str(),
                "https://lan.example/gspawn/link/poll"
            );
        }
        let b = BrokerUrl::parse("https://lan.example:8443", false).unwrap();
        assert_eq!(b.agent().as_str(), "wss://lan.example:8443/agent");
    }

    #[test]
    fn plain_http_needs_insecure() {
        assert!(BrokerUrl::parse("http://10.0.0.1:8787", false).is_err());
        let b = BrokerUrl::parse("http://10.0.0.1:8787", true).unwrap();
        assert_eq!(b.agent().as_str(), "ws://10.0.0.1:8787/agent");
        assert!(BrokerUrl::parse("ftp://x", true).is_err());
    }

    #[test]
    fn urls_with_userinfo_a_query_or_a_fragment_are_refused() {
        for input in [
            "https://admin:hunter2@b.example",
            "https://:hunter2@b.example",
            "https://admin@b.example",
            // No scheme: the URL parser reads `admin` as the scheme and the rest as a path.
            "admin:hunter2@b.example",
            "http://admin:hunter2@b.example",
            "https://b.example/?hunter2",
            "https://b.example/#hunter2",
        ] {
            let err = BrokerUrl::parse(input, false).unwrap_err().to_string();
            assert!(!err.contains("hunter2"), "{err}");
        }
    }

    #[test]
    fn the_plain_http_error_names_the_flag() {
        let err = BrokerUrl::parse("http://10.0.0.1:8787", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--insecure"), "{err}");
    }

    #[test]
    fn a_bad_broker_url_in_the_file_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let body = "broker = \"ftp://b.example\"\nagent_id = \"a\"\ncredential = \"c\"\n";
        std::fs::write(&path, body).unwrap();
        let err = AgentConfig::load(&path).unwrap_err().to_string();
        assert!(err.contains(path.to_str().unwrap()), "{err}");
        assert!(err.contains("ftp"), "{err}");
    }

    #[test]
    fn config_round_trips_with_mode_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let config = sample();
        AgentConfig::reserve(&path)
            .unwrap()
            .commit(&config)
            .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(AgentConfig::load(&path).unwrap(), config);
    }

    #[test]
    fn reserve_refuses_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        std::fs::write(&path, "kept").unwrap();
        let err = AgentConfig::reserve(&path).err().unwrap();
        assert!(matches!(err, ConfigError::Exists(_)), "{err}");
        assert!(err.to_string().contains(path.to_str().unwrap()), "{err}");
    }

    #[test]
    fn commit_never_replaces_a_file_that_appeared_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let reservation = AgentConfig::reserve(&path).unwrap();
        std::fs::write(&path, "kept").unwrap();
        let err = reservation.commit(&sample()).unwrap_err();
        assert!(matches!(err, ConfigError::Exists(_)), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        // The temporary file is gone too.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn optional_fields_default_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        std::fs::write(
            &path,
            "broker = \"https://b.example\"\nagent_id = \"a\"\ncredential = \"c\"\n",
        )
        .unwrap();
        let c = AgentConfig::load(&path).unwrap();
        assert!(!c.insecure && c.ca_cert.is_none() && c.max_servers.is_none());
    }

    #[test]
    fn a_config_without_the_new_keys_loads_with_none_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        std::fs::write(
            &path,
            "broker = \"https://b.example\"\nagent_id = \"a\"\ncredential = \"c\"\n",
        )
        .unwrap();
        let c = AgentConfig::load(&path).unwrap();
        assert!(c.registries.is_empty());
        assert!(c.advertise_addr.is_none() && c.keep_ended_hours.is_none());
    }

    #[test]
    fn the_new_keys_survive_a_commit_and_a_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let config = AgentConfig {
            registries: vec![
                "ghcr.io/no42-org".into(),
                "registry.example.org:5000/games".into(),
            ],
            advertise_addr: Some("192.0.2.7".into()),
            keep_ended_hours: Some(12),
            ..sample()
        };
        AgentConfig::reserve(&path)
            .unwrap()
            .commit(&config)
            .unwrap();
        assert_eq!(AgentConfig::load(&path).unwrap(), config);
    }

    #[test]
    fn http_broker_in_file_needs_its_insecure_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let body = "broker = \"http://10.0.0.1:8787\"\nagent_id = \"a\"\ncredential = \"c\"\n";
        std::fs::write(&path, body).unwrap();
        assert!(AgentConfig::load(&path).is_err());
        std::fs::write(&path, format!("{body}insecure = true\n")).unwrap();
        assert!(AgentConfig::load(&path).is_ok());
    }

    #[test]
    fn debug_hides_the_credential() {
        let shown = format!("{:?}", sample());
        assert!(!shown.contains("s3cret-token"));
    }

    #[test]
    fn missing_file_error_names_path_and_up() {
        let err = AgentConfig::load(Path::new("/nonexistent/agent.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("/nonexistent/agent.toml") && err.contains("gspawn up"));
    }

    #[test]
    fn invalid_toml_error_names_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        std::fs::write(&path, "not = [toml").unwrap();
        let err = AgentConfig::load(&path).unwrap_err().to_string();
        assert!(err.contains(path.to_str().unwrap()));
    }

    #[test]
    fn invalid_config_errors_never_echo_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let head = "broker = \"https://b.example\"\nagent_id = \"a\"\n";
        for (body, secret) in [
            ("credential = 12345678\n", "12345678"),
            ("credential = \"abc-secret\n", "abc-secret"),
        ] {
            std::fs::write(&path, format!("{head}{body}")).unwrap();
            let err = AgentConfig::load(&path).unwrap_err().to_string();
            assert!(err.contains(path.to_str().unwrap()), "{err}");
            assert!(err.contains("line 3"), "{err}");
            assert!(!err.contains(secret), "{err}");
        }
    }

    #[test]
    fn reserve_failure_names_the_config_path_without_up_hint() {
        let dir = tempfile::tempdir().unwrap();
        // A file where a directory should be fails for root too.
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let path = file.join("agent.toml");
        let err = AgentConfig::reserve(&path).err().unwrap().to_string();
        assert!(err.contains(path.to_str().unwrap()), "{err}");
        assert!(!err.contains("gspawn up"), "{err}");
    }
}
