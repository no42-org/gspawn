/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use gspawn::account_link::Invitation;
use gspawn::agent::{Agent, max_servers};
use gspawn::config::{AgentConfig, BrokerUrl};
use gspawn::console::Rcon;
use gspawn::containers::Docker;
use gspawn::down::{DownOptions, Found, Outcome, down};
use gspawn::host::HostFacts;
use gspawn::link;
use gspawn::packages::Registries;
use gspawn::servers::{Servers, ServersOptions};
use gspawn::service::Service;
use gspawn::status::{Link, StatusFile, agent_runs, render};
use gspawn::store::Store;
use gspawn::tls::Trust;
use gspawn::up::{Enrolled, UpOptions, up};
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
        /// One-time enrollment token. Without it, up prints a link to open in a browser
        #[arg(long, env = "GSPAWN_TOKEN", hide_env_values = true)]
        token: Option<String>,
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
        /// Where the agent keeps its server records, which must be none
        #[arg(long, default_value = Store::DEFAULT_ROOT)]
        state_dir: PathBuf,
    },
    /// Connect to the broker and serve until stopped
    Run {
        /// The config file written by `gspawn up`
        #[arg(long, default_value = AgentConfig::DEFAULT_PATH)]
        config: PathBuf,
        /// Where the agent keeps its server records and server directories
        #[arg(long, default_value = Store::DEFAULT_ROOT)]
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
    /// Tell whether the agent runs, whether it is connected and which servers it has
    Status {
        /// Where the agent keeps its server records and its status file
        #[arg(long, default_value = Store::DEFAULT_ROOT)]
        state_dir: PathBuf,
    },
    /// Take the box out of service: remove every game server container, the state and the config file
    Down {
        /// Do not ask before removing
        #[arg(long)]
        yes: bool,
        /// The config file written by `gspawn up`
        #[arg(long, default_value = AgentConfig::DEFAULT_PATH)]
        config: PathBuf,
        /// Where the agent keeps its server records and server directories
        #[arg(long, default_value = Store::DEFAULT_ROOT)]
        state_dir: PathBuf,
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
            state_dir,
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
                state_dir,
            };
            up_command(options).await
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
            let Settings {
                prefixes,
                prefixes_from,
                advertise_addr,
                keep_ended_hours,
            } = Settings::merge(registry, advertise_addr, keep_ended_hours, &config);
            let refusal = match prefixes_from {
                Source::Flag => "invalid --registry".to_string(),
                Source::File => format!("{}: invalid registries", config_path.display()),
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
            let keep_ended = Duration::from_secs(u64::from(keep_ended_hours) * 60 * 60);
            match run(config, &state_dir, registries, advertise_addr, keep_ended).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(1, e),
            }
        }
        Command::Status { state_dir } => {
            let status = match StatusFile::in_dir(&state_dir).read() {
                Ok(status) => status.filter(agent_runs),
                Err(e) => return fail(1, e),
            };
            let Some(status) = status else {
                println!("the agent is not running");
                return ExitCode::FAILURE;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            print!("{}", render(&status, now));
            match status.link {
                Link::Connected => ExitCode::SUCCESS,
                Link::Connecting => ExitCode::FAILURE,
            }
        }
        Command::Down {
            yes,
            config,
            state_dir,
        } => down_command(yes, DownOptions { config, state_dir }).await,
    }
}

/// `gspawn up`: enrolls, by token or by a link it prints, then starts the service.
/// A signal before the box is enrolled ends it with 128 plus the signal's number.
async fn up_command(options: UpOptions) -> ExitCode {
    // A lost SSH session hangs up, which is likely while a person looks for a browser.
    let signals = signal(SignalKind::hangup()).and_then(|hangup| {
        let interrupt = signal(SignalKind::interrupt())?;
        Ok((hangup, interrupt, signal(SignalKind::terminate())?))
    });
    let (mut hangup, mut interrupt, mut terminate) = match signals {
        Ok(signals) => signals,
        Err(e) => return fail(1, e),
    };
    // Returning from main would wait for a DNS lookup of `up`, which runs on a blocking thread
    // that nothing can interrupt.
    let interrupted = |code| -> ! {
        eprintln!("gspawn: interrupted, the box is not enrolled");
        std::process::exit(code)
    };
    // `up` comes first, so an enrollment that has finished is never reported as interrupted.
    // Dropping it removes the file it reserved.
    let done = tokio::select! {
        biased;
        done = up(&options, invite) => done,
        _ = hangup.recv() => interrupted(129),
        _ = interrupt.recv() => interrupted(130),
        _ = terminate.recv() => interrupted(143),
    };
    let Enrolled { config, linked } = match done {
        Ok(done) => done,
        Err(e) => return fail(1, e),
    };
    let path = options.config.display();
    let (started, written) = match linked {
        None => {
            let enrolled = format!("enrolled as {}", config.agent_id);
            (
                format!("{enrolled}, service started"),
                format!("{enrolled}, config written to {path}"),
            )
        }
        Some(to) => {
            let linked = format!("\nLinked to {} as \"{}\".", to.account, to.box_name);
            (
                format!("{linked} Service started."),
                format!("{linked} Config written to {path}."),
            )
        }
    };
    let Some(service) = Service::managing(&options.config, &options.state_dir) else {
        println!("{written}");
        return ExitCode::SUCCESS;
    };
    match service.start() {
        Ok(()) => {
            println!("{started}");
            ExitCode::SUCCESS
        }
        Err(reason) => {
            println!("{written}");
            eprintln!("gspawn: enrolled, but the service did not start: {reason}");
            eprintln!("gspawn: start it with: {}", Service::START_BY_HAND);
            ExitCode::from(1)
        }
    }
}

/// Tells the owner how to approve the link.
fn invite(invitation: &Invitation) {
    let Invitation { url, code } = invitation;
    println!("\nTo link this box, open:\n    {url}");
    println!("Check that the page shows the code {code}.");
    println!("Waiting for approval...");
}

/// `gspawn down`: shows what it finds, asks unless `yes`, then removes it all.
async fn down_command(yes: bool, options: DownOptions) -> ExitCode {
    if !yes && !std::io::stdin().is_terminal() {
        return fail(1, "down needs --yes when it cannot ask");
    }
    let service = Service::managing(&options.config, &options.state_dir);
    let agreed = |found: &Found| {
        println!("gspawn down removes:");
        match found.containers.len() {
            0 => {}
            1 => println!("  1 game server container"),
            n => println!("  {n} game server containers"),
        }
        if found.state {
            println!("  the state in {}", options.state_dir.display());
        }
        if found.config {
            println!("  the config file {}", options.config.display());
        }
        yes || says_yes(&mut std::io::stdin().lock())
    };
    match down(&options, &Docker::local(), service.as_ref(), agreed).await {
        Ok(Outcome::Nothing) => {
            println!("nothing to clean");
            ExitCode::SUCCESS
        }
        Ok(Outcome::Declined) => {
            println!("nothing changed");
            ExitCode::FAILURE
        }
        Ok(Outcome::Clean) => {
            println!("the box is clean");
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, e),
    }
}

/// Where the registry prefixes of a run came from.
#[derive(Debug, PartialEq)]
enum Source {
    Flag,
    File,
}

/// The settings of `gspawn run` that the config file also holds.
#[derive(Debug, PartialEq)]
struct Settings {
    prefixes: Vec<String>,
    prefixes_from: Source,
    /// `None` means the local address of the route to the broker.
    advertise_addr: Option<String>,
    keep_ended_hours: u32,
}

impl Settings {
    /// A flag wins over the file. One or more `--registry` flags replace the file's
    /// list as a whole. With neither flag nor file, the list is empty and the retention
    /// time is 4 hours.
    fn merge(
        registry: Vec<String>,
        advertise_addr: Option<String>,
        keep_ended_hours: Option<u32>,
        file: &AgentConfig,
    ) -> Settings {
        let (prefixes, prefixes_from) = if registry.is_empty() {
            (file.registries.clone(), Source::File)
        } else {
            (registry, Source::Flag)
        };
        Settings {
            prefixes,
            prefixes_from,
            advertise_addr: advertise_addr.or_else(|| file.advertise_addr.clone()),
            keep_ended_hours: keep_ended_hours.or(file.keep_ended_hours).unwrap_or(4),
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

/// Asks `Remove all of this? [y/N]` and reads one line of `input` as the answer.
/// Yes is `y` or `yes`, in any letter case and with any surrounding whitespace.
/// Anything else is no, an input that ends or fails included.
fn says_yes(input: &mut impl BufRead) -> bool {
    print!("Remove all of this? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = input.read_line(&mut answer);
    let answer = answer.trim();
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

fn fail(status: u8, error: impl std::fmt::Display) -> ExitCode {
    eprintln!("gspawn: {error}");
    ExitCode::from(status)
}

/// Serves the link and keeps the status file current until Ctrl-C or SIGTERM. Then it
/// removes the status file, returns and leaves every container running, so the next
/// start picks the servers up again.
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
    let status = StatusFile::in_dir(state_dir);
    tokio::select! {
        never = link::run(&config, &trust, agent.clone()) => match never {},
        never = agent.keep_status(&status) => match never {},
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
    }
    if let Err(e) = status.remove() {
        tracing::warn!(error = %e, "cannot remove the status file");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(registries: &[&str], addr: Option<&str>, hours: Option<u32>) -> AgentConfig {
        AgentConfig {
            broker: BrokerUrl::parse("https://b.example", false).unwrap(),
            agent_id: "a".into(),
            credential: "c".into(),
            ca_cert: None,
            insecure: false,
            max_servers: None,
            registries: registries.iter().map(|r| r.to_string()).collect(),
            advertise_addr: addr.map(String::from),
            keep_ended_hours: hours,
        }
    }

    #[test]
    fn only_y_and_yes_mean_yes() {
        for yes in ["y", "yes", "Y\n", " YES \n", "Yes", "y\nn\n"] {
            assert!(says_yes(&mut yes.as_bytes()), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "yess", "y es", "ja", "n\ny\n"] {
            assert!(!says_yes(&mut no.as_bytes()), "{no:?}");
        }
    }

    #[test]
    fn a_flag_wins_over_the_file() {
        let f = file(&["ghcr.io/a"], Some("192.0.2.1"), Some(1));
        let s = Settings::merge(
            vec!["ghcr.io/b".into()],
            Some("192.0.2.2".into()),
            Some(2),
            &f,
        );
        assert_eq!(s.prefixes, ["ghcr.io/b"]);
        assert_eq!(s.prefixes_from, Source::Flag);
        assert_eq!(s.advertise_addr.as_deref(), Some("192.0.2.2"));
        assert_eq!(s.keep_ended_hours, 2);
    }

    #[test]
    fn the_file_fills_what_no_flag_sets() {
        let f = file(&["ghcr.io/a"], Some("192.0.2.1"), Some(1));
        let s = Settings::merge(vec![], None, None, &f);
        assert_eq!(s.prefixes, ["ghcr.io/a"]);
        assert_eq!(s.prefixes_from, Source::File);
        assert_eq!(s.advertise_addr.as_deref(), Some("192.0.2.1"));
        assert_eq!(s.keep_ended_hours, 1);
    }

    #[test]
    fn without_flag_and_file_the_defaults_apply() {
        let s = Settings::merge(vec![], None, None, &file(&[], None, None));
        assert!(s.prefixes.is_empty());
        assert_eq!(s.advertise_addr, None);
        assert_eq!(s.keep_ended_hours, 4);
    }

    #[test]
    fn one_registry_flag_drops_every_prefix_of_the_file() {
        let f = file(&["ghcr.io/a", "ghcr.io/b"], None, None);
        let s = Settings::merge(vec!["ghcr.io/c".into()], None, None, &f);
        assert_eq!(s.prefixes, ["ghcr.io/c"]);
    }
}
