/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::net::SocketAddr;
use std::time::Duration;

use gspawn::account_link::{AccountLinkError, Invitation, Linked, link_account};
use gspawn::config::BrokerUrl;
use gspawn::enroll::EnrollError;
use gspawn::host::HostFacts;
use gspawn::tls::Trust;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

fn http(addr: SocketAddr) -> BrokerUrl {
    BrokerUrl::parse(&format!("http://{addr}"), true).unwrap()
}

/// Links in the background. The receiver gets what the owner is shown.
fn linking(
    addr: SocketAddr,
) -> (
    JoinHandle<Result<Linked, AccountLinkError>>,
    oneshot::Receiver<Invitation>,
) {
    let (shown, invitation) = oneshot::channel();
    let task = tokio::spawn(async move {
        let trust = Trust::new(None).unwrap();
        link_account(&http(addr), &HostFacts::detect(), &trust, |invitation| {
            let _ = shown.send(invitation.clone());
        })
        .await
    });
    (task, invitation)
}

async fn start() -> DevBroker {
    DevBroker::start(DevBrokerOptions::default()).await.unwrap()
}

/// What the scripted broker does with one request.
enum Answer {
    Send(&'static str, String),
    HangUp,
}
use Answer::{HangUp, Send};

const APPROVED: &str = r#"{"state":"approved","account":"ronny","box_name":"box-1",
    "enrollment":{"agent_id":"agent-1","credential":"s3cret-credential"}}"#;

fn ok(body: &str) -> Answer {
    Send("200 OK", body.into())
}

fn offer(url: &str, expires_in_secs: u32, poll_interval_secs: u32) -> Answer {
    ok(&format!(
        r#"{{"url":"{url}","code":"BCDF-GHJK","poll_secret":"s3cret-poll",
            "expires_in_secs":{expires_in_secs},"poll_interval_secs":{poll_interval_secs}}}"#
    ))
}

/// A broker that gives the scripted answers in order, one per connection.
/// Then it refuses connections.
async fn scripted(answers: impl FnOnce(SocketAddr) -> Vec<Answer>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let answers = answers(addr);
    tokio::spawn(async move {
        for answer in answers {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            // Every body is one JSON object.
            while !request.ends_with(b"}") {
                assert_ne!(s.read_buf(&mut request).await.unwrap(), 0);
            }
            if let Send(status, body) = answer {
                let answer = format!(
                    "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(answer.as_bytes()).await.unwrap();
            }
        }
    });
    addr
}

fn page(addr: SocketAddr) -> String {
    format!("http://{addr}/link/BCDF-GHJK")
}

async fn outcome(addr: SocketAddr) -> Result<Linked, AccountLinkError> {
    linking(addr).0.await.unwrap()
}

async fn error(addr: SocketAddr) -> AccountLinkError {
    outcome(addr).await.expect_err("the link fails")
}

#[tokio::test]
async fn an_approved_link_returns_the_enrollment_and_the_names() {
    let broker = start().await;
    let mut events = broker.events();
    let (task, invitation) = linking(broker.addr());
    let invitation = invitation.await.unwrap();
    let BrokerEvent::AccountLinkRequested { code, request } = events.recv().await.unwrap() else {
        panic!("expected a link request");
    };
    assert_eq!(invitation.code, code);
    assert_eq!(
        invitation.url,
        format!("http://{}/link/{code}", broker.addr())
    );
    assert_eq!(request.hostname, HostFacts::detect().hostname);
    assert_eq!(request.agent_version, env!("CARGO_PKG_VERSION"));

    assert!(broker.approve_link(&code, "ronny", Some("box-1")));
    let linked = task.await.unwrap().unwrap();
    assert_eq!(
        (linked.account.as_str(), linked.box_name.as_str()),
        ("ronny", "box-1")
    );
    assert_eq!(linked.enrollment.agent_id, "agent-1");
    assert_eq!(linked.enrollment.credential.len(), 32);
}

#[tokio::test]
async fn the_dev_broker_can_be_reached_by_a_name() {
    let broker = start().await;
    let named = format!("http://localhost:{}", broker.addr().port());
    let url = BrokerUrl::parse(&named, true).unwrap();
    let mut shown = None;
    let err = link_account(
        &url,
        &HostFacts::detect(),
        &Trust::new(None).unwrap(),
        |invitation| {
            assert!(broker.reject_link(&invitation.code));
            shown = Some(invitation.url.clone());
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AccountLinkError::Rejected), "{err:?}");
    assert!(shown.unwrap().starts_with(&format!("{named}/link/")));
}

#[tokio::test]
async fn a_rejected_link_is_an_error() {
    let broker = start().await;
    let (task, invitation) = linking(broker.addr());
    assert!(broker.reject_link(&invitation.await.unwrap().code));
    let err = task.await.unwrap().unwrap_err();
    assert!(matches!(err, AccountLinkError::Rejected), "{err:?}");
}

#[tokio::test]
async fn an_expired_link_is_an_error() {
    let broker = DevBroker::start(DevBrokerOptions {
        account_link_lifetime: Duration::from_secs(1),
        ..Default::default()
    })
    .await
    .unwrap();
    let err = error(broker.addr()).await;
    assert!(
        matches!(err, AccountLinkError::Expired { last_failure: None }),
        "{err:?}"
    );
    assert_eq!(err.to_string(), "the link expired, run gspawn up again");
}

#[tokio::test]
async fn an_expiry_names_the_failure_of_the_last_poll() {
    let addr = scripted(|addr| vec![offer(&page(addr), 1, 1)]).await;
    let (task, invitation) = linking(addr);
    invitation.await.unwrap();
    // Every poll from here on fails, so the clock may jump over the waiting.
    tokio::time::pause();
    let err = task.await.unwrap().unwrap_err().to_string();
    assert!(
        err.starts_with("the link expired, run gspawn up again; the last poll failed: "),
        "{err}"
    );
}

#[tokio::test]
async fn a_broker_without_links_is_named() {
    let addr = scripted(|_| vec![Send("404 Not Found", String::new())]).await;
    let err = error(addr).await;
    assert!(matches!(err, AccountLinkError::NotOffered), "{err:?}");
    assert!(err.to_string().contains("GSPAWN_TOKEN"), "{err}");
}

#[tokio::test]
async fn another_failure_of_the_first_call_ends_the_link() {
    let addr = scripted(|_| {
        vec![Send(
            "429 Too Many Requests",
            r#"{"error":"slow down"}"#.into(),
        )]
    })
    .await;
    let err = error(addr).await;
    assert!(
        matches!(&err, AccountLinkError::Enroll(EnrollError::Refused(m)) if m == "slow down"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_link_to_another_site_is_never_shown() {
    for url in [
        "https://evil.example/link/BCDF-GHJK",
        "http://127.0.0.1:1/link/BCDF-GHJK",
        "not a url",
    ] {
        let addr = scripted(|_| vec![offer(url, 60, 1)]).await;
        let (task, invitation) = linking(addr);
        let err = task.await.unwrap().unwrap_err();
        assert!(
            matches!(err, AccountLinkError::ForeignUrl { .. }),
            "{url}: {err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!("the broker sent a link to another site, expected one at http://{addr}")
        );
        assert!(invitation.await.is_err(), "{url} was shown");
    }
}

#[tokio::test]
async fn a_broker_restart_does_not_end_the_wait() {
    let broker = start().await;
    let (task, invitation) = linking(broker.addr());
    let code = invitation.await.unwrap().code;
    broker.pause().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!task.is_finished());
    broker.resume().await.unwrap();
    assert!(broker.approve_link(&code, "ronny", None));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn errors_and_a_lost_answer_while_waiting_are_tried_again() {
    let addr = scripted(|addr| {
        vec![
            offer(&page(addr), 60, 0),
            Send("404 Not Found", String::new()),
            Send("502 Bad Gateway", "<html>down {}".into()),
            ok("<html>a proxy's own page</html>"),
            HangUp,
            ok(APPROVED),
        ]
    })
    .await;
    let linked = outcome(addr).await.unwrap();
    assert_eq!(linked.enrollment.agent_id, "agent-1");
}

#[tokio::test]
async fn an_approval_in_the_last_seconds_counts() {
    // The interval is longer than the lifetime, so the only poll is the one at the end.
    let addr = scripted(|addr| vec![offer(&page(addr), 1, 60), ok(APPROVED)]).await;
    outcome(addr).await.unwrap();
}

#[tokio::test]
async fn an_approval_after_the_last_regular_poll_reaches_the_agent() {
    let broker = DevBroker::start(DevBrokerOptions {
        account_link_lifetime: Duration::from_secs(3),
        ..Default::default()
    })
    .await
    .unwrap();
    let (task, invitation) = linking(broker.addr());
    let code = invitation.await.unwrap().code;
    // The broker's clock started before the agent's, so the agent's last poll comes after the
    // time to decide is over.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(broker.approve_link(&code, "ronny", None));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_failed_last_poll_is_tried_again() {
    let addr = scripted(|addr| {
        vec![
            offer(&page(addr), 1, 60),
            Send("502 Bad Gateway", String::new()),
            HangUp,
            ok(APPROVED),
        ]
    })
    .await;
    outcome(addr).await.unwrap();
}

#[tokio::test]
async fn names_from_the_broker_are_printable() {
    let answer = APPROVED
        .replace("ronny", r"a\u001b[2J")
        .replace("box-1", r"b\r\n");
    let addr = scripted(|addr| vec![offer(&page(addr), 60, 1), ok(&answer)]).await;
    let linked = outcome(addr).await.unwrap();
    for name in [&linked.account, &linked.box_name] {
        assert!(!name.chars().any(char::is_control), "{name:?}");
    }
}

#[tokio::test]
async fn no_error_shows_a_secret() {
    let unusable = APPROVED.replace("agent-1", "");
    let endings = [
        ok(r#"{"state":"rejected"}"#),
        ok(r#"{"state":"expired"}"#),
        ok(&unusable),
    ];
    for ending in endings {
        let addr = scripted(|addr| vec![offer(&page(addr), 60, 1), ending]).await;
        let err = error(addr).await;
        assert!(!format!("{err} {err:?}").contains("s3cret"), "{err:?}");
    }
}
