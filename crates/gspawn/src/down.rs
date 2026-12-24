/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! What `gspawn down` does: take the box out of service, so that a later enrollment finds
//! nothing of this one.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::containers::{ContainerError, Containers, Labelled};
use crate::service::Service;
use crate::status::{PROCESSES, StatusFile, agent_runs, gspawn_subcommand};
use crate::store::{StateDirError, Store, Unreadable, missing_is_ok, present};

/// How long a killed container has to exit before `clean` tries to remove it.
const EXIT_WITHIN: Duration = Duration::from_secs(30);

/// The inputs of `gspawn down`.
pub struct DownOptions {
    pub config: PathBuf,
    pub state_dir: PathBuf,
}

/// What `look` found on the box: a snapshot for a person to read, not what `clean` acts on.
pub struct Found {
    /// Every container with the agent label, whatever agent it names.
    pub containers: Vec<Labelled>,
    /// Whether the config file exists.
    pub config: bool,
    /// Whether the state directory holds anything of the agent's.
    pub state: bool,
}

impl Found {
    fn is_nothing(&self) -> bool {
        self.containers.is_empty() && !self.config && !self.state
    }
}

/// Why `down` stopped. Display says what is left on the box.
#[derive(Debug, thiserror::Error)]
pub enum DownError {
    #[error("cannot list the containers: {0}. Nothing is removed")]
    Docker(ContainerError),
    #[error(transparent)]
    Unreadable(#[from] Unreadable),
    #[error(transparent)]
    StateDir(#[from] StateDirError),
    #[error("{}: not a gspawn config, remove it by hand", .0.display())]
    NotAConfig(PathBuf),
    #[error("an agent still runs as process {0}, stop it first")]
    AgentRuns(u32),
    #[error("cannot stop the service: {0}. Nothing is removed")]
    Service(String),
    #[error(
        "cannot remove the container {container_id}: {source}. \
         The state directory and the config file are not touched"
    )]
    Container {
        container_id: String,
        source: ContainerError,
    },
    #[error(
        "cannot empty the state directory {}: {source}. The config file is not touched",
        path.display()
    )]
    State { path: PathBuf, source: io::Error },
    #[error(
        "cannot delete the config file {}: {source}. Everything else is removed",
        path.display()
    )]
    Config { path: PathBuf, source: io::Error },
}

/// How a `down` ended that met no error.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// The box held nothing of gspawn's.
    Nothing,
    /// The person did not agree, and nothing changed.
    Declined,
    /// Everything is removed.
    Clean,
}

/// `gspawn down`: looks at the box, lets `agreed` decide on what it found, and then takes the
/// box out of service. `agreed` is not asked when the box holds nothing of gspawn's.
/// Removes nothing before `agreed` returns true.
pub async fn down(
    options: &DownOptions,
    containers: &impl Containers,
    service: Option<&Service>,
    agreed: impl FnOnce(&Found) -> bool,
) -> Result<Outcome, DownError> {
    down_seeing(options, containers, service, Path::new(PROCESSES), agreed).await
}

/// `down`, with the processes of the box read from `processes`, laid out as `/proc` is.
async fn down_seeing(
    options: &DownOptions,
    containers: &impl Containers,
    service: Option<&Service>,
    processes: &Path,
    agreed: impl FnOnce(&Found) -> bool,
) -> Result<Outcome, DownError> {
    let found = look(options, containers).await?;
    if found.is_nothing() {
        return Ok(Outcome::Nothing);
    }
    if !agreed(&found) {
        return Ok(Outcome::Declined);
    }
    clean(options, containers, service, processes).await?;
    Ok(Outcome::Clean)
}

/// Looks at the box and changes nothing, so a person can see what `clean` would remove.
/// Only a snapshot: the box may change before `clean` runs. Fails when Docker does not answer,
/// when a path cannot be read, when the config file is no gspawn config, and when the state
/// directory is not gspawn's.
async fn look(options: &DownOptions, containers: &impl Containers) -> Result<Found, DownError> {
    Ok(Found {
        containers: containers.of_any_agent().await.map_err(DownError::Docker)?,
        config: config_exists(&options.config)?,
        state: Store::holds_anything(&options.state_dir)?
            || StatusFile::in_dir(&options.state_dir).exists()?,
    })
}

/// Takes the box out of service, in this order: refuse a config file that is no gspawn
/// config and a state directory that is not gspawn's, stop the service, refuse while an agent
/// runs, remove the containers, empty the state directory, delete the config file.
/// Acts on what is on the box when it runs: it lists the containers itself, once no agent
/// runs that could start another. A second call carries on where a failed one stopped.
/// Reads the processes of the box from `processes`, laid out as `/proc` is.
async fn clean(
    options: &DownOptions,
    containers: &impl Containers,
    service: Option<&Service>,
    processes: &Path,
) -> Result<(), DownError> {
    config_exists(&options.config)?;
    Store::holds_anything(&options.state_dir)?;
    if let Some(service) = service {
        service.stop().map_err(DownError::Service)?;
    }
    // An agent that still runs would start its servers again and write new records.
    if let Some(pid) = running_agent(&options.state_dir, processes)? {
        return Err(DownError::AgentRuns(pid));
    }
    // Listed only now, because from here on nothing starts a container.
    let found = containers.of_any_agent().await.map_err(DownError::Docker)?;
    for container in &found {
        remove(containers, container)
            .await
            .map_err(|source| DownError::Container {
                container_id: container.container_id.clone(),
                source,
            })?;
    }
    let state = |source| DownError::State {
        path: options.state_dir.clone(),
        source,
    };
    StatusFile::in_dir(&options.state_dir)
        .remove()
        .map_err(state)?;
    Store::clear(&options.state_dir).map_err(state)?;
    // Last, so that `gspawn up` refuses to enroll again until everything else is gone.
    missing_is_ok(std::fs::remove_file(&options.config)).map_err(|source| DownError::Config {
        path: options.config.clone(),
        source,
    })
}

/// Whether the config file at `path` exists. Fails with `NotAConfig` for a file that is no
/// gspawn config, so `down` never deletes a file `--config` names by mistake, and with
/// `Unreadable` for a path it cannot read, such as a directory.
/// A gspawn config is a TOML table with the key `agent_id`. Its other keys do not matter.
fn config_exists(path: &Path) -> Result<bool, DownError> {
    // A link counts, as it does for `gspawn up`, which refuses to write over one.
    if present(path, path.symlink_metadata())?.is_none() {
        return Ok(false);
    }
    let bytes = std::fs::read(path).map_err(|source| Unreadable {
        path: path.to_owned(),
        source,
    })?;
    let ours = String::from_utf8(bytes)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|table| table.contains_key("agent_id"));
    match ours {
        true => Ok(true),
        false => Err(DownError::NotAConfig(path.to_owned())),
    }
}

/// The process ID of an agent that runs on this box, if any.
/// That is the running gspawn the status file in `state_dir` names, else any process
/// `gspawn run` other than this one, whatever state directory it uses.
/// The second check reads `processes`, which is `/proc` on the box: one directory per process
/// ID, with the files `comm` and `cmdline`. An entry that is no number or lacks a file is
/// skipped. A missing `processes` finds nothing, so on a system without `/proc` only the
/// status file guards. Fails when the status file is there and cannot be read.
fn running_agent(state_dir: &Path, processes: &Path) -> Result<Option<u32>, Unreadable> {
    if let Some(status) = StatusFile::in_dir(state_dir).read()?.filter(agent_runs) {
        return Ok(Some(status.pid));
    }
    let this = std::process::id();
    let Ok(entries) = std::fs::read_dir(processes) else {
        return Ok(None);
    };
    Ok(entries.flatten().find_map(|entry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let run = gspawn_subcommand(processes, pid)? == b"run";
        (pid != this && run).then_some(pid)
    }))
}

/// Removes a container. A running one is killed first and has `EXIT_WITHIN` to exit.
async fn remove(containers: &impl Containers, container: &Labelled) -> Result<(), ContainerError> {
    let id = &container.container_id;
    if container.running {
        containers.kill(id).await?;
        // The outcome of the wait does not matter: Docker refuses to remove a container
        // that still runs, and that refusal is the error.
        let _ = tokio::time::timeout(EXIT_WITHIN, containers.wait(id)).await;
    }
    containers.remove(id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::servers::fakes::{Call, FakeContainers};
    use crate::status::{Link, Status};
    use crate::test_dirs::while_unreadable;
    use tempfile::TempDir;

    /// A box with a config file and a state directory with one server's files.
    fn a_box() -> (TempDir, DownOptions) {
        let dir = tempfile::tempdir().unwrap();
        let options = DownOptions {
            config: dir.path().join("agent.toml"),
            state_dir: dir.path().join("state"),
        };
        std::fs::write(&options.config, "agent_id = \"agent-1\"\n").unwrap();
        let store = Store::open(&options.state_dir).unwrap();
        std::fs::write(options.state_dir.join("meta/s-one.json"), "{}").unwrap();
        std::fs::write(store.log_path("s-one"), "log").unwrap();
        store
            .write_secret("s-one", "rcon_password x", None)
            .unwrap();
        let server_dir = store.create_server_dir("s-one", None).unwrap();
        std::fs::write(server_dir.join("qconsole.log"), "log").unwrap();
        (dir, options)
    }

    /// `clean` without a service, blind to the processes of this machine, so an agent that
    /// runs here cannot make it refuse.
    async fn clean_alone(
        options: &DownOptions,
        containers: &FakeContainers,
    ) -> Result<(), DownError> {
        let no_processes = tempfile::tempdir().unwrap();
        clean(options, containers, None, no_processes.path()).await
    }

    /// Whether `dir` exists and holds nothing.
    fn is_empty(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().next().is_none()
    }

    /// A status of the process `pid`.
    fn status_of(pid: u32) -> Status {
        Status {
            pid,
            agent_id: "agent-1".into(),
            agent_version: "0.1.0".into(),
            broker: "https://broker.example.org/".into(),
            link: Link::Connected,
            link_since: 0,
            protocol: None,
            registries: vec![],
            login_hosts: vec![],
            servers: vec![],
        }
    }

    /// The ID of a process that has ended.
    fn ended_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[tokio::test]
    async fn look_fails_and_changes_nothing_when_docker_is_down() {
        let (_dir, options) = a_box();
        let fake = FakeContainers::new();
        fake.place(Some("s-one"));
        fake.fail_lists(1);
        let refused = look(&options, &fake).await.err().unwrap();
        assert!(matches!(refused, DownError::Docker(_)), "{refused}");
        assert_eq!(fake.calls(), [Call::List]);
        assert!(options.config.exists());
        assert!(Store::holds_anything(&options.state_dir).unwrap());
    }

    #[tokio::test]
    async fn look_finds_the_containers_of_every_agent_id() {
        let (_dir, options) = a_box();
        let fake = FakeContainers::new();
        let one = fake.place_for("agent-1", Some("s-one"));
        let other = fake.place_for("agent-2", None);
        let found = look(&options, &fake).await.unwrap();
        let ids: Vec<_> = found.containers.iter().map(|c| &c.container_id).collect();
        assert_eq!(ids, [&one, &other]);
        assert!(found.config && found.state && !found.is_nothing());

        let empty = tempfile::tempdir().unwrap();
        let nothing = DownOptions {
            config: empty.path().join("agent.toml"),
            state_dir: empty.path().join("state"),
        };
        let found = look(&nothing, &FakeContainers::new()).await.unwrap();
        assert!(found.is_nothing());
    }

    #[tokio::test]
    async fn clean_removes_containers_state_and_config_in_that_order() {
        let (_dir, options) = a_box();
        let fake = FakeContainers::new();
        let running = fake.place(Some("s-one"));
        let exited = fake.place(Some("s-two"));
        fake.exit(&exited, 0);
        fake.hold_remove(true);
        let while_removing = async {
            while !fake.calls().contains(&Call::Remove(running.clone())) {
                tokio::task::yield_now().await;
            }
            assert!(options.config.exists());
            assert!(Store::holds_anything(&options.state_dir).unwrap());
            fake.hold_remove(false);
        };
        // Bounded, so a `clean` that fails before it removes anything fails the test.
        let both = async { tokio::join!(clean_alone(&options, &fake), while_removing) };
        let (cleaned, ()) = tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("clean reaches the removal");
        cleaned.unwrap();
        assert_eq!(
            fake.calls(),
            [
                Call::List,
                Call::Kill(running.clone()),
                Call::Wait(running.clone()),
                Call::Remove(running),
                Call::Remove(exited),
            ]
        );
        assert!(fake.of_any_agent().await.unwrap().is_empty());
        assert!(is_empty(&options.state_dir));
        assert!(!options.config.exists());
    }

    /// `down` without a service, blind to the processes of this machine, as `clean_alone` is.
    async fn down_alone(
        options: &DownOptions,
        containers: &FakeContainers,
        agreed: impl FnOnce(&Found) -> bool,
    ) -> Result<Outcome, DownError> {
        let no_processes = tempfile::tempdir().unwrap();
        down_seeing(options, containers, None, no_processes.path(), agreed).await
    }

    #[tokio::test]
    async fn down_changes_nothing_when_the_person_declines() {
        let (_dir, options) = a_box();
        let fake = FakeContainers::new();
        let server = fake.place(Some("s-one"));
        let declined = |found: &Found| {
            assert_eq!(found.containers.len(), 1);
            assert!(found.config && found.state);
            false
        };
        let outcome = down_alone(&options, &fake, declined).await.unwrap();
        assert_eq!(outcome, Outcome::Declined);
        assert_eq!(fake.calls(), [Call::List]);
        assert_eq!(fake.of_any_agent().await.unwrap()[0].container_id, server);
        assert!(options.config.exists());
        assert!(options.state_dir.join("meta/s-one.json").exists());
    }

    #[tokio::test]
    async fn down_cleans_the_box_when_the_person_agrees() {
        let (_dir, options) = a_box();
        let fake = FakeContainers::new();
        fake.place(Some("s-one"));
        let outcome = down_alone(&options, &fake, |_| true).await.unwrap();
        assert_eq!(outcome, Outcome::Clean);
        assert!(fake.of_any_agent().await.unwrap().is_empty());
        assert!(is_empty(&options.state_dir));
        assert!(!options.config.exists());
    }

    #[tokio::test]
    async fn down_does_not_ask_about_a_box_that_holds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let nothing = DownOptions {
            config: dir.path().join("agent.toml"),
            state_dir: dir.path().join("state"),
        };
        let never = |_: &Found| panic!("asked about nothing");
        let outcome = down_alone(&nothing, &FakeContainers::new(), never)
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Nothing);
    }

    #[tokio::test]
    async fn clean_works_without_a_config_file() {
        let (_dir, options) = a_box();
        std::fs::remove_file(&options.config).unwrap();
        let fake = FakeContainers::new();
        assert!(!look(&options, &fake).await.unwrap().config);
        clean_alone(&options, &fake).await.unwrap();
        assert!(is_empty(&options.state_dir));
    }

    // On Linux the test binary is not named `gspawn`, so `agent_runs` is false for it.
    // The integration test covers Linux with a real agent.
    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn clean_refuses_while_the_status_file_names_this_process() {
        let (_dir, options) = a_box();
        let pid = std::process::id();
        let status = StatusFile::in_dir(&options.state_dir);
        status.write(&status_of(pid)).unwrap();
        let fake = FakeContainers::new();
        fake.place(Some("s-one"));
        let refused = clean_alone(&options, &fake).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!("an agent still runs as process {pid}, stop it first")
        );
        // Refused before it even lists the containers.
        assert_eq!(fake.calls(), []);
        assert!(status.read().unwrap().is_some());
        assert!(options.config.exists());
        assert!(Store::holds_anything(&options.state_dir).unwrap());
    }

    #[tokio::test]
    async fn clean_carries_on_after_a_failed_step() {
        let (_dir, options) = a_box();
        let fake = FakeContainers::new();
        fake.place(Some("s-one"));
        fake.fail_removes(1);
        let failed = clean_alone(&options, &fake).await.unwrap_err();
        assert!(matches!(failed, DownError::Container { .. }), "{failed}");
        assert!(options.config.exists());
        assert!(Store::holds_anything(&options.state_dir).unwrap());

        clean_alone(&options, &fake).await.unwrap();
        assert!(fake.of_any_agent().await.unwrap().is_empty());
        assert!(is_empty(&options.state_dir));
        assert!(!options.config.exists());
    }

    #[tokio::test]
    async fn a_stale_status_file_does_not_stop_clean_and_is_deleted() {
        let (_dir, options) = a_box();
        StatusFile::in_dir(&options.state_dir)
            .write(&status_of(ended_pid()))
            .unwrap();
        let fake = FakeContainers::new();
        clean_alone(&options, &fake).await.unwrap();
        assert!(is_empty(&options.state_dir));
    }

    #[tokio::test]
    async fn look_refuses_a_file_that_is_no_gspawn_config() {
        let (_dir, options) = a_box();
        for text in ["PASSWORD=hunter2\n", "[server]\nport = 1\n"] {
            std::fs::write(&options.config, text).unwrap();
            let refused = look(&options, &FakeContainers::new()).await.err().unwrap();
            let named = format!(
                "{}: not a gspawn config, remove it by hand",
                options.config.display()
            );
            assert_eq!(refused.to_string(), named);
            let refused = clean_alone(&options, &FakeContainers::new()).await;
            assert_eq!(refused.unwrap_err().to_string(), named);
            assert_eq!(std::fs::read_to_string(&options.config).unwrap(), text);
        }
    }

    #[test]
    fn a_config_that_cannot_be_read_is_no_refusal_of_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let config = locked.join("agent.toml");
        std::fs::write(&config, "agent_id = \"agent-1\"\n").unwrap();
        if let Some(refused) = while_unreadable(&locked, || config_exists(&config)) {
            let text = refused.unwrap_err().to_string();
            let named = format!("cannot read {}: ", config.display());
            assert!(text.starts_with(&named), "{text}");
            assert!(text.ends_with(", run it with sudo"), "{text}");
        }
        // A directory is read and fails, and its content is not judged.
        let refused = config_exists(&locked).unwrap_err();
        assert!(matches!(refused, DownError::Unreadable(_)), "{refused}");
        assert!(!refused.to_string().contains("sudo"), "{refused}");
    }

    #[tokio::test]
    async fn look_and_clean_refuse_a_state_directory_without_meta() {
        for kept in ["servers", "secrets"] {
            let (_dir, options) = a_box();
            for dir in ["meta", "servers", "secrets"] {
                if dir != kept {
                    std::fs::remove_dir_all(options.state_dir.join(dir)).unwrap();
                }
            }
            let named = format!(
                "{}: not a gspawn state directory",
                options.state_dir.display()
            );
            let fake = FakeContainers::new();
            fake.place(Some("s-one"));
            let refused = look(&options, &fake).await.err().unwrap();
            assert_eq!(refused.to_string(), named, "{kept}");
            let refused = clean_alone(&options, &fake).await.unwrap_err();
            assert_eq!(refused.to_string(), named, "{kept}");
            // `clean` refused before it listed or removed a container.
            assert_eq!(fake.calls(), [Call::List], "{kept}");
            assert!(options.state_dir.join(kept).exists(), "{kept}");
            assert!(options.config.exists(), "{kept}");
        }
    }

    #[tokio::test]
    async fn look_accepts_a_config_with_unknown_keys() {
        let (_dir, options) = a_box();
        let text = "broker = \"https://broker.example.org/\"\nagent_id = \"agent-1\"\n\
                    credential = \"c\"\nlater_key = true\n";
        std::fs::write(&options.config, text).unwrap();
        assert!(look(&options, &FakeContainers::new()).await.unwrap().config);
    }

    #[tokio::test]
    async fn a_lone_status_file_is_state_and_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let options = DownOptions {
            config: dir.path().join("agent.toml"),
            state_dir: dir.path().to_owned(),
        };
        // Cut short, so it reads as no status, and still counts.
        std::fs::write(dir.path().join("status.json"), r#"{"pid":1,"agent"#).unwrap();
        let fake = FakeContainers::new();
        let found = look(&options, &fake).await.unwrap();
        assert!(found.state && !found.is_nothing());
        clean_alone(&options, &fake).await.unwrap();
        assert!(is_empty(dir.path()));
    }

    #[test]
    fn the_scan_finds_a_gspawn_run_and_skips_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let no_state = dir.path().join("state");
        let processes = dir.path().join("proc");
        assert_eq!(running_agent(&no_state, &processes).unwrap(), None);
        let entry = |name: &str, comm: Option<&str>, cmdline: Option<&[u8]>| {
            let path = processes.join(name);
            std::fs::create_dir_all(&path).unwrap();
            if let Some(comm) = comm {
                std::fs::write(path.join("comm"), comm).unwrap();
            }
            if let Some(cmdline) = cmdline {
                std::fs::write(path.join("cmdline"), cmdline).unwrap();
            }
        };
        let run: &[u8] = b"/usr/local/bin/gspawn\0run\0--config\0a.toml\0";
        entry("100", Some("gspawn\n"), Some(b"gspawn\0status\0"));
        entry("101", Some("sh\n"), Some(b"sh\0run\0"));
        entry(&std::process::id().to_string(), Some("gspawn\n"), Some(run));
        entry("self", Some("gspawn\n"), Some(run));
        entry("102", Some("gspawn\n"), None);
        entry("103", None, Some(run));
        std::fs::write(processes.join("104"), "a file, not a directory").unwrap();
        assert_eq!(running_agent(&no_state, &processes).unwrap(), None);
        entry("4242", Some("gspawn\n"), Some(run));
        assert_eq!(running_agent(&no_state, &processes).unwrap(), Some(4242));
    }

    #[tokio::test]
    async fn clean_removes_a_container_that_appeared_after_look() {
        let (_dir, options) = a_box();
        let fake = FakeContainers::new();
        let before = fake.place(Some("s-one"));
        let found = look(&options, &fake).await.unwrap();
        assert_eq!(found.containers.len(), 1);
        let after = fake.place_for("agent-2", Some("s-two"));
        clean_alone(&options, &fake).await.unwrap();
        assert!(fake.calls().contains(&Call::Remove(before)));
        assert!(fake.calls().contains(&Call::Remove(after)));
        assert!(fake.of_any_agent().await.unwrap().is_empty());
    }
}
