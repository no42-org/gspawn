/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What `gspawn up` does: enroll with the broker and save the result.

use std::path::PathBuf;

use crate::config::{AgentConfig, BrokerUrl, ConfigError};
use crate::enroll::{EnrollError, enroll};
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
    /// Where the config is written.
    pub config: PathBuf,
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
}

/// Enrolls with the broker and writes the config to `options.config`, mode 0600.
/// Creates the config file's missing directories, mode 0700.
/// An existing file is never replaced, so a second run cannot destroy a working credential.
/// The token is sent only once the config path is known to be writable,
/// so a bad path never spends it. No config file is written when any step fails.
/// A relative `ca_cert` is stored as an absolute path.
pub async fn up(options: &UpOptions) -> Result<AgentConfig, UpError> {
    let broker = BrokerUrl::parse(&options.broker, options.insecure)?;
    let trust = Trust::new(options.ca_cert.as_deref())?;
    // `gspawn run` may start in another directory than `up`.
    let ca_cert = options.ca_cert.as_deref().map(|path| {
        std::path::absolute(path)
            .expect("the CA file was just read, so the working directory exists")
    });
    let reservation = AgentConfig::reserve(&options.config)?;
    let enrollment = enroll(&broker, &options.token, &trust).await?;
    let config = AgentConfig {
        broker,
        agent_id: enrollment.agent_id,
        credential: enrollment.credential,
        ca_cert,
        insecure: options.insecure,
        max_servers: options.max_servers,
    };
    reservation.commit(&config)?;
    Ok(config)
}
