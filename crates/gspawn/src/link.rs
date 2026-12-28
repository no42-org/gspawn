/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's authenticated WebSocket to the broker.
//!
//! Game servers must survive a flapping control link,
//! so [`run`] reconnects for ever and never takes the process down.

use std::convert::Infallible;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{FutureExt, SinkExt, StreamExt};
use gspawn_protocol::{
    AgentMessage, BrokerMessage, ErrorCode, Event, Hello, Outcome, PROTOCOL_VERSION, ProtocolError,
    ProtocolVersion, Reply, Request, Unreadable, Welcome,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_tls_with_config};

use crate::config::AgentConfig;
use crate::printable::printable;
use crate::tls::Trust;

/// How often the agent pings the broker.
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
/// A connection that receives no frame for this long is dropped.
pub const LINK_SILENCE: Duration = Duration::from_secs(60);
/// The wait before the first reconnect, before jitter.
pub const BACKOFF_START: Duration = Duration::from_secs(1);
/// The longest wait between reconnects, before jitter.
pub const BACKOFF_CAP: Duration = Duration::from_secs(60);
/// A welcomed link that lasted this long resets the backoff.
pub const STABLE_LINK: Duration = Duration::from_secs(30);
/// The most requests handled at once per connection. One more is refused with `busy`.
pub const MAX_IN_FLIGHT: usize = 64;
/// The largest message or frame the broker may send, in bytes. A spawn with the largest
/// config fits several times over.
pub const MAX_BROKER_FRAME: usize = 1 << 20;

/// Limit for opening the connection and for the broker's welcome.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// What the link needs from the rest of the agent.
pub trait LinkPeer: Send + Sync + 'static {
    /// The broker accepted the hello of a new connection with this welcome.
    /// Called once per connection, before any request of that connection is handled.
    fn welcomed(&self, welcome: Welcome);
    /// The connection that `welcomed` announced has ended. Called once per `welcomed`.
    fn disconnected(&self);
    /// The hello for a new connection and every event after it, taken in one step.
    /// No state change falls between the two, and none is in both.
    fn attach(&self) -> impl Future<Output = (Hello, broadcast::Receiver<Event>)> + Send;
    /// Answers one request. Runs to completion even if the link drops meanwhile.
    /// The reply is discarded when the connection the request arrived on is gone.
    /// A panic becomes an `internal` reply and leaves the link up.
    fn handle(&self, request: Request) -> impl Future<Output = Outcome> + Send;
}

/// Holds the connection to the broker and never returns.
/// It reconnects after every failure, with backoff.
/// The credential is sent in the `Authorization` header and never logged.
pub async fn run(config: &AgentConfig, trust: &Trust, peer: Arc<impl LinkPeer>) -> Infallible {
    let mut attempt = 0u32;
    loop {
        let ended = connect_and_serve(config, trust, &peer, KEEPALIVE).await;
        tracing::error!(reason = %ended.reason, "link to the broker ended");
        if resets_backoff(ended.welcomed_for) {
            attempt = 0;
        }
        let delay = backoff_delay(attempt, rand::random_range(0.0..=1.0));
        attempt = attempt.saturating_add(1);
        tracing::info!(?delay, "reconnecting");
        tokio::time::sleep(delay).await;
    }
}

/// The wait before reconnect number `attempt` (0 is the first).
/// The base doubles from BACKOFF_START to BACKOFF_CAP. `jitter` in 0.0..=1.0 picks a point
/// between half the base and the base.
pub fn backoff_delay(attempt: u32, jitter: f64) -> Duration {
    let base = BACKOFF_START
        .saturating_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX))
        .min(BACKOFF_CAP);
    base.mul_f64(0.5 + 0.5 * jitter)
}

/// Whether a link that stayed welcomed this long starts the backoff over.
fn resets_backoff(welcomed_for: Duration) -> bool {
    welcomed_for >= STABLE_LINK
}

/// Why one connection ended.
struct Ended {
    /// How long the connection lasted after the broker's welcome. Zero without a welcome.
    welcomed_for: Duration,
    reason: String,
}

impl Ended {
    fn before_welcome(reason: impl Into<String>) -> Ended {
        Ended {
            welcomed_for: Duration::ZERO,
            reason: reason.into(),
        }
    }
}

/// How the link checks that the broker is alive.
/// A parameter so that tests can use short real intervals. A paused test clock is no option:
/// it jumps to the silence deadline while a pong is still in flight on the real socket.
#[derive(Clone, Copy)]
struct Keepalive {
    ping_interval: Duration,
    silence: Duration,
}

const KEEPALIVE: Keepalive = Keepalive {
    ping_interval: PING_INTERVAL,
    silence: LINK_SILENCE,
};

async fn connect_and_serve(
    config: &AgentConfig,
    trust: &Trust,
    peer: &Arc<impl LinkPeer>,
    keepalive: Keepalive,
) -> Ended {
    let mut socket = match tokio::time::timeout(HANDSHAKE_TIMEOUT, open(config, trust)).await {
        Ok(Ok(socket)) => socket,
        Ok(Err(reason)) => return Ended::before_welcome(reason),
        Err(_) => return Ended::before_welcome("connecting timed out"),
    };
    // Attached only now, so events cannot pile up while the socket opens.
    let (hello, events) = peer.attach().await;
    let welcome = match tokio::time::timeout(HANDSHAKE_TIMEOUT, greet(&mut socket, hello)).await {
        Ok(Ok(welcome)) => welcome,
        Ok(Err(reason)) => return Ended::before_welcome(reason),
        Err(_) => return Ended::before_welcome("no welcome in time"),
    };
    peer.welcomed(welcome);
    tracing::info!("connected to the broker");
    let welcomed_at = Instant::now();
    let reason = serve(socket, peer, events, keepalive).await;
    peer.disconnected();
    Ended {
        welcomed_for: welcomed_at.elapsed(),
        reason,
    }
}

async fn open(config: &AgentConfig, trust: &Trust) -> Result<Socket, String> {
    let mut request = config
        .broker
        .agent()
        .as_str()
        .into_client_request()
        .map_err(|e| e.to_string())?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", config.credential))
        .map_err(|_| "the credential is not a valid header value".to_string())?;
    // Keeps the value out of any debug print of the request.
    auth.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, auth);
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_BROKER_FRAME))
        .max_frame_size(Some(MAX_BROKER_FRAME));
    let connector = Some(trust.websocket_connector());
    let (socket, _) = connect_async_tls_with_config(request, Some(limits), false, connector)
        .await
        .map_err(|e| e.to_string())?;
    Ok(socket)
}

/// Sends the hello and waits for the broker's welcome.
async fn greet(socket: &mut Socket, hello: Hello) -> Result<Welcome, String> {
    send(socket, text(&AgentMessage::Hello(hello)), HANDSHAKE_TIMEOUT).await?;
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return match BrokerMessage::parse(&text) {
                    Ok(BrokerMessage::Welcome(welcome)) => {
                        if let Some(broker) = other_version(&welcome) {
                            tracing::warn!(%broker, agent = %PROTOCOL_VERSION,
                                "the broker speaks another protocol version");
                        }
                        Ok(welcome)
                    }
                    // The reason never quotes a value from the frame.
                    Err(Unreadable::Drop(reason)) => {
                        Err(format!("the broker answered the hello with {reason}"))
                    }
                    _ => Err("the broker answered the hello with something else".into()),
                };
            }
            Some(Ok(Message::Close(frame))) => return Err(describe_close(frame)),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.to_string()),
            None => return Err("connection closed".into()),
        }
    }
}

/// Serves requests and sends events until the connection ends. Returns why it ended.
/// Every send is bounded by the silence limit, so a broker that stops reading ends the connection.
async fn serve(
    mut socket: Socket,
    peer: &Arc<impl LinkPeer>,
    mut events: broadcast::Receiver<Event>,
    keepalive: Keepalive,
) -> String {
    let (replies_tx, mut replies) = mpsc::channel::<Reply>(MAX_IN_FLIGHT);
    let mut ping = tokio::time::interval_at(
        Instant::now() + keepalive.ping_interval,
        keepalive.ping_interval,
    );
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut silence_deadline = Instant::now() + keepalive.silence;
    loop {
        let frame = tokio::select! {
            frame = socket.next() => match frame {
                Some(Ok(frame)) => {
                    // Any frame, a pong included, proves the broker is alive.
                    silence_deadline = Instant::now() + keepalive.silence;
                    match frame {
                        Message::Text(message) => match on_text(&message, peer, &replies_tx) {
                            Some(answer) => text(&AgentMessage::Reply(answer)),
                            None => continue,
                        },
                        Message::Close(frame) => return describe_close(frame),
                        _ => continue,
                    }
                }
                Some(Err(e)) => return e.to_string(),
                None => return "connection closed".into(),
            },
            Some(reply) = replies.recv() => text(&AgentMessage::Reply(reply)),
            event = events.recv() => match event {
                Ok(event) => text(&AgentMessage::Event(event)),
                // The next hello carries every server's state, so no `server_state` is lost.
                // A dropped `upload_done` is lost, which the protocol tells the broker.
                Err(RecvError::Lagged(missed)) => {
                    return format!("the link fell {missed} events behind");
                }
                Err(RecvError::Closed) => return "the agent sends no more events".into(),
            },
            _ = ping.tick() => Message::Ping(Default::default()),
            _ = tokio::time::sleep_until(silence_deadline) => {
                return format!("no frame from the broker for {:?}", keepalive.silence);
            }
        };
        if let Err(reason) = send(&mut socket, frame, keepalive.silence).await {
            return reason;
        }
    }
}

/// Handles one text frame from the broker. Returns the answer to send at once, if any.
/// Each request runs in its own detached task, so a slow one blocks neither pings nor other requests.
/// A request holds a slot in `replies` from its arrival, so at most `MAX_IN_FLIGHT` are handled
/// or waiting to be sent. The one past that is answered with `busy`.
fn on_text(text: &str, peer: &Arc<impl LinkPeer>, replies: &mpsc::Sender<Reply>) -> Option<Reply> {
    match BrokerMessage::parse(text) {
        Ok(BrokerMessage::Welcome(_)) => {
            tracing::warn!("ignoring a welcome after the handshake");
            None
        }
        Ok(BrokerMessage::Request(request)) => {
            let id = request.id;
            let Ok(slot) = replies.clone().try_reserve_owned() else {
                return Some(error(
                    id,
                    ErrorCode::Busy,
                    format!("the agent already handles {MAX_IN_FLIGHT} requests"),
                ));
            };
            let peer = peer.clone();
            tokio::spawn(async move {
                let reply = match AssertUnwindSafe(peer.handle(request)).catch_unwind().await {
                    Ok(outcome) => Reply { id, outcome },
                    Err(_) => {
                        tracing::error!(id, "a request handler panicked");
                        error(
                            id,
                            ErrorCode::Internal,
                            "the agent failed while handling the request".into(),
                        )
                    }
                };
                // Dropped when the connection the request arrived on is gone.
                slot.send(reply);
            });
            None
        }
        Err(Unreadable::Answer(reply)) => Some(*reply),
        Err(Unreadable::Drop(reason)) => {
            tracing::warn!("dropping {reason} from the broker");
            None
        }
    }
}

/// The broker's protocol version when it is not the agent's. A broker that names none
/// speaks 0.1.
fn other_version(welcome: &Welcome) -> Option<ProtocolVersion> {
    let broker = welcome
        .protocol
        .unwrap_or(ProtocolVersion { major: 0, minor: 1 });
    (broker != PROTOCOL_VERSION).then_some(broker)
}

fn error(id: u64, code: ErrorCode, message: String) -> Reply {
    Reply {
        id,
        outcome: Outcome::Error(ProtocolError { code, message }),
    }
}

fn text(message: &AgentMessage) -> Message {
    Message::text(serde_json::to_string(message).expect("agent messages serialise"))
}

/// Sends one frame. Fails when the socket fails or the send takes longer than `limit`.
async fn send(socket: &mut Socket, frame: Message, limit: Duration) -> Result<(), String> {
    match tokio::time::timeout(limit, socket.send(frame)).await {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(_) => Err(format!("a send to the broker took longer than {limit:?}")),
    }
}

fn describe_close(frame: Option<CloseFrame>) -> String {
    match frame {
        Some(f) => format!(
            "closed by the broker: {} {}",
            u16::from(f.code),
            printable(&f.reason)
        ),
        None => "closed by the broker".into(),
    }
}

#[cfg(test)]
mod tests {
    use gspawn_protocol::{
        Call, ErrorCode, ProtocolError, ReplyBody, Server, ServerSpec, ServerState, ServerStatus,
    };
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;

    use super::*;

    #[test]
    fn backoff_doubles_to_the_cap() {
        let s = Duration::from_secs;
        assert_eq!(backoff_delay(0, 1.0), s(1));
        assert_eq!(backoff_delay(1, 1.0), s(2));
        assert_eq!(backoff_delay(5, 1.0), s(32));
        assert_eq!(backoff_delay(6, 1.0), s(60));
        assert_eq!(backoff_delay(u32::MAX, 1.0), s(60));
        assert_eq!(backoff_delay(2, 0.0), s(2));
    }

    /// A peer the tests drive. They emit its events, and its handler acts on the call:
    /// `status` panics, `stop` waits at `gate`, and every call answers with an empty list.
    struct Scripted {
        hello: Hello,
        events: broadcast::Sender<Event>,
        /// Opens when `MAX_IN_FLIGHT` handlers and the test wait at it.
        gate: tokio::sync::Barrier,
        /// The welcomes the link handed over, in order.
        welcomes: std::sync::Mutex<Vec<Welcome>>,
        /// For each handled request, how many welcomes had arrived by then.
        welcomes_at_handle: std::sync::Mutex<Vec<usize>>,
        /// How often the link said that a welcomed connection ended.
        disconnects: std::sync::atomic::AtomicUsize,
    }

    impl Scripted {
        /// `capacity` is how many events a slow link may fall behind before it lags.
        fn new(capacity: usize) -> Arc<Scripted> {
            let hello = Hello {
                protocol: gspawn_protocol::PROTOCOL_VERSION,
                agent_id: config_for("http://unused").agent_id,
                agent_version: "0.0.0".into(),
                arch: "x86_64".into(),
                cores: 1,
                memory_bytes: 1 << 30,
                max_servers: 1,
                packages: vec![],
                servers: vec![],
            };
            Arc::new(Scripted {
                hello,
                events: broadcast::channel(capacity).0,
                gate: tokio::sync::Barrier::new(MAX_IN_FLIGHT + 1),
                welcomes: Default::default(),
                welcomes_at_handle: Default::default(),
                disconnects: Default::default(),
            })
        }
    }

    impl LinkPeer for Scripted {
        fn welcomed(&self, welcome: Welcome) {
            self.welcomes.lock().unwrap().push(welcome);
        }
        fn disconnected(&self) {
            self.disconnects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        async fn attach(&self) -> (Hello, broadcast::Receiver<Event>) {
            (self.hello.clone(), self.events.subscribe())
        }
        async fn handle(&self, request: Request) -> Outcome {
            let welcomes = self.welcomes.lock().unwrap().len();
            self.welcomes_at_handle.lock().unwrap().push(welcomes);
            match request.call {
                Call::Status { .. } => panic!("the scripted handler fails"),
                Call::Stop { .. } => {
                    self.gate.wait().await;
                }
                _ => {}
            }
            Outcome::Result(ReplyBody::List { servers: vec![] })
        }
    }

    /// Short real intervals, so the keepalive tests finish in a few seconds.
    /// Ten pings fit into one silence window, so a stalled test runner does not end the link.
    const FAST: Keepalive = Keepalive {
        ping_interval: Duration::from_millis(100),
        silence: Duration::from_secs(1),
    };

    fn config_for(url: &str) -> AgentConfig {
        AgentConfig {
            broker: crate::config::BrokerUrl::parse(url, true).unwrap(),
            agent_id: "agent-1".into(),
            credential: "secret".into(),
            ca_cert: None,
            insecure: true,
            max_servers: None,
            registries: vec![],
            advertise_addr: None,
            keep_ended_hours: None,
        }
    }

    #[tokio::test]
    async fn a_silent_broker_ends_the_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (serving_tx, serving_rx) = tokio::sync::oneshot::channel();
        // Welcomes the agent, then says nothing and never reads again, so no pong comes back.
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await;
            ws.send(Message::text(r#"{"type":"welcome"}"#))
                .await
                .unwrap();
            ws.send(Message::Ping(Default::default())).await.unwrap();
            // The agent's pong proves it has read the welcome and is serving.
            while !matches!(ws.next().await, Some(Ok(Message::Pong(_)))) {}
            serving_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let trust = Trust::new(None).unwrap();
        let config = config_for(&url);
        let link = tokio::spawn(async move {
            connect_and_serve(&config, &trust, &Scripted::new(1), FAST).await
        });
        serving_rx.await.unwrap();
        let ended = tokio::time::timeout(10 * FAST.silence, link)
            .await
            .expect("the silence rule ends the connection")
            .unwrap();
        assert!(ended.welcomed_for >= FAST.silence, "{}", ended.reason);
        assert!(ended.reason.contains("no frame"), "{}", ended.reason);
    }

    #[tokio::test]
    async fn an_answer_to_the_hello_that_is_no_welcome_ends_the_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await;
            ws.send(Message::text(r#"{"type":"list","id":1}"#))
                .await
                .unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });
        let trust = Trust::new(None).unwrap();
        let ended = connect_and_serve(&config_for(&url), &trust, &Scripted::new(1), FAST).await;
        assert_eq!(ended.welcomed_for, Duration::ZERO);
        assert!(ended.reason.contains("something else"), "{}", ended.reason);
    }

    #[tokio::test]
    async fn a_welcome_with_a_bad_member_ends_the_connection_and_says_so() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await;
            let welcome = r#"{"type":"welcome","registry_logins":[
                {"registry":"marker.example.org","username":"marker-user","password":7319}]}"#;
            ws.send(Message::text(welcome)).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });
        let trust = Trust::new(None).unwrap();
        let ended = connect_and_serve(&config_for(&url), &trust, &Scripted::new(1), FAST).await;
        assert_eq!(ended.welcomed_for, Duration::ZERO);
        let reason = ended.reason;
        assert!(reason.contains("a welcome with a bad member"), "{reason}");
        for value in ["marker", "7319"] {
            assert!(!reason.contains(value), "{reason}");
        }
    }

    #[test]
    fn a_close_reason_is_shown_without_control_characters() {
        let shown = describe_close(Some(CloseFrame {
            code: 4001.into(),
            reason: "un\u{1b}[2Jauthorized\n".into(),
        }));
        assert!(shown.contains("4001 un"), "{shown}");
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
    }

    #[tokio::test]
    async fn pings_keep_a_quiet_broker_connected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (serving_tx, serving_rx) = tokio::sync::oneshot::channel();
        // Welcomes the agent, then sends nothing of its own.
        // It keeps reading, so the WebSocket library answers each ping with a pong.
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await;
            ws.send(Message::text(r#"{"type":"welcome"}"#))
                .await
                .unwrap();
            ws.send(Message::Ping(Default::default())).await.unwrap();
            // The agent's pong proves it has read the welcome and is serving.
            while !matches!(ws.next().await, Some(Ok(Message::Pong(_)))) {}
            serving_tx.send(()).unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });
        let trust = Trust::new(None).unwrap();
        let config = config_for(&url);
        let link = tokio::spawn(async move {
            connect_and_serve(&config, &trust, &Scripted::new(1), FAST).await
        });
        serving_rx.await.unwrap();
        let still_serving = tokio::time::timeout(3 * FAST.silence, link).await;
        assert!(
            still_serving.is_err(),
            "the link ended: {}",
            still_serving.unwrap().unwrap().reason
        );
    }

    #[test]
    fn a_broker_of_another_protocol_version_is_noticed() {
        let version = |major, minor| ProtocolVersion { major, minor };
        let welcome = |protocol| Welcome {
            protocol,
            registry_logins: vec![],
        };
        assert_eq!(other_version(&welcome(Some(PROTOCOL_VERSION))), None);
        assert_eq!(other_version(&welcome(None)), Some(version(0, 1)));
        assert_eq!(
            other_version(&welcome(Some(version(0, 3)))),
            Some(version(0, 3))
        );
    }

    #[test]
    fn the_backoff_resets_only_after_a_stable_link() {
        let s = Duration::from_secs;
        assert!(!resets_backoff(Duration::ZERO));
        assert!(!resets_backoff(s(29)));
        assert!(resets_backoff(s(30)));
        assert!(resets_backoff(s(3600)));
    }

    /// Longest a test waits for the link or the scripted broker.
    const WAIT: Duration = Duration::from_secs(10);

    async fn listen() -> (TcpListener, AgentConfig) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = config_for(&format!("http://{}", listener.local_addr().unwrap()));
        (listener, config)
    }

    /// Accepts the agent's connection and reads its hello. The agent has attached by then.
    async fn accept_hello(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        next_message(&mut ws).await;
        ws
    }

    async fn welcome(ws: &mut WebSocketStream<TcpStream>) {
        ws.send(Message::text(r#"{"type":"welcome"}"#))
            .await
            .unwrap();
    }

    /// Welcomes the agent with one login for `registry.test`.
    async fn welcome_with_login(ws: &mut WebSocketStream<TcpStream>) {
        ws.send(Message::text(WELCOME_WITH_LOGIN)).await.unwrap();
    }

    const WELCOME_WITH_LOGIN: &str = r#"{"type":"welcome","registry_logins":[{"registry":"registry.test","username":"u","password":"p"}]}"#;

    /// The welcome that `WELCOME_WITH_LOGIN` parses to.
    fn welcome_of_login() -> Welcome {
        let Ok(BrokerMessage::Welcome(welcome)) = BrokerMessage::parse(WELCOME_WITH_LOGIN) else {
            panic!("not a welcome");
        };
        welcome
    }

    /// The next text frame from the agent. Answers pings on the way.
    async fn next_message(ws: &mut WebSocketStream<TcpStream>) -> AgentMessage {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
                Some(Ok(_)) => {}
                other => panic!("the agent left: {other:?}"),
            }
        }
    }

    fn spawn_link(config: AgentConfig, peer: Arc<Scripted>) -> JoinHandle<Ended> {
        tokio::spawn(async move {
            let trust = Trust::new(None).unwrap();
            connect_and_serve(&config, &trust, &peer, FAST).await
        })
    }

    fn server_state(name: &str) -> Event {
        Event::ServerState {
            server: Server {
                spec: ServerSpec {
                    name: name.into(),
                    package: "openarena:1".into(),
                    settings: Default::default(),
                    max_lifetime_secs: None,
                    port: None,
                },
                status: ServerStatus {
                    state: ServerState::Ready,
                    address: Some("192.0.2.10".into()),
                    port: Some(27960),
                    reason: None,
                    message: None,
                    exit_code: None,
                    log_tail: None,
                    container_id: None,
                },
            },
        }
    }

    fn list_reply(id: u64) -> AgentMessage {
        AgentMessage::Reply(Reply {
            id,
            outcome: Outcome::Result(ReplyBody::List { servers: vec![] }),
        })
    }

    #[tokio::test]
    async fn an_event_reaches_the_broker() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(16);
        let events = peer.events.clone();
        let broker = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
            events.send(server_state("s-1")).unwrap();
            next_message(&mut ws).await
        });
        let link = spawn_link(config, peer);
        let received = tokio::time::timeout(WAIT, broker).await.unwrap().unwrap();
        assert_eq!(received, AgentMessage::Event(server_state("s-1")));
        link.abort();
    }

    #[tokio::test]
    async fn the_peer_gets_the_logins_of_the_welcome() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(16);
        let broker = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome_with_login(&mut ws).await;
            ws.send(Message::text(r#"{"type":"list","id":1}"#))
                .await
                .unwrap();
            next_message(&mut ws).await
        });
        let link = spawn_link(config, peer.clone());
        tokio::time::timeout(WAIT, broker).await.unwrap().unwrap();
        assert_eq!(*peer.welcomes.lock().unwrap(), [welcome_of_login()]);
        // The welcome was there when the first request was handled.
        assert_eq!(*peer.welcomes_at_handle.lock().unwrap(), [1]);
        link.abort();
    }

    #[tokio::test]
    async fn every_connection_hands_over_its_welcome() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(16);
        let broker = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome_with_login(&mut ws).await;
            drop(ws);
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
            // The reply proves the agent took the second welcome.
            ws.send(Message::text(r#"{"type":"list","id":1}"#))
                .await
                .unwrap();
            next_message(&mut ws).await
        });
        let first = spawn_link(config.clone(), peer.clone());
        tokio::time::timeout(WAIT, first).await.unwrap().unwrap();
        let link = spawn_link(config, peer.clone());
        tokio::time::timeout(WAIT, broker).await.unwrap().unwrap();
        link.abort();
        let empty = Welcome {
            protocol: None,
            registry_logins: vec![],
        };
        assert_eq!(*peer.welcomes.lock().unwrap(), [welcome_of_login(), empty]);
    }

    #[tokio::test]
    async fn a_connection_that_ends_tells_the_peer_once() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(16);
        tokio::spawn(async move {
            // The first connection ends before its welcome, the second after it.
            drop(accept_hello(&listener).await);
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
        });
        let disconnects = || peer.disconnects.load(std::sync::atomic::Ordering::SeqCst);
        let first = spawn_link(config.clone(), peer.clone());
        tokio::time::timeout(WAIT, first).await.unwrap().unwrap();
        assert_eq!(disconnects(), 0);
        let second = spawn_link(config, peer.clone());
        let ended = tokio::time::timeout(WAIT, second).await.unwrap().unwrap();
        assert!(ended.welcomed_for > Duration::ZERO, "{}", ended.reason);
        assert_eq!(disconnects(), 1);
    }

    #[tokio::test]
    async fn a_welcome_after_the_handshake_changes_nothing() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(16);
        let broker = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
            welcome_with_login(&mut ws).await;
            // The reply proves the second welcome was read.
            ws.send(Message::text(r#"{"type":"list","id":1}"#))
                .await
                .unwrap();
            next_message(&mut ws).await
        });
        let link = spawn_link(config, peer.clone());
        tokio::time::timeout(WAIT, broker).await.unwrap().unwrap();
        assert_eq!(peer.welcomes.lock().unwrap().len(), 1);
        link.abort();
    }

    #[tokio::test]
    async fn a_change_made_before_the_welcome_is_sent_after_it() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(16);
        let events = peer.events.clone();
        let broker = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            events.send(server_state("s-1")).unwrap();
            welcome(&mut ws).await;
            next_message(&mut ws).await
        });
        let link = spawn_link(config, peer);
        let received = tokio::time::timeout(WAIT, broker).await.unwrap().unwrap();
        assert_eq!(received, AgentMessage::Event(server_state("s-1")));
        link.abort();
    }

    #[tokio::test]
    async fn a_broker_frame_past_the_limit_ends_the_connection() {
        let (listener, config) = listen().await;
        tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
            let _ = ws
                .send(Message::text("x".repeat(MAX_BROKER_FRAME + 1)))
                .await;
            while let Some(Ok(_)) = ws.next().await {}
        });
        let ended = tokio::time::timeout(WAIT, spawn_link(config, Scripted::new(1)))
            .await
            .expect("the large frame ends the connection")
            .expect("the link does not panic");
        assert!(ended.reason.contains("too long"), "{}", ended.reason);
    }

    #[tokio::test]
    async fn a_lagged_event_stream_ends_the_connection() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(1);
        let events = peer.events.clone();
        tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
            // No await between the sends, so the link cannot read one in between.
            for id in ["s-1", "s-2", "s-3"] {
                events.send(server_state(id)).unwrap();
            }
            std::future::pending::<()>().await;
        });
        let ended = tokio::time::timeout(WAIT, spawn_link(config, peer))
            .await
            .expect("the lag ends the connection")
            .unwrap();
        assert!(ended.reason.contains("events"), "{}", ended.reason);
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_internal_and_keeps_the_link() {
        let (listener, config) = listen().await;
        let broker = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
            ws.send(Message::text(r#"{"type":"status","id":1,"name":"s-1"}"#))
                .await
                .unwrap();
            let failed = next_message(&mut ws).await;
            ws.send(Message::text(r#"{"type":"list","id":2}"#))
                .await
                .unwrap();
            (failed, next_message(&mut ws).await)
        });
        let link = spawn_link(config, Scripted::new(1));
        let (failed, after) = tokio::time::timeout(WAIT, broker).await.unwrap().unwrap();
        assert_eq!(
            failed,
            AgentMessage::Reply(Reply {
                id: 1,
                outcome: Outcome::Error(ProtocolError {
                    code: ErrorCode::Internal,
                    message: "the agent failed while handling the request".into(),
                }),
            })
        );
        assert_eq!(after, list_reply(2));
        assert!(!link.is_finished());
        link.abort();
    }

    #[tokio::test]
    async fn the_request_past_the_cap_is_refused_with_busy() {
        let (listener, config) = listen().await;
        let peer = Scripted::new(1);
        let gated = peer.clone();
        let cap = MAX_IN_FLIGHT as u64;
        let broker = tokio::spawn(async move {
            let mut ws = accept_hello(&listener).await;
            welcome(&mut ws).await;
            for id in 1..=cap + 1 {
                let stop = format!(r#"{{"type":"stop","id":{id},"name":"s-1"}}"#);
                ws.send(Message::text(stop)).await.unwrap();
            }
            // The first `cap` handlers wait at the gate, so only the refusal can come first.
            let refused = next_message(&mut ws).await;
            gated.gate.wait().await;
            let mut answered = Vec::new();
            for _ in 0..cap {
                answered.push(next_message(&mut ws).await);
            }
            (refused, answered)
        });
        let link = spawn_link(config, peer);
        let (refused, mut answered) = tokio::time::timeout(WAIT, broker).await.unwrap().unwrap();
        let AgentMessage::Reply(Reply {
            id,
            outcome: Outcome::Error(error),
        }) = refused
        else {
            panic!("expected a refusal, got {refused:?}");
        };
        assert_eq!((id, error.code), (cap + 1, ErrorCode::Busy));
        answered.sort_by_key(|reply| match reply {
            AgentMessage::Reply(reply) => reply.id,
            _ => u64::MAX,
        });
        assert_eq!(answered, (1..=cap).map(list_reply).collect::<Vec<_>>());
        link.abort();
    }
}
