/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Test client pieces shared by the integration tests.

use std::net::SocketAddr;

use gspawn_protocol::{AgentMessage, Hello, ProtocolVersion};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// reqwest is built without a TLS provider. Installing one twice is harmless.
pub fn client() -> reqwest::Client {
    // ring's default_provider is deprecated for lacking post-quantum groups, which plain HTTP tests do not need.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::new()
}

pub async fn connect(addr: SocketAddr, credential: Option<&str>) -> Socket {
    let mut request = format!("ws://{addr}/agent").into_client_request().unwrap();
    if let Some(credential) = credential {
        request.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {credential}")).unwrap(),
        );
    }
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

pub fn hello(agent_id: &str, protocol: ProtocolVersion) -> Message {
    let hello = AgentMessage::Hello(Hello {
        protocol,
        agent_id: agent_id.into(),
        agent_version: "0.1.0".into(),
        arch: "x86_64".into(),
        cores: 2,
        memory_bytes: 1 << 30,
        max_servers: 1,
        packages: vec![],
        servers: vec![],
    });
    Message::text(serde_json::to_string(&hello).unwrap())
}
