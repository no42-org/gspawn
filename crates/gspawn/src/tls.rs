/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The one place that decides which TLS certificates the agent accepts.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls::{ClientConfig, RootCertStore};
use tokio_tungstenite::Connector;

/// What the agent trusts: the system roots, plus one extra CA when given.
///
/// One value serves both HTTP and WebSocket, so the two never disagree.
/// An empty or partly unreadable system root store is not an error.
/// Does not rely on a process-wide default crypto provider.
pub struct Trust {
    config: Arc<ClientConfig>,
}

impl Trust {
    /// A private CA (`ca_cert`) is not supported yet, so `Some` is an error.
    pub fn new(ca_cert: Option<&Path>) -> Result<Trust, TlsError> {
        if ca_cert.is_some() {
            return Err(TlsError("a private CA is not supported yet".into()));
        }
        let mut roots = RootCertStore::empty();
        // Skip what fails to load or parse: one bad certificate must not stop enrollment.
        let loaded = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(loaded.certs);
        // ring's default_provider is deprecated for lacking post-quantum key exchange.
        // The broker link does not need it, and ring is the project's chosen provider.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| TlsError(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Trust {
            config: Arc::new(config),
        })
    }

    /// An HTTP client that trusts what this `Trust` trusts. Requests time out after 10 seconds.
    pub fn http_client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .use_preconfigured_tls((*self.config).clone())
            .timeout(Duration::from_secs(10))
            // A redirect would resend the POST body, which holds the token, to another place.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a client with preconfigured TLS builds")
    }

    /// A WebSocket connector that trusts what this `Trust` trusts.
    pub fn websocket_connector(&self) -> Connector {
        Connector::Rustls(self.config.clone())
    }
}

/// Why a `Trust` could not be built.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TlsError(String);
