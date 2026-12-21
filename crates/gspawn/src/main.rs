/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use gspawn::agent::{Agent, max_servers};
use gspawn::config::AgentConfig;
use gspawn::console::Rcon;
use gspawn::containers::Docker;
use gspawn::games::Games;
use gspawn::host::HostFacts;
use gspawn::link;
use gspawn::servers::{Servers, ServersOptions};
use gspawn::store::Store;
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
        /// Where the agent keeps its server records and server directories
        #[arg(long, default_value = "/var/lib/gspawn")]
        state_dir: PathBuf,
        /// The directory with one game definition file per game
        #[arg(long, default_value = "/etc/gspawn/games")]
        games_dir: PathBuf,
        /// The address players use to reach this box, default is the local address of
        /// the route to the broker
        #[arg(long)]
        advertise_addr: Option<String>,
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
        Command::Run {
            config,
            state_dir,
            games_dir,
            advertise_addr,
        } => {
            let config = match AgentConfig::load(&config) {
                Ok(config) => config,
                Err(e) => return fail(2, e),
            };
            match run(config, &state_dir, &games_dir, advertise_addr).await {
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

/// Serves the link until Ctrl-C or SIGTERM. Then it returns and leaves every container
/// running, so the next start picks the servers up again.
async fn run(
    config: AgentConfig,
    state_dir: &Path,
    games_dir: &Path,
    advertise_addr: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Installed first, so a SIGTERM that arrives while the agent starts up is kept. It ends
    // the agent with status 0 once start-up is done, and does not cut start-up short.
    let mut sigterm = signal(SignalKind::terminate())?;
    let trust = Trust::new(config.ca_cert.as_deref())?;
    let store = Store::open(state_dir).map_err(|e| {
        let dir = state_dir.display();
        format!("cannot create the state directory {dir}: {e}")
    })?;
    let address = match advertise_addr {
        Some(address) => address,
        None => config
            .broker
            .local_address()
            .map_err(|e| {
                format!("cannot find the address to advertise, use --advertise-addr: {e}")
            })?
            .to_string(),
    };
    let host = HostFacts::detect();
    let options = ServersOptions {
        agent_id: config.agent_id.clone(),
        max_servers: max_servers(&config, &host),
        address,
    };
    let games = Games::load(games_dir);
    let servers = Servers::open(options, games, store, Docker::local(), Rcon).await;
    let agent = Arc::new(Agent::new(&config, host, servers));
    tokio::select! {
        never = link::run(&config, &trust, agent) => match never {},
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
    Ok(())
}
