/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use gspawn::agent::{Agent, max_servers};
use gspawn::config::{AgentConfig, BrokerUrl};
use gspawn::console::Rcon;
use gspawn::containers::Docker;
use gspawn::host::HostFacts;
use gspawn::link;
use gspawn::packages::Registries;
use gspawn::servers::{Servers, ServersOptions};
use gspawn::store::Store;
use gspawn::tls::Trust;
use gspawn::up::{UpOptions, up};
use gspawn::uploads::{self, Uploads};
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
        /// An image name prefix this box trusts, such as registry.example.org/games. A spawn may name a package below it. Repeat the flag for more.
        #[arg(long = "registry")]
        registry: Vec<String>,
        /// The address players use to reach this box, default is the local address of
        /// the route to the broker
        #[arg(long)]
        advertise_addr: Option<String>,
        /// Hours of agent uptime an ended server stays listed and keeps its files, default is 4
        #[arg(long)]
        keep_ended_hours: Option<u32>,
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
        /// An image name prefix this box trusts, such as registry.example.org/games. A spawn may name a package below it. Repeat the flag for more. Replaces the registries of the config file.
        #[arg(long = "registry")]
        registry: Vec<String>,
        /// The address players use to reach this box, default is the address in the config
        /// file, else the local address of the route to the broker
        #[arg(long)]
        advertise_addr: Option<String>,
        /// Hours of agent uptime an ended server stays listed and keeps its files, default is
        /// the value in the config file, else 4
        #[arg(long)]
        keep_ended_hours: Option<u32>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let filter = EnvFilter::try_from_env("GSPAWN_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let filter = uploads::without_client_detail(filter);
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
            registry,
            advertise_addr,
            keep_ended_hours,
            config,
        } => {
            let options = UpOptions {
                broker,
                token,
                ca_cert,
                insecure,
                max_servers,
                registries: registry,
                advertise_addr,
                keep_ended_hours,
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
            config: config_path,
            state_dir,
            registry,
            advertise_addr,
            keep_ended_hours,
        } => {
            let config = match AgentConfig::load(&config_path) {
                Ok(config) => config,
                Err(e) => return fail(2, e),
            };
            // A flag wins over the file. A `--registry` flag replaces the file's list.
            let (prefixes, refusal) = if registry.is_empty() {
                (
                    config.registries.clone(),
                    format!("{}: invalid registries", config_path.display()),
                )
            } else {
                (registry, "invalid --registry".to_string())
            };
            if prefixes.is_empty() {
                tracing::warn!(
                    "no trusted registry is set, so no spawn can succeed. \
                     Use --registry, or set registries in the config file"
                );
            }
            let registries = match Registries::new(prefixes) {
                Ok(registries) => registries,
                Err(reason) => return fail(2, format!("{refusal}: {reason}")),
            };
            let advertise_addr = advertise_addr.or_else(|| config.advertise_addr.clone());
            let keep_ended_hours = keep_ended_hours.or(config.keep_ended_hours).unwrap_or(4);
            let keep_ended = Duration::from_secs(u64::from(keep_ended_hours) * 60 * 60);
            match run(config, &state_dir, registries, advertise_addr, keep_ended).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(1, e),
            }
        }
    }
}

/// The address players use to reach this box: `advertise_addr` when given, else the local
/// address of the route to the broker.
/// Waits until that route is known, because a box may start before its network is up.
async fn advertise_address(advertise_addr: Option<String>, broker: &BrokerUrl) -> String {
    if let Some(address) = advertise_addr {
        return address;
    }
    let mut attempt = 0;
    loop {
        let url = broker.clone();
        // The lookup resolves the broker's host with a blocking DNS query.
        let found = tokio::task::spawn_blocking(move || url.local_address()).await;
        match found.expect("the address lookup does not panic") {
            Ok(address) => return address.to_string(),
            Err(e) => {
                let delay = link::backoff_delay(attempt, rand::random_range(0.0..=1.0));
                tracing::error!(error = %e, ?delay,
                    "cannot find the address to advertise, trying again. \
                     Use --advertise-addr to set it");
                tokio::time::sleep(delay).await;
                attempt += 1;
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
    registries: Registries,
    advertise_addr: Option<String>,
    keep_ended: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    // Installed first, so a SIGTERM or Ctrl-C that arrives while the agent starts up is kept.
    // It ends the agent with status 0 once start-up is done, and does not cut start-up short.
    // The wait for the advertise address is the exception. It may never end, so a signal
    // ends it.
    // Both listeners live for the whole run. A listener made later misses a signal that
    // arrived before it, and the default action of that signal is gone by then.
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let trust = Trust::new(config.ca_cert.as_deref())?;
    let store = Store::open(state_dir).map_err(|e| {
        let dir = state_dir.display();
        format!("cannot create the state directory {dir}: {e}")
    })?;
    let address = tokio::select! {
        address = advertise_address(advertise_addr, &config.broker) => address,
        _ = sigint.recv() => return Ok(()),
        _ = sigterm.recv() => return Ok(()),
    };
    let host = HostFacts::detect();
    let options = ServersOptions {
        agent_id: config.agent_id.clone(),
        max_servers: max_servers(&config, &host),
        address,
        keep_ended,
        uploads: Uploads::new(&trust),
    };
    let servers = Servers::open(options, registries, store, Docker::local(), Rcon).await;
    let agent = Arc::new(Agent::new(&config, host, servers));
    tokio::select! {
        never = link::run(&config, &trust, agent) => match never {},
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
    }
    Ok(())
}
