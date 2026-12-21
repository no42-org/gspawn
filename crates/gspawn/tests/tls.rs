/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::sync::Arc;
use std::time::Duration;

use gspawn::agent::Agent;
use gspawn::config::{AgentConfig, BrokerUrl};
use gspawn::enroll::{EnrollError, enroll};
use gspawn::host::HostFacts;
use gspawn::link;
use gspawn::tls::Trust;
use gspawn_devbroker::testing::TestPki;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};

const WAIT: Duration = Duration::from_secs(5);

async fn tls_broker(pki: &TestPki) -> (DevBroker, BrokerUrl) {
    let broker = DevBroker::start(DevBrokerOptions {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: "t0ken".into(),
        tls: Some(gspawn_devbroker::TlsFiles {
            cert: pki.server.cert.clone(),
            key: pki.server.key.clone(),
        }),
    })
    .await
    .unwrap();
    let url = BrokerUrl::parse(
        &format!("https://localhost:{}", broker.addr().port()),
        false,
    )
    .unwrap();
    (broker, url)
}

#[tokio::test]
async fn enroll_and_link_work_over_tls_with_a_private_ca() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let (broker, url) = tls_broker(&pki).await;
    let trust = Trust::new(Some(&pki.ca_cert)).unwrap();

    let got = enroll(&url, "t0ken", &trust).await.unwrap();
    assert_eq!(got.agent_id, "agent-1");
    assert_eq!(url.agent().scheme(), "wss");

    let config = AgentConfig {
        broker: url,
        agent_id: got.agent_id,
        credential: got.credential,
        ca_cert: Some(pki.ca_cert.clone()),
        insecure: false,
        max_servers: None,
    };
    let mut events = broker.events();
    let link = tokio::spawn(async move {
        let agent = Arc::new(Agent::new(&config, HostFacts::detect()));
        link::run(&config, &trust, agent).await;
    });
    let hello = tokio::time::timeout(WAIT, async {
        loop {
            if let BrokerEvent::Connected { hello } = events.recv().await.unwrap() {
                return hello;
            }
        }
    })
    .await
    .expect("Connected event within 5 s");
    assert_eq!(hello.agent_id, "agent-1");
    link.abort();
}

#[tokio::test]
async fn an_untrusted_certificate_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let (_broker, url) = tls_broker(&pki).await;
    let err = enroll(&url, "t0ken", &Trust::new(None).unwrap())
        .await
        .unwrap_err();
    assert!(matches!(err, EnrollError::Unreachable(_)), "{err:?}");
    // The operator must see why: the certificate, not only "cannot reach broker".
    let shown = err.to_string();
    assert!(shown.contains("UnknownIssuer"), "{shown}");
    assert!(!shown.contains("t0ken"), "{shown}");
}

#[tokio::test]
async fn a_trusted_certificate_for_another_host_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::for_names(dir.path(), &["other.example"]);
    let (_broker, url) = tls_broker(&pki).await;
    let trust = Trust::new(Some(&pki.ca_cert)).unwrap();
    let err = enroll(&url, "t0ken", &trust).await.unwrap_err();
    assert!(matches!(err, EnrollError::Unreachable(_)), "{err:?}");
    assert!(err.to_string().contains("not valid for name"), "{err}");
}

#[tokio::test]
async fn the_link_never_connects_to_an_untrusted_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let (broker, url) = tls_broker(&pki).await;
    // Enroll with the CA, then run the link without it.
    let got = enroll(&url, "t0ken", &Trust::new(Some(&pki.ca_cert)).unwrap())
        .await
        .unwrap();
    let config = AgentConfig {
        broker: url,
        agent_id: got.agent_id,
        credential: got.credential,
        ca_cert: None,
        insecure: false,
        max_servers: None,
    };
    let mut events = broker.events();
    let link = tokio::spawn(async move {
        let trust = Trust::new(None).unwrap();
        let agent = Arc::new(Agent::new(&config, HostFacts::detect()));
        link::run(&config, &trust, agent).await;
    });
    let connected = tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(events.recv().await.unwrap(), BrokerEvent::Connected { .. }) {}
    })
    .await;
    assert!(
        connected.is_err(),
        "the link connected without trusting the CA"
    );
    assert!(!link.is_finished());
    link.abort();
}

#[test]
fn a_missing_ca_file_is_an_error_that_names_the_path() {
    let err = Trust::new(Some(std::path::Path::new("/no/such/ca.pem")))
        .err()
        .unwrap();
    assert!(err.to_string().contains("/no/such/ca.pem"), "{err}");
}

#[test]
fn a_ca_file_without_certificates_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ca.pem");
    std::fs::write(&path, "hello").unwrap();
    let err = Trust::new(Some(&path)).err().unwrap();
    assert!(err.to_string().contains(path.to_str().unwrap()), "{err}");
}

#[tokio::test]
async fn every_certificate_in_the_file_is_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let first = TestPki::write_to(dir.path());
    let other_dir = tempfile::tempdir().unwrap();
    let second = TestPki::write_to(other_dir.path());
    let both = dir.path().join("both.pem");
    let mut pem = std::fs::read_to_string(&first.ca_cert).unwrap();
    pem.push_str(&std::fs::read_to_string(&second.ca_cert).unwrap());
    std::fs::write(&both, pem).unwrap();

    // The broker uses the second CA, which comes last in the file.
    let (_broker, url) = tls_broker(&second).await;
    let trust = Trust::new(Some(&both)).unwrap();
    enroll(&url, "t0ken", &trust).await.unwrap();
}
