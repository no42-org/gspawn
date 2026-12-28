/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::time::Duration;

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use gspawn::config::AgentConfig;
use gspawn_devbroker::testing::TestPki;
use gspawn_devbroker::{BrokerEvent, DevBroker, DevBrokerOptions, TlsFiles};
use rustix::process::{Pid, Signal, kill_process};
use tokio::sync::broadcast::Receiver;

mod common;
use common::{AgentProcess, NO_DOCKER, start_broker};

const WAIT: Duration = Duration::from_secs(10);

fn gspawn() -> Command {
    let mut cmd = Command::cargo_bin("gspawn").unwrap();
    cmd.env_remove("GSPAWN_TOKEN").envs(NO_DOCKER).timeout(WAIT);
    cmd
}

fn stdout(out: &Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn stderr(out: &Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

/// `gspawn up` with its state directory `state` beside `config`, never the box's own.
fn up(broker: &DevBroker, token: &str, config: &Path) -> Command {
    up_into(broker, token, config, &config.with_file_name("state"))
}

/// `gspawn up` with the state directory `state`.
fn up_into(broker: &DevBroker, token: &str, config: &Path, state: &Path) -> Command {
    let mut cmd = gspawn();
    cmd.args(["up", "--broker", &format!("http://{}", broker.addr())])
        .args(["--insecure", "--token", token, "--config"])
        .arg(config)
        .arg("--state-dir")
        .arg(state);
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
    let broker = start_broker().await;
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
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    gspawn()
        .env("GSPAWN_TOKEN", "t0ken")
        .args(["up", "--broker", &format!("http://{}", broker.addr())])
        .args(["--insecure", "--config"])
        .arg(&path)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .assert()
        .success();
    AgentConfig::load(&path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn up_with_a_wrong_token_writes_nothing() {
    let broker = start_broker().await;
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
    let broker = start_broker().await;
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
async fn up_names_gspawn_down_when_a_config_exists() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    std::fs::write(&path, "kept").unwrap();
    let out = up(&broker, "t0ken", &path).assert().code(1);
    let stderr = stderr(&out);
    let named = format!(
        "{}: a config file already exists, run `gspawn down` to enroll again",
        path.display()
    );
    assert!(stderr.contains(&named), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn up_creates_a_missing_config_directory_with_mode_0700() {
    let broker = start_broker().await;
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
    let broker = start_broker().await;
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
    let broker = start_broker().await;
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
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    up(&broker, "t0ken", Path::new("agent.toml"))
        .current_dir(dir.path())
        .assert()
        .success();
    AgentConfig::load(&dir.path().join("agent.toml")).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_trace_log_of_up_shows_neither_the_token_nor_the_credential() {
    let broker = start_broker().await;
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
        tls: Some(TlsFiles {
            cert: pki.server.cert.clone(),
            key: pki.server.key.clone(),
        }),
        ..Default::default()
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
        .arg("--state-dir")
        .arg(dir.path().join("state"))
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
        tls: Some(TlsFiles {
            cert: pki.server.cert.clone(),
            key: pki.server.key.clone(),
        }),
        ..Default::default()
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
        .arg("--state-dir")
        .arg(dir.path().join("state"))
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
        .arg("--state-dir")
        .arg(dir.path().join("state"))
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

#[tokio::test(flavor = "multi_thread")]
async fn run_connects_and_ends_with_status_0_on_sigterm() {
    let broker = start_broker().await;
    let mut agent = AgentProcess::start_with_env(&broker, "info", &NO_DOCKER).await;
    // `terminate` checks the exit status.
    agent.terminate().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_agent_writes_a_status_file_and_removes_it_on_sigterm() {
    let broker = start_broker().await;
    let mut agent = AgentProcess::start_with_env(&broker, "info", &NO_DOCKER).await;
    let path = agent.state_dir().join("status.json");
    let connected = async {
        loop {
            let status: Option<serde_json::Value> = std::fs::read(&path)
                .ok()
                .and_then(|json| serde_json::from_slice(&json).ok());
            match status {
                Some(status) if status["link"] == "connected" => return status,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    };
    let status = tokio::time::timeout(WAIT, connected)
        .await
        .expect("the status file says connected");
    assert_eq!(status["pid"], agent.pid());
    agent.terminate().await;
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_trace_log_never_shows_the_credential() {
    let broker = start_broker().await;
    let mut agent = AgentProcess::start_with_env(&broker, "trace", &NO_DOCKER).await;
    let stderr = agent.terminate().await;
    let credential = agent.config().credential;
    assert!(stderr.contains("connected to the broker"), "{stderr}");
    assert!(!stderr.contains(&credential), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_reports_a_state_directory_it_cannot_create() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    up(&broker, "t0ken", &path).assert().success();
    // Below a regular file, so not even root can create it.
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    let state = file.join("state");
    let out = gspawn()
        .args(["run", "--config"])
        .arg(&path)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .code(1);
    let stderr = stderr(&out);
    assert!(stderr.contains(state.to_str().unwrap()), "{stderr}");
}

#[test]
fn run_refuses_a_retention_time_that_is_no_number() {
    let out = gspawn()
        .args(["run", "--keep-ended-hours", "soon"])
        .assert()
        .code(2);
    let stderr = stderr(&out);
    assert!(stderr.contains("--keep-ended-hours"), "{stderr}");
    assert!(stderr.contains("soon"), "{stderr}");
}

/// A valid config file in `dir` for a broker that is not there.
fn valid_config(dir: &Path) -> std::path::PathBuf {
    config_trusting(dir, &[])
}

/// `valid_config` with `registries` in the file.
fn config_trusting(dir: &Path, registries: &[&str]) -> std::path::PathBuf {
    let path = dir.join("agent.toml");
    let config = AgentConfig {
        broker: gspawn::config::BrokerUrl::parse("http://127.0.0.1:1", true).unwrap(),
        agent_id: "agent-1".into(),
        credential: "secret".into(),
        ca_cert: None,
        insecure: true,
        max_servers: None,
        registries: registries.iter().map(|r| r.to_string()).collect(),
        advertise_addr: None,
        keep_ended_hours: None,
    };
    AgentConfig::reserve(&path)
        .unwrap()
        .commit(&config)
        .unwrap();
    path
}

#[test]
fn run_refuses_a_prefix_without_a_registry_host() {
    let dir = tempfile::tempdir().unwrap();
    let config = valid_config(dir.path());
    for prefix in ["games", "Registry.example.org/games/"] {
        let out = gspawn()
            .args(["run", "--config"])
            .arg(&config)
            .args(["--registry", prefix])
            .assert()
            .code(2);
        let stderr = stderr(&out);
        assert!(stderr.contains("invalid --registry"), "{prefix}: {stderr}");
        assert!(
            stderr.contains(&format!("\"{prefix}\"")),
            "{prefix}: {stderr}"
        );
    }
}

#[test]
fn run_without_a_registry_warns_that_no_spawn_can_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let config = valid_config(dir.path());
    // The agent keeps trying to reach the broker, so the timeout ends it.
    let out = gspawn()
        .args(["run", "--config"])
        .arg(&config)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .timeout(Duration::from_secs(2))
        .assert();
    let stderr = stderr(&out);
    let warning = |line: &&str| {
        line.contains("WARN")
            && line.contains("no trusted registry is set, so no spawn can succeed")
    };
    assert_eq!(stderr.lines().filter(warning).count(), 1, "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn up_writes_the_registries_the_address_and_the_retention_time() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    up(&broker, "t0ken", &path)
        .args(["--registry", "ghcr.io/no42-org"])
        .args(["--registry", "registry.example.org/games"])
        .args(["--advertise-addr", "192.0.2.7", "--keep-ended-hours", "12"])
        .assert()
        .success();
    let config = AgentConfig::load(&path).unwrap();
    assert_eq!(
        config.registries,
        ["ghcr.io/no42-org", "registry.example.org/games"]
    );
    assert_eq!(config.advertise_addr.as_deref(), Some("192.0.2.7"));
    assert_eq!(config.keep_ended_hours, Some(12));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_refuses_a_bad_prefix_before_it_enrolls() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let mut events = broker.events();
    let out = up(&broker, "t0ken", &path)
        .args(["--registry", "games"])
        .assert()
        .code(1);
    let stderr = stderr(&out);
    assert!(stderr.contains("invalid --registry"), "{stderr}");
    assert!(stderr.contains("\"games\""), "{stderr}");
    assert!(!path.exists());
    assert!(nothing_enrolled(&mut events));
}

#[test]
fn run_takes_the_registries_from_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_trusting(dir.path(), &["ghcr.io/no42-org"]);
    // The agent keeps trying to reach the broker, so the timeout ends it.
    let out = gspawn()
        .args(["run", "--config"])
        .arg(&config)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .timeout(Duration::from_secs(2))
        .assert();
    let stderr = stderr(&out);
    assert!(!stderr.contains("no trusted registry is set"), "{stderr}");
}

#[test]
fn run_refuses_a_bad_prefix_in_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_trusting(dir.path(), &["games"]);
    let out = gspawn()
        .args(["run", "--config"])
        .arg(&config)
        .assert()
        .code(2);
    let stderr = stderr(&out);
    assert!(stderr.contains(config.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("registries"), "{stderr}");
    assert!(stderr.contains("\"games\""), "{stderr}");
}

#[test]
fn a_registry_flag_of_run_replaces_the_list_of_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_trusting(dir.path(), &["ghcr.io/no42-org"]);
    let out = gspawn()
        .args(["run", "--config"])
        .arg(&config)
        .args(["--registry", "games"])
        .assert()
        .code(2);
    assert!(
        stderr(&out).contains("invalid --registry"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn run_no_longer_takes_a_games_dir() {
    let out = gspawn()
        .args(["run", "--games-dir", "/tmp/x"])
        .assert()
        .code(2);
    let stderr = stderr(&out);
    assert!(
        stderr.contains("unexpected argument '--games-dir'"),
        "{stderr}"
    );
}

#[test]
fn run_help_names_the_registry_flag() {
    let out = gspawn().args(["run", "--help"]).assert().success();
    let stdout = stdout(&out);
    assert!(stdout.contains("--registry <REGISTRY>"), "{stdout}");
    assert!(stdout.contains("Repeat the flag for more"), "{stdout}");
}

#[test]
fn run_help_names_the_retention_time() {
    let out = gspawn().args(["run", "--help"]).assert().success();
    let stdout = stdout(&out);
    assert!(stdout.contains("--keep-ended-hours"), "{stdout}");
    assert!(stdout.contains("else 4"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn up_refuses_a_state_directory_with_a_record_before_it_enrolls() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let state = dir.path().join("state");
    std::fs::create_dir_all(state.join("meta")).unwrap();
    std::fs::write(state.join("meta/m1.json"), "{}").unwrap();
    let mut events = broker.events();
    let out = up(&broker, "t0ken", &path).assert().code(1);
    let stderr = stderr(&out);
    assert!(
        stderr.contains(&format!(
            "{}: the state directory holds servers of an earlier enrollment, run `gspawn down` first",
            state.display()
        )),
        "{stderr}"
    );
    assert!(!path.exists());
    assert!(nothing_enrolled(&mut events));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_refuses_while_an_agent_runs_on_its_state_directory() {
    let broker = start_broker().await;
    let mut agent = AgentProcess::start_with_env(&broker, "info", &NO_DOCKER).await;
    let file = agent.state_dir().join("status.json");
    let deadline = std::time::Instant::now() + WAIT;
    while !file.exists() {
        assert!(std::time::Instant::now() < deadline, "no status file");
        std::thread::sleep(Duration::from_millis(20));
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let mut events = broker.events();
    let out = up_into(&broker, "t0ken", &path, agent.state_dir())
        .assert()
        .code(1);
    let stderr = stderr(&out);
    let named = format!(
        "gspawn: an agent still runs as process {}, run `gspawn down` first\n",
        agent.pid()
    );
    assert_eq!(stderr, named);
    assert!(!path.exists());
    assert!(nothing_enrolled(&mut events));
    agent.terminate().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn up_is_not_stopped_by_a_stale_status_file() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    write_status_of(ended_pid(), &dir.path().join("state"));
    up(&broker, "t0ken", &path).assert().success();
    AgentConfig::load(&path).unwrap();
}

/// The ID of a process that has ended.
fn ended_pid() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// Writes a status of the process `pid` into the state directory `state`, which it creates.
fn write_status_of(pid: u32, state: &Path) {
    std::fs::create_dir_all(state).unwrap();
    let status = gspawn::status::Status {
        pid,
        agent_id: "agent-1".into(),
        agent_version: "0.1.0".into(),
        broker: "http://127.0.0.1:1/".into(),
        link: gspawn::status::Link::Connected,
        link_since: 0,
        protocol: None,
        registries: vec![],
        login_hosts: vec![],
        servers: vec![],
    };
    gspawn::status::StatusFile::in_dir(state)
        .write(&status)
        .unwrap();
}

/// `gspawn status` for the state directory `state`.
fn status(state: &Path) -> Command {
    let mut cmd = gspawn();
    cmd.args(["status", "--state-dir"]).arg(state);
    cmd
}

#[tokio::test(flavor = "multi_thread")]
async fn status_of_a_connected_agent_exits_0() {
    let broker = start_broker().await;
    let mut agent = AgentProcess::start_with_env(&broker, "info", &NO_DOCKER).await;
    let out = status(agent.state_dir()).assert().code(0);
    let stdout = stdout(&out);
    assert!(stdout.contains("connected"), "{stdout}");
    assert!(stdout.contains(agent.agent_id()), "{stdout}");
    assert_eq!(stderr(&out), "");
    agent.terminate().await;
}

#[test]
fn status_without_a_status_file_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let out = status(dir.path()).assert().code(1);
    assert_eq!(stdout(&out), "the agent is not running\n");
    assert_eq!(stderr(&out), "");
}

#[test]
fn status_of_a_state_directory_it_cannot_read_exits_1_and_asks_for_sudo() {
    // Root reads everything, so the test proves nothing there.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let mode = |mode| std::fs::set_permissions(&state, std::fs::Permissions::from_mode(mode));
    mode(0o000).unwrap();
    let out = status(&state).assert();
    // Before the assertions, so the temporary directory can be removed.
    mode(0o700).unwrap();
    let out = out.code(1);
    let stderr = stderr(&out);
    assert!(stderr.starts_with("gspawn: "), "{stderr}");
    assert!(stderr.contains(state.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("run it with sudo"), "{stderr}");
    assert_eq!(stdout(&out), "");
}

#[test]
fn status_with_a_stale_or_broken_file_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    write_status_of(ended_pid(), dir.path());
    let out = status(dir.path()).assert().code(1);
    assert_eq!(stdout(&out), "the agent is not running\n");
    std::fs::write(dir.path().join("status.json"), r#"{"pid":1,"agent"#).unwrap();
    let out = status(dir.path()).assert().code(1);
    assert_eq!(stdout(&out), "the agent is not running\n");
}

/// A child process that is killed when dropped, so a failed assertion leaves none running.
struct KilledOnDrop(std::process::Child);

impl Drop for KilledOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn status_of_an_agent_without_a_broker_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let config = valid_config(dir.path());
    let state = dir.path().join("state");
    let spawned = std::process::Command::new(gspawn().get_program())
        .args(["run", "--config"])
        .arg(&config)
        .arg("--state-dir")
        .arg(&state)
        .envs(NO_DOCKER)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _agent = KilledOnDrop(spawned);
    let file = state.join("status.json");
    let deadline = std::time::Instant::now() + WAIT;
    while !file.exists() {
        assert!(std::time::Instant::now() < deadline, "no status file");
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = status(&state).assert().code(1);
    let stdout = stdout(&out);
    assert!(stdout.contains("connecting"), "{stdout}");
}

/// `gspawn down` for the config file `config` and the state directory `state`, never the
/// box's own.
fn down(config: &Path, state: &Path) -> Command {
    let mut cmd = gspawn();
    cmd.args(["down", "--config"])
        .arg(config)
        .arg("--state-dir")
        .arg(state);
    cmd
}

#[test]
fn down_without_yes_and_without_a_terminal_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let config = valid_config(dir.path());
    // assert_cmd gives stdin a pipe, so this one runs on its own to give it none.
    let out = std::process::Command::new(gspawn().get_program())
        .args(["down", "--config"])
        .arg(&config)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .envs(NO_DOCKER)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "gspawn: down needs --yes when it cannot ask\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert!(config.exists());
}

#[test]
fn down_with_docker_down_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = valid_config(dir.path());
    let state = dir.path().join("state");
    std::fs::create_dir_all(state.join("meta")).unwrap();
    std::fs::write(state.join("meta/m1.json"), "{}").unwrap();
    let out = down(&config, &state)
        .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
        .arg("--yes")
        .assert()
        .code(1);
    let stderr = stderr(&out);
    assert!(stderr.starts_with("gspawn: "), "{stderr}");
    assert!(stderr.contains("Nothing is removed"), "{stderr}");
    assert!(config.exists());
    assert!(state.join("meta/m1.json").exists());
}

/// `gspawn up` without a token, once it waits for the approval.
struct Linking {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
    /// What it printed so far.
    shown: String,
}

impl Linking {
    fn start(broker: &DevBroker, config: &Path) -> Linking {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_gspawn"))
            .env_remove("GSPAWN_TOKEN")
            .envs(NO_DOCKER)
            .args(["up", "--broker", &format!("http://{}", broker.addr())])
            .args(["--insecure", "--config"])
            .arg(config)
            .arg("--state-dir")
            .arg(config.with_file_name("state"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut shown = String::new();
        while !shown.contains("Waiting for approval...") {
            if stdout.read_line(&mut shown).unwrap() == 0 {
                let mut stderr = String::new();
                let mut pipe = child.stderr.take().unwrap();
                pipe.read_to_string(&mut stderr).unwrap();
                panic!("up ended before it waited: {shown}{stderr}");
            }
        }
        Linking {
            child,
            stdout,
            shown,
        }
    }

    fn code(&self) -> String {
        let (_, rest) = self.shown.split_once("shows the code ").unwrap();
        rest.split_once('.').unwrap().0.into()
    }

    /// Waits for the end. Returns the status, all of stdout, and stderr.
    fn finish(mut self) -> (ExitStatus, String, String) {
        self.stdout.read_to_string(&mut self.shown).unwrap();
        let mut stderr = String::new();
        let mut pipe = self.child.stderr.take().unwrap();
        pipe.read_to_string(&mut stderr).unwrap();
        (self.child.wait().unwrap(), self.shown, stderr)
    }
}

fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

fn no_link_requested(events: &mut Receiver<BrokerEvent>) -> bool {
    std::iter::from_fn(|| events.try_recv().ok())
        .all(|event| !matches!(event, BrokerEvent::AccountLinkRequested { .. }))
}

#[tokio::test(flavor = "multi_thread")]
async fn up_without_a_token_links_the_box() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let linking = Linking::start(&broker, &path);
    let code = linking.code();
    assert!(broker.approve_link(&code, "dev", Some("box-1")));
    let (status, stdout, stderr) = linking.finish();
    assert!(status.success(), "{stderr}");
    assert_eq!(
        stdout,
        format!(
            "\nTo link this box, open:\n    http://{}/link/{code}\n\
             Check that the page shows the code {code}.\n\
             Waiting for approval...\n\n\
             Linked to dev as \"box-1\". Config written to {}.\n",
            broker.addr(),
            path.display()
        )
    );
    AgentConfig::load(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test(flavor = "multi_thread")]
async fn up_exits_1_when_the_link_is_rejected() {
    let broker = start_broker().await;
    let dir = tempfile::tempdir().unwrap();
    let etc = dir.path().join("etc");
    let linking = Linking::start(&broker, &etc.join("agent.toml"));
    assert!(broker.reject_link(&linking.code()));
    let (status, _, stderr) = linking.finish();
    assert_eq!(status.code(), Some(1));
    assert!(stderr.contains("rejected"), "{stderr}");
    assert!(is_empty(&etc));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_leaves_nothing_behind_when_a_signal_ends_the_wait() {
    let broker = start_broker().await;
    for (signal, code) in [(Signal::HUP, 129), (Signal::INT, 130), (Signal::TERM, 143)] {
        let dir = tempfile::tempdir().unwrap();
        let etc = dir.path().join("etc");
        let linking = Linking::start(&broker, &etc.join("agent.toml"));
        kill_process(Pid::from_child(&linking.child), signal).unwrap();
        let (status, _, stderr) = linking.finish();
        assert_eq!(status.code(), Some(code), "{stderr}");
        assert!(
            stderr.contains("interrupted, the box is not enrolled"),
            "{stderr}"
        );
        assert!(is_empty(&etc));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn up_with_an_empty_token_is_refused() {
    let broker = start_broker().await;
    let mut events = broker.events();
    let dir = tempfile::tempdir().unwrap();
    let out = gspawn()
        .env("GSPAWN_TOKEN", "")
        .args(["up", "--broker", &format!("http://{}", broker.addr())])
        .args(["--insecure", "--config"])
        .arg(dir.path().join("agent.toml"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .assert()
        .code(1);
    let stderr = stderr(&out);
    assert!(stderr.contains("the enrollment token is empty"), "{stderr}");
    assert!(no_link_requested(&mut events));
}

#[tokio::test(flavor = "multi_thread")]
async fn up_checks_the_box_before_it_asks_for_a_link() {
    let broker = start_broker().await;
    let mut events = broker.events();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    std::fs::write(&path, "kept").unwrap();
    let out = gspawn()
        .args(["up", "--broker", &format!("http://{}", broker.addr())])
        .args(["--insecure", "--config"])
        .arg(&path)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .assert()
        .code(1);
    let stderr = stderr(&out);
    assert!(stderr.contains("already exists"), "{stderr}");
    assert!(no_link_requested(&mut events));
}
