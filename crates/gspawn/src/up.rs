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
    #[error(
        "{}: a config file already exists, remove it to enroll again",
        .0.display()
    )]
    AlreadyEnrolled(PathBuf),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Enroll(#[from] EnrollError),
}

/// Enrolls with the broker and writes the config to `options.config`, mode 0600.
/// An existing file is never replaced, so a second run cannot destroy a working credential.
/// Nothing is written when any step fails.
pub async fn up(options: &UpOptions) -> Result<AgentConfig, UpError> {
    let broker = BrokerUrl::parse(&options.broker, options.insecure)?;
    if options.config.exists() {
        return Err(UpError::AlreadyEnrolled(options.config.clone()));
    }
    let trust = Trust::new(options.ca_cert.as_deref())?;
    let enrollment = enroll(&broker, &options.token, &trust).await?;
    let config = AgentConfig {
        broker,
        agent_id: enrollment.agent_id,
        credential: enrollment.credential,
        ca_cert: options.ca_cert.clone(),
        insecure: options.insecure,
        max_servers: options.max_servers,
    };
    config.save(&options.config)?;
    Ok(config)
}
