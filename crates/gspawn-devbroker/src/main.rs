/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use gspawn_devbroker::console::{Describer, command};
use gspawn_devbroker::{DevBroker, DevBrokerOptions, TlsFiles};
use gspawn_protocol::RegistryLogin;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::broadcast::error::RecvError;

/// A broker for trying the gspawn agent by hand
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// The enrollment token agents must present
    #[arg(long)]
    token: String,
    /// Address to listen on
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    /// PEM certificate chain, server certificate first. Serves HTTPS and WSS.
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// PEM private key for --tls-cert
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Directory to write received uploads to, created when missing.
    /// Without it, the upload command is refused.
    #[arg(long)]
    uploads: Option<PathBuf>,
    /// A registry to send a login for in every welcome, at most once.
    /// The user comes from GSPAWN_REGISTRY_USER and the password from GSPAWN_REGISTRY_PASSWORD.
    #[arg(long, value_name = "REGISTRY")]
    registry_login: Option<String>,
}

/// The login `--registry-login` asks for, or `None` without the flag.
/// `Err` names what is missing. The password stays out of the message.
fn registry_login(registry: Option<String>) -> Result<Option<RegistryLogin>, String> {
    let Some(registry) = registry else {
        return Ok(None);
    };
    let var = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    match (var("GSPAWN_REGISTRY_USER"), var("GSPAWN_REGISTRY_PASSWORD")) {
        (Some(username), Some(password)) => Ok(Some(RegistryLogin {
            registry,
            username,
            password,
        })),
        _ => Err("--registry-login needs GSPAWN_REGISTRY_USER and GSPAWN_REGISTRY_PASSWORD".into()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let login = match registry_login(cli.registry_login) {
        Ok(login) => login,
        Err(e) => {
            eprintln!("gspawn-devbroker: {e}");
            return ExitCode::from(2);
        }
    };
    let tls = cli
        .tls_cert
        .zip(cli.tls_key)
        .map(|(cert, key)| TlsFiles { cert, key });
    let broker = match DevBroker::start(DevBrokerOptions {
        listen: cli.listen,
        token: cli.token,
        tls,
        uploads: cli.uploads,
        registry_logins: login.into_iter().collect(),
        ..Default::default()
    })
    .await
    {
        Ok(broker) => broker,
        Err(e) => {
            eprintln!("gspawn-devbroker: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Installed before the line below, which tells a waiting script the broker is ready to signal.
    let signals = signal(SignalKind::interrupt()).and_then(|interrupt| {
        let terminate = signal(SignalKind::terminate())?;
        Ok((interrupt, terminate))
    });
    let (mut interrupt, mut terminate) = match signals {
        Ok(signals) => signals,
        Err(e) => {
            eprintln!("gspawn-devbroker: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("listening on {}, type help for commands", broker.addr());

    let mut events = broker.events();
    tokio::spawn(async move {
        let mut describer = Describer::default();
        loop {
            match events.recv().await {
                Ok(event) => println!("{}", describer.describe(&event)),
                Err(RecvError::Lagged(missed)) => println!("missed {missed} events"),
                Err(RecvError::Closed) => return,
            }
        }
    });

    let mut input = BufReader::new(tokio::io::stdin()).lines();
    let prompt = async {
        // End of input stops the prompt only. The broker serves until Ctrl-C.
        while let Ok(Some(line)) = input.next_line().await {
            let out = command(&broker, &line).await;
            if !out.is_empty() {
                println!("{out}");
            }
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        _ = prompt => {}
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    drop(broker);
    // Stdin is read on a blocking thread that nothing can interrupt.
    // Returning from main would wait for it, so Ctrl-C would need an Enter first.
    std::process::exit(0)
}
