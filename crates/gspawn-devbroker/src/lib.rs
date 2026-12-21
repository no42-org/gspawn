/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Library behind the gspawn-devbroker binary.
//!
//! [`DevBroker`] plays the broker side of the gspawn protocol.
//! It is the reference implementation of that side and the driver for agent tests.

mod accept;
pub mod console;
mod enroll;
mod session;
#[cfg(feature = "testing")]
pub mod testing;

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gspawn_protocol::{Call, Event, Hello, Outcome, Reply};
use tokio::sync::{broadcast, watch};

use accept::Acceptor;
use enroll::Enrollment;
use session::Sessions;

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
    /// How long [`DevBroker::request`] waits for a reply.
    pub request_timeout: Duration,
}

impl Default for DevBrokerOptions {
    /// Listens on a free port of 127.0.0.1 with token `t0ken`, no TLS and a 30 second timeout.
    fn default() -> Self {
        DevBrokerOptions {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            token: "t0ken".into(),
            tls: None,
            request_timeout: Duration::from_secs(30),
        }
    }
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
    /// An agent sent an event.
    Agent { agent_id: String, event: Event },
    /// A connection was refused before or at the hello.
    /// `why` is a `CloseReason` string or an HTTP status.
    Rejected { why: String },
    /// A frame from an agent could not be used. `why` never repeats the frame.
    Dropped { agent_id: String, why: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error("agent is not connected")]
    NotConnected,
    #[error("agent disconnected before it replied")]
    Disconnected,
    #[error("no reply in time")]
    Timeout,
}

/// A broker for tests and manual use. Dropping it shuts it down.
pub struct DevBroker {
    shared: Arc<Shared>,
    acceptor: Acceptor,
}

/// What every connection and handler reaches.
struct Shared {
    events: broadcast::Sender<BrokerEvent>,
    enrollment: Enrollment,
    sessions: Sessions,
}

/// Router state: the broker, and the signal that ends the run serving this router.
#[derive(Clone)]
struct App {
    shared: Arc<Shared>,
    stop: watch::Receiver<bool>,
}

impl DevBroker {
    /// Binds `options.listen` and starts serving.
    /// With `tls: Some(..)` it serves HTTPS and WSS.
    /// A certificate or key file that is missing or holds no usable PEM
    /// gives an `InvalidInput` error naming the file.
    pub async fn start(options: DevBrokerOptions) -> io::Result<DevBroker> {
        let events = broadcast::channel(EVENT_BACKLOG).0;
        let shared = Arc::new(Shared {
            enrollment: Enrollment::new(options.token, events.clone()),
            sessions: Sessions::new(events.clone(), options.request_timeout),
            events,
        });
        let acceptor =
            Acceptor::start(options.listen, options.tls.as_ref(), shared.clone()).await?;
        Ok(DevBroker { shared, acceptor })
    }

    /// The address the broker listens on, with the real port when port 0 was asked for.
    pub fn addr(&self) -> SocketAddr {
        self.acceptor.addr()
    }

    /// Broker events in order. Each call returns a fresh receiver that sees later events only.
    pub fn events(&self) -> broadcast::Receiver<BrokerEvent> {
        self.shared.events.subscribe()
    }

    /// The agents connected and welcomed right now.
    pub fn agents(&self) -> Vec<String> {
        self.shared.sessions.agents()
    }

    /// Sends one request and waits for its reply.
    /// Fails with `Disconnected` if the agent's connection ends first
    /// and with `Timeout` after `DevBrokerOptions::request_timeout`.
    pub async fn request(&self, agent_id: &str, call: Call) -> Result<Outcome, RequestError> {
        self.shared.sessions.request(agent_id, call).await
    }

    /// Sends raw text to an agent, for testing how it takes bad input.
    pub async fn send_raw(&self, agent_id: &str, text: &str) -> Result<(), RequestError> {
        self.shared.sessions.send_raw(agent_id, text)
    }

    /// Drops the agent's connection without a close frame.
    pub fn disconnect(&self, agent_id: &str) {
        self.shared.sessions.disconnect(agent_id);
    }

    /// Stops accepting connections, drops every open connection, HTTP and agent alike,
    /// and frees the port.
    /// When it returns, nothing is served until `resume`, which binds the same port again.
    pub async fn pause(&self) {
        self.acceptor.pause().await;
    }

    /// Binds the address `start` reported and serves again.
    /// Issued credentials stay valid. Does nothing when the broker is not paused.
    pub async fn resume(&self) -> io::Result<()> {
        self.acceptor.resume().await
    }
}
