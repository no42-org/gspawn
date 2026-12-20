/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What the agent keeps between runs: the broker URL and the agent config file.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use url::Url;

/// A broker base URL. Knows the two URLs an agent needs.
#[derive(Clone, Debug, PartialEq)]
pub struct BrokerUrl(Url);

impl BrokerUrl {
    /// Accepts https, and http only when `insecure` is true.
    pub fn parse(input: &str, insecure: bool) -> Result<BrokerUrl, ConfigError> {
        let url = Url::parse(input).map_err(|e| ConfigError::Url(format!("{input}: {e}")))?;
        match url.scheme() {
            "https" => {}
            "http" if insecure => {}
            "http" => {
                return Err(ConfigError::Url(format!(
                    "{input}: plain http needs insecure = true"
                )));
            }
            other => {
                return Err(ConfigError::Url(format!(
                    "{input}: unsupported scheme {other}"
                )));
            }
        }
        Ok(BrokerUrl(url))
    }

    /// `<base>/enroll`, same scheme.
    pub fn enroll(&self) -> Url {
        self.join("enroll")
    }

    /// `<base>/agent`, with https mapped to wss and http to ws.
    pub fn agent(&self) -> Url {
        let mut url = self.join("agent");
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        // Switching between special schemes never fails.
        url.set_scheme(scheme).expect("http(s) to ws(s)");
        url
    }

    fn join(&self, segment: &str) -> Url {
        let mut url = self.0.clone();
        // The scheme check in `parse` guarantees a base that can have a path.
        url.path_segments_mut()
            .expect("http(s) URLs have path segments")
            .pop_if_empty()
            .push(segment);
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
            location: e.span().map_or_else(String::new, |s| {
                let before = &text[..s.start];
                let line = before.matches('\n').count() + 1;
                let column = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
                format!(" at line {line}, column {column}")
            }),
        })?;
        Ok(AgentConfig {
            broker: BrokerUrl::parse(&file.broker, file.insecure)?,
            agent_id: file.agent_id,
            credential: file.credential,
            ca_cert: file.ca_cert,
            insecure: file.insecure,
            max_servers: file.max_servers,
        })
    }

    /// Writes the file with mode 0600 through a temporary file and a rename.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let io = |source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        };
        let file = FileConfig {
            broker: self.broker.to_string(),
            agent_id: self.agent_id.clone(),
            credential: self.credential.clone(),
            ca_cert: self.ca_cert.clone(),
            insecure: self.insecure,
            max_servers: self.max_servers,
        };
        let text = toml::to_string(&file).expect("config serializes to TOML");
        // The temp file sits beside the target so the rename stays on one filesystem.
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(io)?;
        tmp.write_all(text.as_bytes()).map_err(io)?;
        tmp.persist(path).map_err(|e| io(e.error))?;
        Ok(())
    }
}

/// Display names the path and, for a missing or unreadable file, says: run `gspawn up`.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{}: no config file, run `gspawn up`", .0.display())]
    Missing(PathBuf),
    #[error("{}: invalid config{location}", path.display())]
    Invalid { path: PathBuf, location: String },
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
    #[error("invalid broker URL {0}")]
    Url(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> AgentConfig {
        AgentConfig {
            broker: BrokerUrl::parse("https://lan.example/gspawn", false).unwrap(),
            agent_id: "agent-1".into(),
            credential: "s3cret-token".into(),
            ca_cert: Some(PathBuf::from("/etc/gspawn/ca.pem")),
            insecure: false,
            max_servers: Some(4),
        }
    }

    #[test]
    fn urls_keep_the_path_prefix() {
        for input in ["https://lan.example/gspawn", "https://lan.example/gspawn/"] {
            let b = BrokerUrl::parse(input, false).unwrap();
            assert_eq!(b.enroll().as_str(), "https://lan.example/gspawn/enroll");
            assert_eq!(b.agent().as_str(), "wss://lan.example/gspawn/agent");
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
    fn config_round_trips_with_mode_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let config = sample();
        config.save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(AgentConfig::load(&path).unwrap(), config);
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
    fn save_failure_names_path_without_up_hint() {
        let path = Path::new("/nonexistent-dir/agent.toml");
        let err = sample().save(path).unwrap_err().to_string();
        assert!(err.contains("/nonexistent-dir/agent.toml"), "{err}");
        assert!(!err.contains("gspawn up"), "{err}");
    }
}
