/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use gspawn::config::BrokerUrl;
use gspawn::enroll::{EnrollError, enroll};
use gspawn::tls::Trust;
use gspawn_devbroker::{DevBroker, DevBrokerOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn start() -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: "t0ken".into(),
        tls: None,
    })
    .await
    .unwrap()
}

fn http(addr: std::net::SocketAddr) -> BrokerUrl {
    BrokerUrl::parse(&format!("http://{addr}"), true).unwrap()
}

#[tokio::test]
async fn enroll_returns_what_the_broker_issued() {
    let broker = start().await;
    let trust = Trust::new(None).unwrap();
    let got = enroll(&http(broker.addr()), "t0ken", &trust).await.unwrap();
    assert_eq!(got.agent_id, "agent-1");
    assert_eq!(got.credential.len(), 32);
}

#[tokio::test]
async fn a_wrong_token_is_refused_and_the_error_hides_it() {
    let broker = start().await;
    let trust = Trust::new(None).unwrap();
    let err = enroll(&http(broker.addr()), "wrong-secret", &trust)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, EnrollError::Refused(m) if m == "invalid token"),
        "{err:?}"
    );
    assert!(!err.to_string().contains("wrong-secret"));
    assert!(!format!("{err:?}").contains("wrong-secret"));
}

#[tokio::test]
async fn an_unreachable_broker_is_unreachable() {
    // Bind, note the port, then drop the listener so nothing answers there.
    let addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let trust = Trust::new(None).unwrap();
    let err = enroll(&http(addr), "t0ken", &trust).await.unwrap_err();
    assert!(matches!(err, EnrollError::Unreachable(_)), "{err:?}");
}

/// A server that reads one request and writes `answer` back, byte for byte.
async fn answering(answer: Vec<u8>) -> BrokerUrl {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        // Read the request first so the client sees a clean response.
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf).await;
        // The client may hang up before it has read everything.
        let _ = s.write_all(&answer).await;
    });
    http(addr)
}

fn json_answer(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

async fn enroll_error(answer: Vec<u8>) -> EnrollError {
    let trust = Trust::new(None).unwrap();
    enroll(&answering(answer).await, "t0ken", &trust)
        .await
        .unwrap_err()
}

#[tokio::test]
async fn a_non_json_answer_is_a_bad_response() {
    let err = enroll_error(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi".to_vec()).await;
    assert!(matches!(err, EnrollError::BadResponse(_)), "{err:?}");
}

#[tokio::test]
async fn an_agent_id_or_credential_the_agent_cannot_use_is_a_bad_response() {
    for body in [
        r#"{"agent_id":"","credential":"s3cret"}"#,
        r#"{"agent_id":"agent 1","credential":"s3cret"}"#,
        r#"{"agent_id":"agent\u001b[2J","credential":"s3cret"}"#,
        r#"{"agent_id":"agent-1","credential":""}"#,
        r#"{"agent_id":"agent-1","credential":"s3cret\r\nx-evil: 1"}"#,
        r#"{"agent_id":"agent-1","credential":"s3cret with space"}"#,
    ] {
        let err = enroll_error(json_answer("200 OK", body)).await;
        assert!(
            matches!(err, EnrollError::BadResponse(_)),
            "{body}: {err:?}"
        );
        assert!(!format!("{err} {err:?}").contains("s3cret"), "{err:?}");
    }
}

#[tokio::test]
async fn a_refusal_is_shown_without_control_characters_and_cut_short() {
    let body = format!(r#"{{"error":"no\u001b[2J\r\n{}"}}"#, "x".repeat(5000));
    let err = enroll_error(json_answer("403 Forbidden", &body)).await;
    let EnrollError::Refused(message) = &err else {
        panic!("{err:?}");
    };
    assert!(message.starts_with("no"), "{message}");
    assert!(!message.chars().any(char::is_control), "{message:?}");
    assert!(message.chars().count() < 300, "{}", message.len());
}

#[tokio::test]
async fn an_oversized_answer_is_a_bad_response() {
    let body = format!(
        r#"{{"agent_id":"agent-1","credential":"{}"}}"#,
        "x".repeat(1 << 20)
    );
    let err = enroll_error(json_answer("200 OK", &body)).await;
    assert!(matches!(err, EnrollError::BadResponse(_)), "{err:?}");
    assert!(err.to_string().contains("larger"), "{err}");
}

#[tokio::test]
async fn a_redirect_is_refused_and_never_followed() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_addr = first.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = first.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf).await;
        let answer = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{target_addr}/enroll\r\ncontent-length: 0\r\n\r\n"
        );
        s.write_all(answer.as_bytes()).await.unwrap();
    });
    let trust = Trust::new(None).unwrap();
    let err = enroll(&http(first_addr), "t0ken", &trust)
        .await
        .unwrap_err();
    assert!(matches!(err, EnrollError::Refused(_)), "{err:?}");
    let accepted =
        tokio::time::timeout(std::time::Duration::from_millis(300), target.accept()).await;
    assert!(accepted.is_err(), "the redirect target was contacted");
}
