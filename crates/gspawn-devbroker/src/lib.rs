/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Library behind the gspawn-devbroker binary.
//!
//! [`DevBroker`] plays the broker side of the gspawn protocol.
//! It is the reference implementation of that side and the driver for agent tests.

pub mod console;
#[cfg(feature = "testing")]
pub mod testing;

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Json, State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use gspawn_protocol::{
    AgentMessage, BrokerMessage, CloseReason, EnrollRefusal, EnrollRequest, EnrollResponse, Hello,
    Outcome, PROTOCOL_VERSION, Reply, Welcome,
};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use rand::distr::{Alphanumeric, SampleString};
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;

/// How long [`DevBroker::request`] waits for a reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The pause after a failed accept, so a persistent error does not spin the loop.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

/// Capacity of the event channel. A receiver that falls further behind loses the oldest events.
const EVENT_BACKLOG: usize = 1024;

pub struct DevBrokerOptions {
    /// Address to listen on. Port 0 picks a free port.
    pub listen: SocketAddr,
    /// The enrollment token. It stays valid for the life of the process.
    /// A real broker's token works once. This one enrolls any number of agents.
    pub token: String,
    /// `None` serves plain HTTP.
    pub tls: Option<TlsFiles>,
}

/// PEM files for serving HTTPS and WSS.
/// `cert` holds the certificate chain, server certificate first.
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// What happened at the broker, in order.
#[derive(Debug, Clone)]
pub enum BrokerEvent {
    /// A box enrolled and received an agent ID and credential.
    Enrolled { agent_id: String },
    /// An agent's hello was accepted. The welcome goes out right after this event.
    Connected { hello: Hello },
    /// The agent's connection ended. Not emitted when a newer connection replaced it.
    Disconnected { agent_id: String },
    /// An agent sent a reply, whether or not a request is waiting for it.
    Reply { agent_id: String, reply: Reply },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error("agent is not connected")]
    NotConnected,
    #[error("agent disconnected before it replied")]
    Disconnected,
    #[error("no reply within 10 seconds")]
    Timeout,
}

/// A broker for tests and manual use. Dropping it shuts it down.
pub struct DevBroker {
    shared: Arc<Shared>,
    addr: SocketAddr,
    /// `Some` when serving TLS.
    tls: Option<TlsAcceptor>,
    /// None while paused.
    run: Mutex<Option<Run>>,
}

impl DevBroker {
    /// Binds `options.listen` and starts serving.
    /// With `tls: Some(..)` it serves HTTPS and WSS.
    /// A certificate or key file that is missing or holds no usable PEM
    /// gives an `InvalidInput` error naming the file.
    pub async fn start(options: DevBrokerOptions) -> io::Result<DevBroker> {
        let tls = options.tls.as_ref().map(tls_acceptor).transpose()?;
        let listener = TcpListener::bind(options.listen).await?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            token: options.token,
            events: broadcast::channel(EVENT_BACKLOG).0,
            state: Mutex::default(),
        });
        let run = Mutex::new(Some(serve(listener, &shared, tls.clone())));
        Ok(DevBroker {
            shared,
            addr,
            tls,
            run,
        })
    }

    /// The address the broker listens on, with the real port when port 0 was asked for.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Broker events in order. Each call returns a fresh receiver that sees later events only.
    pub fn events(&self) -> broadcast::Receiver<BrokerEvent> {
        self.shared.events.subscribe()
    }

    /// The agents connected and welcomed right now.
    pub fn agents(&self) -> Vec<String> {
        let mut agents: Vec<_> = self.shared.state().conns.keys().cloned().collect();
        agents.sort();
        agents
    }

    /// Sends a request and waits for the reply with the same ID.
    /// `make` receives the ID the broker picked.
    /// Fails with `Disconnected` if the agent's connection ends first
    /// and with `Timeout` after 10 seconds.
    pub async fn request(
        &self,
        agent_id: &str,
        make: impl FnOnce(u64) -> BrokerMessage,
    ) -> Result<Outcome, RequestError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let id = {
            let mut state = self.shared.state();
            let conn = state
                .conns
                .get(agent_id)
                .ok_or(RequestError::NotConnected)?;
            let (conn_id, tx) = (conn.id, conn.tx.clone());
            state.next_request += 1;
            let id = state.next_request;
            let text = serde_json::to_string(&make(id)).expect("broker messages serialise");
            tx.send(Out::Text(text))
                .map_err(|_| RequestError::NotConnected)?;
            state.pending.insert(
                id,
                Pending {
                    agent_id: agent_id.into(),
                    conn_id,
                    reply: reply_tx,
                },
            );
            id
        };
        let result = tokio::time::timeout(REQUEST_TIMEOUT, reply_rx).await;
        match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err(RequestError::Disconnected),
            Err(_) => {
                self.shared.state().pending.remove(&id);
                Err(RequestError::Timeout)
            }
        }
    }

    /// Sends raw text to an agent, for testing how it takes bad input.
    pub async fn send_raw(&self, agent_id: &str, text: &str) -> Result<(), RequestError> {
        self.shared
            .state()
            .conns
            .get(agent_id)
            .and_then(|conn| conn.tx.send(Out::Text(text.into())).ok())
            .ok_or(RequestError::NotConnected)
    }

    /// Drops the agent's connection without a close frame.
    pub fn disconnect(&self, agent_id: &str) {
        if let Some(conn) = self.shared.state().conns.get(agent_id) {
            let _ = conn.tx.send(Out::Drop);
        }
    }

    /// Stops accepting connections, drops every open connection, HTTP and agent alike,
    /// and frees the port.
    /// When it returns, nothing is served until `resume`, which binds the same port again.
    pub async fn pause(&self) {
        let run = self.run.lock().unwrap().take();
        if let Some(run) = run {
            run.stop().await;
        }
        // Agent tasks end on the stop signal. Wait until they have unregistered.
        while !self.shared.state().conns.is_empty() {
            tokio::task::yield_now().await;
        }
    }

    /// Binds the address `start` reported and serves again.
    /// Issued credentials stay valid. Does nothing when the broker is not paused.
    pub async fn resume(&self) -> io::Result<()> {
        if self.run.lock().unwrap().is_some() {
            return Ok(());
        }
        let listener = TcpListener::bind(self.addr).await?;
        *self.run.lock().unwrap() = Some(serve(listener, &self.shared, self.tls.clone()));
        Ok(())
    }
}

impl Drop for DevBroker {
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

/// What a connection task is told to do.
enum Out {
    Text(String),
    /// End the connection at once, with no close frame.
    Drop,
}

struct Shared {
    token: String,
    events: broadcast::Sender<BrokerEvent>,
    state: Mutex<BrokerState>,
}

#[derive(Default)]
struct BrokerState {
    /// Credential to the agent ID it was issued for.
    credentials: HashMap<String, String>,
    enrolled: u64,
    conns: HashMap<String, Conn>,
    next_conn: u64,
    pending: HashMap<u64, Pending>,
    next_request: u64,
}

struct Conn {
    /// Tells a connection from the one that replaced it.
    id: u64,
    tx: mpsc::UnboundedSender<Out>,
}

struct Pending {
    agent_id: String,
    conn_id: u64,
    reply: oneshot::Sender<Result<Outcome, RequestError>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, BrokerState> {
        self.state.lock().unwrap()
    }

    /// Emits under the state lock, so events keep the order of the state changes they report.
    fn emit(&self, event: BrokerEvent) {
        let _ = self.events.send(event);
    }

    fn fail_pending(state: &mut BrokerState, agent_id: &str, conn_id: u64) {
        let ids: Vec<u64> = state
            .pending
            .iter()
            .filter(|(_, p)| p.agent_id == agent_id && p.conn_id == conn_id)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(pending) = state.pending.remove(&id) {
                let _ = pending.reply.send(Err(RequestError::Disconnected));
            }
        }
    }
}

/// Serves until the returned run is stopped.
/// Owns every connection it accepts, so stopping cuts them all.
/// Each connection does its own TLS handshake, so a slow or failing one blocks nothing else.
fn serve(listener: TcpListener, shared: &Arc<Shared>, tls: Option<TlsAcceptor>) -> Run {
    let (stop_tx, mut stop) = watch::channel(false);
    let app = Router::new()
        .route("/enroll", post(enroll))
        .route("/agent", get(agent))
        .with_state(App {
            shared: shared.clone(),
            stop: stop_tx.subscribe(),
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

/// Router state: the broker, and the signal that ends the run serving this router.
#[derive(Clone)]
struct App {
    shared: Arc<Shared>,
    stop: watch::Receiver<bool>,
}

async fn enroll(
    State(app): State<App>,
    body: Result<Json<EnrollRequest>, JsonRejection>,
) -> Response {
    let shared = app.shared;
    match body {
        Ok(Json(request)) if request.token == shared.token => {
            let credential = Alphanumeric.sample_string(&mut rand::rng(), 32);
            let mut state = shared.state();
            state.enrolled += 1;
            let agent_id = format!("agent-{}", state.enrolled);
            state
                .credentials
                .insert(credential.clone(), agent_id.clone());
            shared.emit(BrokerEvent::Enrolled {
                agent_id: agent_id.clone(),
            });
            Json(EnrollResponse {
                agent_id,
                credential,
            })
            .into_response()
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(EnrollRefusal {
                error: "invalid token".into(),
            }),
        )
            .into_response(),
    }
}

async fn agent(State(app): State<App>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    let App { shared, stop } = app;
    let agent_id = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|credential| shared.state().credentials.get(credential).cloned());
    upgrade.on_upgrade(move |socket| run_connection(shared, stop, socket, agent_id))
}

/// Runs one agent connection from handshake to end, then cleans up after it.
async fn run_connection(
    shared: Arc<Shared>,
    mut stop: watch::Receiver<bool>,
    mut socket: WebSocket,
    agent_id: Option<String>,
) {
    let Some(agent_id) = agent_id else {
        close_with(&mut socket, CloseReason::Unauthorized).await;
        return;
    };
    let mut conn_id = None;
    // Biased, so a stopped run never registers a new agent.
    tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => {}
        _ = converse(&shared, &mut socket, &agent_id, &mut conn_id) => {}
    }
    let Some(conn_id) = conn_id else { return };
    let mut state = shared.state();
    Shared::fail_pending(&mut state, &agent_id, conn_id);
    if state
        .conns
        .get(&agent_id)
        .is_some_and(|conn| conn.id == conn_id)
    {
        state.conns.remove(&agent_id);
        shared.emit(BrokerEvent::Disconnected { agent_id });
    }
}

async fn close_with(socket: &mut WebSocket, reason: CloseReason) {
    let frame = CloseFrame {
        code: reason.code(),
        reason: reason.as_str().into(),
    };
    let _ = socket.send(Message::Close(Some(frame))).await;
}

/// The handshake, then the message loop.
/// Sets `conn_id` once the agent is registered, so the caller knows what to clean up.
/// The agent is registered before the welcome goes out,
/// so a request made as soon as the agent has the welcome finds it.
async fn converse(
    shared: &Shared,
    socket: &mut WebSocket,
    agent_id: &str,
    conn_id: &mut Option<u64>,
) {
    let Some(hello) = accept_hello(socket, agent_id).await else {
        return;
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut state = shared.state();
        state.next_conn += 1;
        let id = state.next_conn;
        if let Some(old) = state.conns.insert(agent_id.into(), Conn { id, tx }) {
            let _ = old.tx.send(Out::Drop);
            Shared::fail_pending(&mut state, agent_id, old.id);
        }
        *conn_id = Some(id);
        shared.emit(BrokerEvent::Connected { hello });
    }
    let welcome = BrokerMessage::Welcome(Welcome {
        protocol: Some(PROTOCOL_VERSION),
    });
    let welcome = serde_json::to_string(&welcome).expect("welcome serialises");
    if socket.send(Message::text(welcome)).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Out::Text(text)) => {
                    if socket.send(Message::text(text)).await.is_err() {
                        return;
                    }
                }
                Some(Out::Drop) | None => return,
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(AgentMessage::Reply(reply)) = serde_json::from_str(&text) {
                        deliver(shared, agent_id, reply);
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Reads and checks the hello.
/// Closes the socket with the matching code and returns None when the agent is not acceptable.
async fn accept_hello(socket: &mut WebSocket, agent_id: &str) -> Option<Hello> {
    let first = loop {
        match socket.recv().await? {
            Ok(Message::Text(text)) => break text,
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            _ => return None,
        }
    };
    let Ok(AgentMessage::Hello(hello)) = serde_json::from_str(&first) else {
        close_with(socket, CloseReason::ProtocolMismatch).await;
        return None;
    };
    if !PROTOCOL_VERSION.is_compatible_with(hello.protocol) {
        close_with(socket, CloseReason::ProtocolMismatch).await;
        return None;
    }
    if hello.agent_id != agent_id {
        close_with(socket, CloseReason::Unauthorized).await;
        return None;
    }
    Some(hello)
}

fn deliver(shared: &Shared, agent_id: &str, reply: Reply) {
    let mut state = shared.state();
    if state
        .pending
        .get(&reply.id)
        .is_some_and(|p| p.agent_id == agent_id)
    {
        let pending = state.pending.remove(&reply.id).expect("checked above");
        let _ = pending.reply.send(Ok(reply.outcome.clone()));
    }
    shared.emit(BrokerEvent::Reply {
        agent_id: agent_id.into(),
        reply,
    });
}
