/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command as Process;
use std::time::Duration;

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use gspawn::config::AgentConfig;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions};

const WAIT: Duration = Duration::from_secs(10);

fn gspawn() -> Command {
    let mut cmd = Command::cargo_bin("gspawn").unwrap();
    cmd.env_remove("GSPAWN_TOKEN").timeout(WAIT);
    cmd
}

async fn start() -> DevBroker {
    DevBroker::start(DevBrokerOptions {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: "t0ken".into(),
        tls: None,
    })
    .await
    .unwrap()
}

fn stdout(out: &Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn stderr(out: &Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

fn up(broker: &DevBroker, token: &str, config: &Path) -> Command {
    let mut cmd = gspawn();
    cmd.args(["up", "--broker", &format!("http://{}", broker.addr())])
        .args(["--insecure", "--token", token, "--config"])
        .arg(config);
    cmd
}

#[test]
fn run_without_a_config_exits_2_and_says_how_to_fix_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    let out = gspawn()
        .args(["run", "--config"])
        .arg(&path)
        .assert()
        .code(2);
    let stderr = stderr(&out);
    assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("gspawn up"), "{stderr}");
}

#[test]
fn run_with_a_corrupt_config_exits_2_and_names_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    std::fs::write(&path, "not = [toml").unwrap();
    let out = gspawn()
        .args(["run", "--config"])
        .arg(&path)
        .assert()
        .code(2);
    let stderr = stderr(&out);
    assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn up_writes_a_config_that_load_accepts() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let out = up(&broker, "t0ken", &path).assert().success();
    assert!(
        stdout(&out).contains("enrolled as agent-1"),
        "{}",
        stdout(&out)
    );
    AgentConfig::load(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test(flavor = "multi_thread")]
async fn up_reads_the_token_from_the_environment() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    gspawn()
        .env("GSPAWN_TOKEN", "t0ken")
        .args(["up", "--broker", &format!("http://{}", broker.addr())])
        .args(["--insecure", "--config"])
        .arg(&path)
        .assert()
        .success();
    AgentConfig::load(&path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn up_with_a_wrong_token_writes_nothing() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let out = up(&broker, "wr0ng", &path).assert().failure();
    let stderr = stderr(&out);
    assert!(stderr.contains("invalid token"), "{stderr}");
    assert!(!stderr.contains("wr0ng"), "{stderr}");
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn up_refuses_to_replace_an_existing_config() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    up(&broker, "t0ken", &path).assert().success();
    let before = std::fs::read(&path).unwrap();
    let out = up(&broker, "t0ken", &path).assert().failure();
    let stderr = stderr(&out);
    assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(broker.agents().len(), 0);
}

#[test]
fn up_refuses_plain_http_without_insecure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let out = gspawn()
        .args([
            "up",
            "--broker",
            "http://127.0.0.1:1",
            "--token",
            "t0ken",
            "--config",
        ])
        .arg(&path)
        .assert()
        .failure();
    assert!(stderr(&out).contains("insecure"), "{}", stderr(&out));
    assert!(!path.exists());
}

#[test]
fn max_servers_zero_is_rejected() {
    gspawn()
        .args(["up", "--broker", "https://b.example", "--token", "t0ken"])
        .args(["--max-servers", "0"])
        .assert()
        .failure()
        .code(2);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_connects_and_ends_with_status_0_on_sigterm() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    up(&broker, "t0ken", &path).assert().success();
    let mut events = broker.events();
    let mut child = Process::new(assert_cmd::cargo::cargo_bin("gspawn"))
        .args(["run", "--config"])
        .arg(&path)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(WAIT, async {
        while !matches!(events.recv().await.unwrap(), BrokerEvent::Connected { .. }) {}
    })
    .await
    .expect("the agent connects");
    Process::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let status = tokio::task::spawn_blocking(move || child.wait().unwrap())
        .await
        .unwrap();
    assert!(status.success(), "{status}");
}
