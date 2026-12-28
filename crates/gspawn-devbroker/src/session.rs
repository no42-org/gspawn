/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The agent connections: handshake, message loop and the requests waiting for replies.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, header::AUTHORIZATION};
use axum::response::Response;
use gspawn_protocol::{
    AgentMessage, BrokerMessage, Call, CloseReason, Hello, Outcome, PROTOCOL_VERSION,
    RegistryLogin, Reply, Request, Welcome,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::{App, BrokerEvent, RequestError, Shared};

/// What a connection task is told to do.
enum Out {
    Text(String),
    /// End the connection at once, with no close frame.
    Drop,
}

/// The connected agents and the requests waiting on them.
pub(crate) struct Sessions {
    events: broadcast::Sender<BrokerEvent>,
    request_timeout: Duration,
    /// Sent in every welcome.
    registry_logins: Vec<RegistryLogin>,
    state: Mutex<Book>,
}

#[derive(Default)]
struct Book {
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

impl Sessions {
    pub(crate) fn new(
        events: broadcast::Sender<BrokerEvent>,
        request_timeout: Duration,
        registry_logins: Vec<RegistryLogin>,
    ) -> Sessions {
        Sessions {
            events,
            request_timeout,
            registry_logins,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, Book> {
        self.state.lock().unwrap()
    }

    /// Publishes `event`. A caller that reports a change of the state calls it under the state
    /// lock, so those events keep the order of the changes. Frames from an agent are published
    /// as they are read.
    pub(crate) fn emit(&self, event: BrokerEvent) {
        let _ = self.events.send(event);
    }

    /// The agents connected and welcomed right now, sorted.
    pub(crate) fn agents(&self) -> Vec<String> {
        let mut agents: Vec<_> = self.state().conns.keys().cloned().collect();
        agents.sort();
        agents
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.state().conns.is_empty()
    }

    /// Sends a request and waits for the reply with the same ID.
    /// Fails with `Disconnected` if the agent's connection ends first
    /// and with `Timeout` after the request timeout.
    pub(crate) async fn request(
        &self,
        agent_id: &str,
        call: Call,
    ) -> Result<Outcome, RequestError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let id = {
            let mut state = self.state();
            let conn = state
                .conns
                .get(agent_id)
                .ok_or(RequestError::NotConnected)?;
            let (conn_id, tx) = (conn.id, conn.tx.clone());
            state.next_request += 1;
            let id = state.next_request;
            let text = serde_json::to_string(&BrokerMessage::Request(Request { id, call }))
                .expect("broker messages serialise");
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
        let result = tokio::time::timeout(self.request_timeout, reply_rx).await;
        match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err(RequestError::Disconnected),
            Err(_) => {
                self.state().pending.remove(&id);
                Err(RequestError::Timeout)
            }
        }
    }

    /// Sends raw text to an agent, for testing how it takes bad input.
    pub(crate) fn send_raw(&self, agent_id: &str, text: &str) -> Result<(), RequestError> {
        self.state()
            .conns
            .get(agent_id)
            .and_then(|conn| conn.tx.send(Out::Text(text.into())).ok())
            .ok_or(RequestError::NotConnected)
    }

    /// Drops the agent's connection without a close frame.
    pub(crate) fn disconnect(&self, agent_id: &str) {
        if let Some(conn) = self.state().conns.get(agent_id) {
            let _ = conn.tx.send(Out::Drop);
        }
    }

    fn fail_pending(state: &mut Book, agent_id: &str, conn_id: u64) {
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

    /// Handles one text frame from a connected agent.
    /// A frame that is not a usable message is published as `Dropped` without its text,
    /// so nothing an agent sends can reach a log or the prompt through the reason.
    fn take_frame(&self, agent_id: &str, text: &str) {
        let dropped = |why: &str| {
            self.emit(BrokerEvent::Dropped {
                agent_id: agent_id.into(),
                why: why.into(),
            });
        };
        match serde_json::from_str::<AgentMessage>(text) {
            Ok(AgentMessage::Reply(reply)) => self.deliver(agent_id, reply),
            Ok(AgentMessage::Event(event)) => self.emit(BrokerEvent::Agent {
                agent_id: agent_id.into(),
                event,
            }),
            Ok(AgentMessage::Hello(_)) => dropped("a hello after the handshake"),
            Err(_) => dropped("a frame that is not a known message"),
        }
    }

    fn deliver(&self, agent_id: &str, reply: Reply) {
        let mut state = self.state();
        if state
            .pending
            .get(&reply.id)
            .is_some_and(|p| p.agent_id == agent_id)
        {
            let pending = state.pending.remove(&reply.id).expect("checked above");
            let _ = pending.reply.send(Ok(reply.outcome.clone()));
        }
        self.emit(BrokerEvent::Reply {
            agent_id: agent_id.into(),
            reply,
        });
    }
}

/// The `GET /agent` handler.
pub(crate) async fn connect(
    State(app): State<App>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let App { shared, stop, .. } = app;
    let agent = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|credential| {
            let id = shared.enrollment.agent_for(credential)?;
            Some(Agent {
                id,
                credential: credential.into(),
            })
        });
    upgrade.on_upgrade(move |socket| run_connection(shared, stop, socket, agent))
}

/// Who a connection claims to be: a credential the broker issued, and the agent it is for.
struct Agent {
    id: String,
    credential: String,
}

/// Runs one agent connection from handshake to end, then cleans up after it.
async fn run_connection(
    shared: Arc<Shared>,
    mut stop: watch::Receiver<bool>,
    mut socket: WebSocket,
    agent: Option<Agent>,
) {
    let Some(agent) = agent else {
        reject(&shared.sessions, &mut socket, CloseReason::Unauthorized).await;
        return;
    };
    let sessions = &shared.sessions;
    let mut conn_id = None;
    // Biased, so a stopped run never registers a new agent.
    tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => {}
        _ = converse(&shared, &mut socket, &agent, &mut conn_id) => {}
    }
    let Some(conn_id) = conn_id else { return };
    let agent_id = agent.id;
    let mut state = sessions.state();
    Sessions::fail_pending(&mut state, &agent_id, conn_id);
    if state
        .conns
        .get(&agent_id)
        .is_some_and(|conn| conn.id == conn_id)
    {
        state.conns.remove(&agent_id);
        sessions.emit(BrokerEvent::Disconnected { agent_id });
    }
}

/// Closes the socket with `reason` and publishes `Rejected`.
async fn reject(sessions: &Sessions, socket: &mut WebSocket, reason: CloseReason) {
    sessions.emit(BrokerEvent::Rejected {
        why: reason.as_str().into(),
    });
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
    agent: &Agent,
    conn_id: &mut Option<u64>,
) {
    let sessions = &shared.sessions;
    let agent_id = agent.id.as_str();
    let Some(hello) = accept_hello(sessions, socket, agent_id).await else {
        return;
    };
    // The link ends first, so no late poll adds a credential after the others are dropped.
    shared.account_links.agent_connected(agent_id);
    shared.enrollment.settle(agent_id, &agent.credential);
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut state = sessions.state();
        state.next_conn += 1;
        let id = state.next_conn;
        if let Some(old) = state.conns.insert(agent_id.into(), Conn { id, tx }) {
            let _ = old.tx.send(Out::Drop);
            Sessions::fail_pending(&mut state, agent_id, old.id);
        }
        *conn_id = Some(id);
        sessions.emit(BrokerEvent::Connected { hello });
    }
    let welcome = BrokerMessage::Welcome(Welcome {
        protocol: Some(PROTOCOL_VERSION),
        registry_logins: sessions.registry_logins.clone(),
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
                    sessions.take_frame(agent_id, &text);
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Reads and checks the hello.
/// Closes the socket with the matching code and returns None when the agent is not acceptable.
async fn accept_hello(
    sessions: &Sessions,
    socket: &mut WebSocket,
    agent_id: &str,
) -> Option<Hello> {
    let first = loop {
        match socket.recv().await? {
            Ok(Message::Text(text)) => break text,
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            _ => return None,
        }
    };
    let Ok(AgentMessage::Hello(hello)) = serde_json::from_str(&first) else {
        reject(sessions, socket, CloseReason::ProtocolMismatch).await;
        return None;
    };
    if !PROTOCOL_VERSION.is_compatible_with(hello.protocol) {
        reject(sessions, socket, CloseReason::ProtocolMismatch).await;
        return None;
    }
    if hello.agent_id != agent_id {
        reject(sessions, socket, CloseReason::Unauthorized).await;
        return None;
    }
    Some(hello)
}
