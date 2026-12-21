/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command as Process, ExitStatus, Stdio};
use std::time::Duration;

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use gspawn::config::AgentConfig;
use gspawn_devbroker::testing::TestPki;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions, TlsFiles};
use tokio::sync::broadcast::Receiver;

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

/// True when the broker has issued no credential since `events` was subscribed.
fn nothing_enrolled(events: &mut Receiver<BrokerEvent>) -> bool {
    std::iter::from_fn(|| events.try_recv().ok())
        .all(|event| !matches!(event, BrokerEvent::Enrolled { .. }))
}

#[tokio::test(flavor = "multi_thread")]
async fn up_refuses_to_replace_an_existing_config() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    up(&broker, "t0ken", &path).assert().success();
    let before = std::fs::read(&path).unwrap();
    let mut events = broker.events();
    let out = up(&broker, "t0ken", &path).assert().failure();
    let stderr = stderr(&out);
    assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(broker.agents().len(), 0);
    assert!(nothing_enrolled(&mut events));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_creates_a_missing_config_directory_with_mode_0700() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("etc/gspawn/agent.toml");
    up(&broker, "t0ken", &path).assert().success();
    AgentConfig::load(&path).unwrap();
    for created in ["etc", "etc/gspawn"] {
        let mode = std::fs::metadata(dir.path().join(created))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{created}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn up_into_a_read_only_directory_fails_before_it_enrolls() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    // Root writes anyway, so the test proves nothing there.
    if std::fs::write(locked.join("probe"), "").is_ok() {
        return;
    }
    let path = locked.join("agent.toml");
    let mut events = broker.events();
    let out = up(&broker, "t0ken", &path).assert().failure();
    let stderr = stderr(&out);
    assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
    // Named once, as part of the config path: the temporary file's name is not shown.
    assert_eq!(
        stderr.matches(locked.to_str().unwrap()).count(),
        1,
        "{stderr}"
    );
    assert!(nothing_enrolled(&mut events));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_refuses_a_ca_path_it_cannot_store_before_it_enrolls() {
    use std::os::unix::ffi::OsStrExt;
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let mut events = broker.events();
    // The config file is TOML, which holds UTF-8 text only.
    let ca = std::ffi::OsStr::from_bytes(b"ca-\xff.pem");
    let out = up(&broker, "t0ken", &path)
        .arg("--ca-cert")
        .arg(ca)
        .assert()
        .failure()
        .code(1);
    let stderr = stderr(&out);
    assert!(stderr.contains("UTF-8"), "{stderr}");
    assert!(!path.exists());
    assert!(nothing_enrolled(&mut events));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_writes_a_config_named_by_a_bare_file_name() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    up(&broker, "t0ken", Path::new("agent.toml"))
        .current_dir(dir.path())
        .assert()
        .success();
    AgentConfig::load(&dir.path().join("agent.toml")).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_trace_log_of_up_shows_neither_the_token_nor_the_credential() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let out = up(&broker, "t0ken", &path)
        .env("GSPAWN_LOG", "trace")
        .assert()
        .success();
    let credential = AgentConfig::load(&path).unwrap().credential;
    let shown = format!("{}{}", stdout(&out), stderr(&out));
    assert!(shown.contains("enrolled as"), "{shown}");
    assert!(!shown.contains("t0ken"), "{shown}");
    assert!(!shown.contains(&credential), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn insecure_still_verifies_the_certificate_of_an_https_broker() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let broker = DevBroker::start(DevBrokerOptions {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: "t0ken".into(),
        tls: Some(TlsFiles {
            cert: pki.server.cert.clone(),
            key: pki.server.key.clone(),
        }),
    })
    .await
    .unwrap();
    let mut events = broker.events();
    let path = dir.path().join("agent.toml");
    let out = gspawn()
        .args([
            "up",
            "--broker",
            &format!("https://localhost:{}", broker.addr().port()),
        ])
        .args(["--insecure", "--token", "t0ken", "--config"])
        .arg(&path)
        .assert()
        .failure()
        .code(1);
    let stderr = stderr(&out);
    assert!(stderr.contains("UnknownIssuer"), "{stderr}");
    assert!(!path.exists());
    assert!(nothing_enrolled(&mut events));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_stores_a_relative_ca_cert_as_an_absolute_path() {
    let dir = tempfile::tempdir().unwrap();
    let pki = TestPki::write_to(dir.path());
    let broker = DevBroker::start(DevBrokerOptions {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: "t0ken".into(),
        tls: Some(TlsFiles {
            cert: pki.server.cert.clone(),
            key: pki.server.key.clone(),
        }),
    })
    .await
    .unwrap();
    let path = dir.path().join("agent.toml");
    gspawn()
        .current_dir(dir.path())
        .args([
            "up",
            "--broker",
            &format!("https://localhost:{}", broker.addr().port()),
        ])
        .args(["--ca-cert", "ca.pem", "--token", "t0ken", "--config"])
        .arg(&path)
        .assert()
        .success();
    let stored = AgentConfig::load(&path).unwrap().ca_cert.unwrap();
    assert!(stored.is_absolute(), "{}", stored.display());
    assert_eq!(
        stored.canonicalize().unwrap(),
        pki.ca_cert.canonicalize().unwrap()
    );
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
    assert!(stderr(&out).contains("--insecure"), "{}", stderr(&out));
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

/// Runs `gspawn run` with `GSPAWN_LOG=<log>` until the broker sees it connect,
/// then sends SIGTERM. Returns the exit status and everything it wrote to stderr.
async fn run_until_connected(broker: &DevBroker, config: &Path, log: &str) -> (ExitStatus, String) {
    let mut events = broker.events();
    let mut child = Process::new(assert_cmd::cargo::cargo_bin("gspawn"))
        .args(["run", "--config"])
        .arg(config)
        .env("GSPAWN_LOG", log)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Drained on its own thread, so a chatty log never blocks the agent on a full pipe.
    let mut pipe = child.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        pipe.read_to_string(&mut text).unwrap();
        text
    });
    tokio::time::timeout(WAIT, async {
        while !matches!(events.recv().await.unwrap(), BrokerEvent::Connected { .. }) {}
    })
    .await
    .expect("the agent connects");
    Process::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    tokio::task::spawn_blocking(move || (child.wait().unwrap(), stderr.join().unwrap()))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn run_connects_and_ends_with_status_0_on_sigterm() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    up(&broker, "t0ken", &path).assert().success();
    let (status, _) = run_until_connected(&broker, &path, "info").await;
    assert!(status.success(), "{status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_trace_log_never_shows_the_credential() {
    let broker = start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    up(&broker, "t0ken", &path).assert().success();
    let credential = AgentConfig::load(&path).unwrap().credential;
    let (status, stderr) = run_until_connected(&broker, &path, "trace").await;
    assert!(status.success(), "{status}");
    assert!(stderr.contains("connected to the broker"), "{stderr}");
    assert!(!stderr.contains(&credential), "{stderr}");
}
