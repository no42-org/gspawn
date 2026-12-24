/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What `gspawn up` does: enroll with the broker and save the result.

use std::path::{Path, PathBuf};

use crate::config::{AgentConfig, BrokerUrl, ConfigError};
use crate::enroll::{EnrollError, enroll};
use crate::packages::Registries;
use crate::status::{StatusFile, agent_runs};
use crate::store::{Store, Unreadable};
use crate::tls::{TlsError, Trust};

/// The inputs of `gspawn up`. There is no `Debug`, because `token` is a secret.
pub struct UpOptions {
    pub broker: String,
    /// The one-time enrollment token.
    pub token: String,
    pub ca_cert: Option<PathBuf>,
    /// Allows a plain `http` broker URL.
    pub insecure: bool,
    pub max_servers: Option<u32>,
    /// Image name prefixes to trust. Each is checked before the token is spent.
    pub registries: Vec<String>,
    pub advertise_addr: Option<String>,
    pub keep_ended_hours: Option<u32>,
    /// Where the config is written.
    pub config: PathBuf,
    /// Where the agent keeps its server records. Must hold none.
    pub state_dir: PathBuf,
}

/// Why `up` did not enroll. No variant prints the token.
#[derive(Debug, thiserror::Error)]
pub enum UpError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Enroll(#[from] EnrollError),
    #[error(transparent)]
    Unreadable(#[from] Unreadable),
    #[error("invalid --registry: {0}")]
    Registry(String),
    #[error("cannot store the CA certificate path {}: {reason}", path.display())]
    CaPath { path: PathBuf, reason: String },
    #[error("{}: the state directory holds servers of an earlier enrollment, run `gspawn down` first", .0.display())]
    StateInUse(PathBuf),
    #[error("an agent still runs as process {0}, run `gspawn down` first")]
    AgentRuns(u32),
}

/// The form of a CA certificate path that the config file can hold:
/// absolute, because `gspawn run` may start in another directory than `up`,
/// and UTF-8, because the config file is TOML.
fn storable(path: &Path) -> Result<PathBuf, UpError> {
    let refuse = |reason: String| UpError::CaPath {
        path: path.to_owned(),
        reason,
    };
    let absolute = std::path::absolute(path).map_err(|e| refuse(e.to_string()))?;
    match absolute.to_str() {
        Some(_) => Ok(absolute),
        None => Err(refuse("the config file holds UTF-8 text only".into())),
    }
}

/// Enrolls with the broker and writes the config to `options.config`, mode 0600.
/// Creates the config file's missing directories, mode 0700.
/// An existing file is never replaced, so a second run cannot destroy a working credential.
/// The token is sent only once the config path is known to be writable
/// and every input known to be storable, so neither a bad path nor a bad option spends it.
/// A state directory that holds a server record, or whose status file names a running agent,
/// is refused, also before the token is sent.
/// No config file is written when any step fails.
/// A relative `ca_cert` is stored as an absolute path.
pub async fn up(options: &UpOptions) -> Result<AgentConfig, UpError> {
    let broker = BrokerUrl::parse(&options.broker, options.insecure)?;
    let ca_cert = options.ca_cert.as_deref().map(storable).transpose()?;
    let trust = Trust::new(options.ca_cert.as_deref())?;
    Registries::new(options.registries.clone()).map_err(UpError::Registry)?;
    if Store::holds_records(&options.state_dir)? {
        return Err(UpError::StateInUse(options.state_dir.clone()));
    }
    // An agent with no servers left holds no record, and would carry on under the old
    // enrollment in the state directory of the new one.
    let status = StatusFile::in_dir(&options.state_dir).read()?;
    if let Some(status) = status.filter(agent_runs) {
        return Err(UpError::AgentRuns(status.pid));
    }
    let reservation = AgentConfig::reserve(&options.config)?;
    let enrollment = enroll(&broker, &options.token, &trust).await?;
    let config = AgentConfig {
        broker,
        agent_id: enrollment.agent_id,
        credential: enrollment.credential,
        ca_cert,
        insecure: options.insecure,
        max_servers: options.max_servers,
        registries: options.registries.clone(),
        advertise_addr: options.advertise_addr.clone(),
        keep_ended_hours: options.keep_ended_hours,
    };
    reservation.commit(&config)?;
    Ok(config)
}
