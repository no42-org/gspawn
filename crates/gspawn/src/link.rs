/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent's authenticated WebSocket to the broker.
//!
//! Game servers must survive a flapping control link,
//! so [`run`] reconnects for ever and never takes the process down.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gspawn_protocol::{
    AgentMessage, BrokerMessage, ErrorCode, Hello, Outcome, ProtocolError, Reply,
};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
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

/// Limit for opening the connection and for the broker's welcome.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// What the link needs from the rest of the agent.
pub trait LinkPeer: Send + Sync + 'static {
    /// The state sent as `hello` on every connect.
    fn hello(&self) -> Hello;
    /// Answers one broker request. Only messages that carry an ID reach it.
    /// The request runs to completion even if the link drops meanwhile,
    /// so a handler is never cut in half by a reconnect.
    /// The reply is discarded when the connection the request arrived on is gone.
    fn handle(&self, request: BrokerMessage) -> impl Future<Output = Outcome> + Send;
}

/// Holds the connection to the broker and never returns.
/// It reconnects after every failure, with backoff.
/// The credential is sent in the `Authorization` header and never logged.
pub async fn run(config: &AgentConfig, trust: &Trust, peer: Arc<impl LinkPeer>) -> Infallible {
    let mut attempt = 0u32;
    loop {
        let ended = connect_and_serve(config, trust, &peer, KEEPALIVE).await;
        tracing::error!(reason = %ended.reason, "link to the broker ended");
        if ended.welcomed {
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

/// Why one connection ended.
struct Ended {
    /// The broker accepted the hello before the connection ended.
    welcomed: bool,
    reason: String,
}

impl Ended {
    fn before_welcome(reason: impl Into<String>) -> Ended {
        Ended {
            welcomed: false,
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
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, greet(&mut socket, peer.hello())).await {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => return Ended::before_welcome(reason),
        Err(_) => return Ended::before_welcome("no welcome in time"),
    }
    tracing::info!("connected to the broker");
    Ended {
        welcomed: true,
        reason: serve(socket, peer, keepalive).await,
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
    let (socket, _) =
        connect_async_tls_with_config(request, None, false, Some(trust.websocket_connector()))
            .await
            .map_err(|e| e.to_string())?;
    Ok(socket)
}

/// Sends the hello and waits for the broker's welcome.
async fn greet(socket: &mut Socket, hello: Hello) -> Result<(), String> {
    send(socket, &AgentMessage::Hello(hello)).await?;
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return match serde_json::from_str(&text) {
                    Ok(BrokerMessage::Welcome) => Ok(()),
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

/// Serves requests until the connection ends. Returns why it ended.
async fn serve(mut socket: Socket, peer: &Arc<impl LinkPeer>, keepalive: Keepalive) -> String {
    let (replies_tx, mut replies) = mpsc::unbounded_channel::<Reply>();
    let mut ping = tokio::time::interval_at(
        Instant::now() + keepalive.ping_interval,
        keepalive.ping_interval,
    );
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut silence_deadline = Instant::now() + keepalive.silence;
    loop {
        let result = tokio::select! {
            frame = socket.next() => match frame {
                Some(Ok(frame)) => {
                    // Any frame, a pong included, proves the broker is alive.
                    silence_deadline = Instant::now() + keepalive.silence;
                    match frame {
                        Message::Text(text) => {
                            on_text(&text, peer, &replies_tx);
                            Ok(())
                        }
                        Message::Close(frame) => return describe_close(frame),
                        _ => Ok(()),
                    }
                }
                Some(Err(e)) => return e.to_string(),
                None => return "connection closed".into(),
            },
            Some(reply) = replies.recv() => send(&mut socket, &AgentMessage::Reply(reply)).await,
            _ = ping.tick() => socket.send(Message::Ping(Default::default())).await.map_err(|e| e.to_string()),
            _ = tokio::time::sleep_until(silence_deadline) => {
                return format!("no frame from the broker for {:?}", keepalive.silence);
            }
        };
        if let Err(reason) = result {
            return reason;
        }
    }
}

/// Handles one text frame from the broker.
/// Each request runs in its own detached task, so a slow one blocks neither pings nor other requests.
fn on_text(text: &str, peer: &Arc<impl LinkPeer>, replies: &mpsc::UnboundedSender<Reply>) {
    match serde_json::from_str::<BrokerMessage>(text) {
        Ok(BrokerMessage::Welcome) => tracing::warn!("ignoring a welcome after the handshake"),
        Ok(request) => {
            let Some(id) = request.id() else { return };
            let (peer, replies) = (peer.clone(), replies.clone());
            tokio::spawn(async move {
                let outcome = peer.handle(request).await;
                // A send error means the connection is gone and the reply has nowhere to go.
                let _ = replies.send(Reply { id, outcome });
            });
        }
        Err(_) => match serde_json::from_str::<serde_json::Value>(text) {
            Err(e) => tracing::warn!("dropping text that is not JSON: {e}"),
            Ok(value) => {
                let kind = value["type"].as_str().unwrap_or("");
                match value["id"].as_u64() {
                    Some(id) => {
                        let _ = replies.send(Reply {
                            id,
                            outcome: Outcome::Error(ProtocolError {
                                code: ErrorCode::UnknownRequest,
                                message: format!("no such request: {kind}"),
                            }),
                        });
                    }
                    None => tracing::warn!(kind, "dropping a message without an id"),
                }
            }
        },
    }
}

async fn send(socket: &mut Socket, message: &AgentMessage) -> Result<(), String> {
    let text = serde_json::to_string(message).expect("agent messages serialise");
    socket
        .send(Message::text(text))
        .await
        .map_err(|e| e.to_string())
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

    struct Quiet;

    impl LinkPeer for Quiet {
        fn hello(&self) -> Hello {
            crate::agent::Agent::new(
                &config_for("http://unused"),
                crate::host::HostFacts::detect(),
            )
            .hello()
        }
        async fn handle(&self, _: BrokerMessage) -> Outcome {
            unreachable!("the broker sends no requests")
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
            connect_and_serve(&config, &trust, &Arc::new(Quiet), FAST).await
        });
        serving_rx.await.unwrap();
        let ended = tokio::time::timeout(10 * FAST.silence, link)
            .await
            .expect("the silence rule ends the connection")
            .unwrap();
        assert!(ended.welcomed, "{}", ended.reason);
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
        let ended = connect_and_serve(&config_for(&url), &trust, &Arc::new(Quiet), FAST).await;
        assert!(!ended.welcomed);
        assert!(ended.reason.contains("something else"), "{}", ended.reason);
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
            connect_and_serve(&config, &trust, &Arc::new(Quiet), FAST).await
        });
        serving_rx.await.unwrap();
        let still_serving = tokio::time::timeout(3 * FAST.silence, link).await;
        assert!(
            still_serving.is_err(),
            "the link ended: {}",
            still_serving.unwrap().unwrap().reason
        );
    }
}
