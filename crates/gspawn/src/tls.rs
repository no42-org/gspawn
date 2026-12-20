/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The one place that decides which TLS certificates the agent accepts.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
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
    /// `ca_cert` is a PEM file with one or more CA certificates.
    /// All of them are trusted in addition to the system roots.
    /// A file that is unreadable or holds no certificate is an error that names the path.
    pub fn new(ca_cert: Option<&Path>) -> Result<Trust, TlsError> {
        let mut roots = RootCertStore::empty();
        // Skip what fails to load or parse: one bad certificate must not stop enrollment.
        let loaded = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(loaded.certs);
        if let Some(path) = ca_cert {
            add_pem_file(&mut roots, path)?;
        }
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

fn add_pem_file(roots: &mut RootCertStore, path: &Path) -> Result<(), TlsError> {
    let fail = |why: String| TlsError(format!("{}: {why}", path.display()));
    let mut added = 0;
    for cert in CertificateDer::pem_file_iter(path).map_err(|e| fail(e.to_string()))? {
        let cert = cert.map_err(|e| fail(e.to_string()))?;
        roots.add(cert).map_err(|e| fail(e.to_string()))?;
        added += 1;
    }
    if added == 0 {
        return Err(fail("no certificate found".into()));
    }
    Ok(())
}

/// Why a `Trust` could not be built.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TlsError(String);
