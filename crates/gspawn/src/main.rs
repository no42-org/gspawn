/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use gspawn::agent::Agent;
use gspawn::config::AgentConfig;
use gspawn::host::HostFacts;
use gspawn::link;
use gspawn::tls::Trust;
use gspawn::up::{UpOptions, up};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about = "The gspawn agent")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Enroll with a broker and write the config file
    Up {
        /// Broker base URL, for example https://broker.example
        #[arg(long)]
        broker: String,
        /// One-time enrollment token
        #[arg(long, env = "GSPAWN_TOKEN", hide_env_values = true)]
        token: String,
        /// PEM file with the CA certificate that signed the broker's certificate
        #[arg(long)]
        ca_cert: Option<PathBuf>,
        /// Allow a plain http broker URL
        #[arg(long)]
        insecure: bool,
        /// Most game servers to run at once, default is the number of cores
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        max_servers: Option<u32>,
        /// Where to write the config file
        #[arg(long, default_value = AgentConfig::DEFAULT_PATH)]
        config: PathBuf,
    },
    /// Connect to the broker and serve until stopped
    Run {
        /// The config file written by `gspawn up`
        #[arg(long, default_value = AgentConfig::DEFAULT_PATH)]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let filter = EnvFilter::try_from_env("GSPAWN_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command {
        Command::Up {
            broker,
            token,
            ca_cert,
            insecure,
            max_servers,
            config,
        } => {
            let options = UpOptions {
                broker,
                token,
                ca_cert,
                insecure,
                max_servers,
                config,
            };
            match up(&options).await {
                Ok(done) => {
                    println!(
                        "enrolled as {}, config written to {}",
                        done.agent_id,
                        options.config.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(1, e),
            }
        }
        Command::Run { config } => {
            let config = match AgentConfig::load(&config) {
                Ok(config) => config,
                Err(e) => return fail(2, e),
            };
            match run(config).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(1, e),
            }
        }
    }
}

fn fail(status: u8, error: impl std::fmt::Display) -> ExitCode {
    eprintln!("gspawn: {error}");
    ExitCode::from(status)
}

/// Serves the link until Ctrl-C or SIGTERM.
async fn run(config: AgentConfig) -> Result<(), Box<dyn std::error::Error>> {
    let trust = Trust::new(config.ca_cert.as_deref())?;
    let agent = Arc::new(Agent::new(&config, HostFacts::detect()));
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        never = link::run(&config, &trust, agent) => match never {},
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
    Ok(())
}
