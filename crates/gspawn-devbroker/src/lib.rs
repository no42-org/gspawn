/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Library behind the gspawn-devbroker binary.
//!
//! [`DevBroker`] plays the broker side of the gspawn protocol.
//! It is the reference implementation of that side and the driver for agent tests.

mod accept;
mod account_links;
pub mod console;
mod enroll;
mod session;
#[cfg(feature = "testing")]
pub mod testing;
mod uploads;

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gspawn_protocol::{
    AccountLinkRequest, Call, Event, Hello, Outcome, RegistryLogin, Reply, UploadUrl,
};
use tokio::sync::{broadcast, watch};

use accept::Acceptor;
use account_links::AccountLinks;
use enroll::Enrollment;
use session::Sessions;
use uploads::Uploads;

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
    /// Where received uploads are written. `None` answers 404 on the upload path.
    pub uploads: Option<PathBuf>,
    /// Sent in every welcome. Empty by default.
    pub registry_logins: Vec<RegistryLogin>,
    /// How long a person has to approve an account link.
    pub account_link_lifetime: Duration,
}

impl Default for DevBrokerOptions {
    /// Listens on a free port of 127.0.0.1 with token `t0ken`, no TLS, a 30 second timeout,
    /// no uploads, no registry logins and 10 minutes to approve an account link.
    fn default() -> Self {
        DevBrokerOptions {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            token: "t0ken".into(),
            tls: None,
            request_timeout: Duration::from_secs(30),
            uploads: None,
            registry_logins: vec![],
            account_link_lifetime: Duration::from_secs(600),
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
    /// A box asks to be linked to an account. `code` is what `approve_link` takes.
    AccountLinkRequested {
        code: String,
        request: AccountLinkRequest,
    },
    /// A box enrolled with the token, or its account link was approved.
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
    /// A PUT on a ticket was written to `path`.
    Uploaded {
        server: String,
        artifact: String,
        size_bytes: u64,
        sha256: String,
        path: PathBuf,
    },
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
    account_links: AccountLinks,
    sessions: Sessions,
    /// `None` without an uploads directory.
    uploads: Option<Uploads>,
}

/// Router state: the broker, and the signal that ends the run serving this router.
#[derive(Clone)]
struct App {
    shared: Arc<Shared>,
    stop: watch::Receiver<bool>,
    /// The broker's own URL, such as `http://127.0.0.1:8787`.
    base: String,
}

impl DevBroker {
    /// Binds `options.listen` and starts serving.
    /// With `tls: Some(..)` it serves HTTPS and WSS.
    /// A certificate or key file that is missing or holds no usable PEM
    /// gives an `InvalidInput` error naming the file.
    /// An uploads directory that is missing is created.
    pub async fn start(options: DevBrokerOptions) -> io::Result<DevBroker> {
        let events = broadcast::channel(EVENT_BACKLOG).0;
        let uploads = options
            .uploads
            .map(|dir| Uploads::open(dir, events.clone()))
            .transpose()?;
        let shared = Arc::new(Shared {
            enrollment: Enrollment::new(options.token, events.clone()),
            account_links: AccountLinks::new(options.account_link_lifetime, events.clone()),
            sessions: Sessions::new(
                events.clone(),
                options.request_timeout,
                options.registry_logins,
            ),
            uploads,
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

    /// A URL that takes a PUT for this artifact, or `None` without an uploads directory.
    /// Each call issues a new ticket. The broker writes what it receives into the uploads
    /// directory and reports it as [`BrokerEvent::Uploaded`].
    pub fn upload_url(&self, server: &str, artifact: &str) -> Option<UploadUrl> {
        let base = self.acceptor.base();
        Some(self.shared.uploads.as_ref()?.issue(&base, server, artifact))
    }

    /// Broker events in order. Each call returns a fresh receiver that sees later events only.
    pub fn events(&self) -> broadcast::Receiver<BrokerEvent> {
        self.shared.events.subscribe()
    }

    /// Links the box that shows `code` to `account`, as a person would on the broker's page.
    /// False when no open request has this code.
    /// `box_name` is the box's host name when left out.
    pub fn approve_link(&self, code: &str, account: &str, box_name: Option<&str>) -> bool {
        let Shared {
            account_links,
            enrollment,
            ..
        } = &*self.shared;
        account_links.approve(enrollment, code, account, box_name)
    }

    /// Refuses the box that shows `code`. False when no open request has this code.
    pub fn reject_link(&self, code: &str) -> bool {
        self.shared.account_links.reject(code)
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
