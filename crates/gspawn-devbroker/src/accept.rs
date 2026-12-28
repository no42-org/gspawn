/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The listener: TCP, TLS, and the HTTP server in front of the routes.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post, put};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;

use crate::{App, Shared, TlsFiles, account_links, enroll, session, uploads};

/// The pause after a failed accept, so a persistent error does not spin the loop.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

/// The listening socket and its life cycle: serving, paused, serving again.
pub(crate) struct Acceptor {
    shared: Arc<Shared>,
    addr: SocketAddr,
    /// `Some` when serving TLS.
    tls: Option<TlsAcceptor>,
    /// None while paused.
    run: Mutex<Option<Run>>,
}

impl Acceptor {
    /// Binds `listen` and starts serving.
    /// A certificate or key file that is missing or holds no usable PEM
    /// gives an `InvalidInput` error naming the file.
    pub(crate) async fn start(
        listen: SocketAddr,
        tls: Option<&TlsFiles>,
        shared: Arc<Shared>,
    ) -> io::Result<Acceptor> {
        let tls = tls.map(tls_acceptor).transpose()?;
        let listener = TcpListener::bind(listen).await?;
        let addr = listener.local_addr()?;
        let acceptor = Acceptor {
            shared,
            addr,
            tls,
            run: Mutex::default(),
        };
        *acceptor.run.lock().unwrap() = Some(acceptor.serve(listener));
        Ok(acceptor)
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The broker's own URL, without a trailing slash.
    pub(crate) fn base(&self) -> String {
        format!("{}://{}", self.scheme(), self.addr)
    }

    fn scheme(&self) -> &'static str {
        if self.tls.is_some() { "https" } else { "http" }
    }

    /// Serves until the returned run is stopped.
    /// Owns every connection it accepts, so stopping cuts them all.
    /// Each connection does its own TLS handshake, so a slow or failing one blocks nothing else.
    fn serve(&self, listener: TcpListener) -> Run {
        let tls = self.tls.clone();
        let (stop_tx, mut stop) = watch::channel(false);
        let app = Router::new()
            .route("/enroll", post(enroll::enroll))
            .route("/link", post(account_links::start))
            .route("/link/poll", post(account_links::poll))
            .route("/agent", get(session::connect))
            // An artifact can be far larger than any other request.
            .route(
                "/uploads/{token}/{ticket}",
                put(uploads::receive).layer(DefaultBodyLimit::disable()),
            )
            .with_state(App {
                shared: self.shared.clone(),
                stop: stop_tx.subscribe(),
                scheme: self.scheme(),
            });
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                // A refutable `Ok(..)` pattern on accept would disable that branch after one error,
                // such as running out of file descriptors, and the broker would go deaf.
                let accepted = tokio::select! {
                    _ = stop.wait_for(|stopped| *stopped) => break,
                    accepted = listener.accept() => accepted,
                    // Finished connections must not pile up.
                    Some(_) = connections.join_next() => continue,
                };
                let Ok((tcp, _)) = accepted else {
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                };
                let service = TowerToHyperService::new(app.clone());
                let tls = tls.clone();
                connections.spawn(async move {
                    match tls {
                        Some(acceptor) => {
                            if let Ok(stream) = acceptor.accept(tcp).await {
                                serve_http(stream, service).await;
                            }
                        }
                        None => serve_http(tcp, service).await,
                    }
                });
            }
            connections.shutdown().await;
        });
        Run {
            stop: stop_tx,
            task,
        }
    }

    /// Stops accepting connections, drops every open connection, HTTP and agent alike,
    /// and frees the port.
    /// When it returns, nothing is served until `resume`, which binds the same port again.
    pub(crate) async fn pause(&self) {
        let run = self.run.lock().unwrap().take();
        if let Some(run) = run {
            run.stop().await;
        }
        // Agent tasks end on the stop signal. Wait until they have unregistered.
        while !self.shared.sessions.is_empty() {
            tokio::task::yield_now().await;
        }
    }

    /// Binds the address `start` reported and serves again.
    /// Does nothing when not paused.
    pub(crate) async fn resume(&self) -> io::Result<()> {
        if self.run.lock().unwrap().is_some() {
            return Ok(());
        }
        let listener = TcpListener::bind(self.addr).await?;
        *self.run.lock().unwrap() = Some(self.serve(listener));
        Ok(())
    }
}

impl Drop for Acceptor {
    fn drop(&mut self) {
        if let Some(run) = self.run.get_mut().unwrap().take() {
            run.stop.send_replace(true);
            run.task.abort();
        }
    }
}

/// One stretch of serving, from `start` or `resume` until `pause`.
struct Run {
    /// Set to true to end the run: the accept loop, every HTTP connection and every agent task.
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Run {
    /// Returns once the listener and all accepted HTTP connections are closed.
    async fn stop(self) {
        self.stop.send_replace(true);
        let _ = self.task.await;
    }
}

async fn serve_http<S>(stream: S, service: TowerToHyperService<Router>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let _ = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

fn invalid_input(path: &Path, what: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{}: {what}", path.display()),
    )
}

/// Builds the acceptor with the ring provider, so no process-wide default is needed.
fn tls_acceptor(files: &TlsFiles) -> io::Result<TlsAcceptor> {
    let certs = CertificateDer::pem_file_iter(&files.cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| invalid_input(&files.cert, e))?;
    if certs.is_empty() {
        return Err(invalid_input(&files.cert, "no certificate found"));
    }
    let key = PrivateKeyDer::from_pem_file(&files.key).map_err(|e| invalid_input(&files.key, e))?;
    // ring's default_provider is deprecated for lacking post-quantum key exchange.
    // A dev broker does not need it, and ring is the project's chosen provider.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_no_client_auth().with_single_cert(certs, key))
        .map_err(|e| invalid_input(&files.cert, e))?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}
