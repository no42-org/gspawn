/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use gspawn_protocol::PROTOCOL_VERSION;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

#[allow(dead_code)]
mod common;

/// Kills the child when dropped, so a failed assertion leaves no process behind.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn exits_0_on(signal: &str) {
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_gspawn-devbroker"))
            .args(["--token", "t0ken", "--listen", "127.0.0.1:0"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // Holds stdin open and idle, as a terminal does.
    let _stdin = child.0.stdin.take();
    let mut line = String::new();
    BufReader::new(child.0.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with("listening on"), "{line}");

    Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(child.0.id().to_string())
        .status()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return;
        }
        assert!(Instant::now() < deadline, "still running after {signal}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sigint_stops_the_broker_while_stdin_is_idle() {
    exits_0_on("INT");
}

#[test]
fn sigterm_stops_the_broker_while_stdin_is_idle() {
    exits_0_on("TERM");
}

#[test]
fn the_login_flag_needs_both_variables() {
    let out = Command::new(env!("CARGO_BIN_EXE_gspawn-devbroker"))
        .args(["--token", "t0ken", "--listen", "127.0.0.1:0"])
        .args(["--registry-login", "registry.test"])
        .env("GSPAWN_REGISTRY_USER", "robot")
        .env_remove("GSPAWN_REGISTRY_PASSWORD")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "gspawn-devbroker: --registry-login needs GSPAWN_REGISTRY_USER and GSPAWN_REGISTRY_PASSWORD\n"
    );
}

#[tokio::test]
async fn the_password_is_never_printed() {
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_gspawn-devbroker"))
            .args(["--token", "t0ken", "--listen", "127.0.0.1:0"])
            .args(["--registry-login", "registry.test"])
            .env("GSPAWN_REGISTRY_USER", "robot")
            .env("GSPAWN_REGISTRY_PASSWORD", "marker-password")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let _stdin = child.0.stdin.take();
    let mut stderr = BufReader::new(child.0.stderr.take().unwrap());
    let mut listening = String::new();
    stderr.read_line(&mut listening).unwrap();
    let addr: SocketAddr = listening
        .strip_prefix("listening on ")
        .and_then(|rest| rest.split(',').next())
        .and_then(|addr| addr.parse().ok())
        .unwrap_or_else(|| panic!("{listening}"));

    // An agent enrolls and says hello. The welcome is where the broker uses the password.
    let enrolled: Value = common::client()
        .post(format!("http://{addr}/enroll"))
        .json(&json!({ "token": "t0ken" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut socket = common::connect(addr, enrolled["credential"].as_str()).await;
    let agent_id = enrolled["agent_id"].as_str().unwrap();
    socket
        .send(common::hello(agent_id, PROTOCOL_VERSION))
        .await
        .unwrap();
    let Some(Ok(Message::Text(welcome))) = socket.next().await else {
        panic!("no welcome");
    };
    assert!(welcome.contains("marker-password"), "{welcome}");

    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let mut out = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    let mut err = String::new();
    stderr.read_to_string(&mut err).unwrap();
    assert!(!out.contains("marker-password"), "{out}");
    assert!(!err.contains("marker-password"), "{err}");
}
