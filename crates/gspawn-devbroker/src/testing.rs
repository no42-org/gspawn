/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Throwaway certificates for tests of TLS, behind the `testing` feature.

use std::path::{Path, PathBuf};

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};

use crate::TlsFiles;

/// A private CA and a server certificate it signed, written as PEM files.
pub struct TestPki {
    /// The CA certificate. An agent trusts the server through this file.
    pub ca_cert: PathBuf,
    /// The server certificate and key.
    pub server: TlsFiles,
}

impl TestPki {
    /// Generates a fresh CA and a server certificate for `localhost` and `127.0.0.1`,
    /// and writes them into `dir`.
    /// Panics on failure, as it is meant for tests.
    pub fn write_to(dir: &Path) -> TestPki {
        TestPki::for_names(dir, &["localhost", "127.0.0.1"])
    }

    /// Like `write_to`, with a server certificate valid for `names` only.
    /// A name is a DNS name or an IP address.
    pub fn for_names(dir: &Path, names: &[&str]) -> TestPki {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(vec![]).unwrap();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "gspawn test CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);

        let server_key = KeyPair::generate().unwrap();
        let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let server_params = CertificateParams::new(names).unwrap();
        let server = server_params.signed_by(&server_key, &issuer).unwrap();

        let write = |name: &str, pem: String| {
            let path = dir.join(name);
            std::fs::write(&path, pem).unwrap();
            path
        };
        TestPki {
            ca_cert: write("ca.pem", ca.pem()),
            server: TlsFiles {
                cert: write("server.pem", server.pem()),
                key: write("server.key", server_key.serialize_pem()),
            },
        }
    }
}
