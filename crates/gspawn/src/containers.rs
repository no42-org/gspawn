/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The container runtime: a small trait, and Docker behind it.

use crate::printable::printable;
use bollard::auth::DockerCredentials;
use bollard::errors::Error as DockerError;
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, ContainerWaitResponse, HostConfig,
    Mount as DockerMount, MountType,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectImageOptions,
    ListContainersOptionsBuilder, ListImagesOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder,
};
use futures_util::{StreamExt, TryStreamExt};
use gspawn_protocol::RegistryLogin;
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// How many bytes of a container's log `save_log` collects before it writes them.
const SAVE_LOG_BATCH: usize = 64 << 10;

/// The label that names the agent a container belongs to.
pub const LABEL_AGENT: &str = "org.no42.gspawn.agent";
/// The label that names the server a container runs.
pub const LABEL_SERVER: &str = "org.no42.gspawn.server";

/// The label that carries a package image's definition.
pub const LABEL_DEFINITION: &str = "org.no42.gspawn.definition";

/// An image on the box.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    /// The content ID, such as `sha256:...`.
    pub id: String,
    /// The text of `LABEL_DEFINITION`, when the image has one.
    pub definition: Option<String>,
}

/// What to run in a new container.
pub struct ContainerSpec {
    /// `gspawn-<name>`, after the server name.
    pub name: String,
    /// The image ID, so the container runs exactly the image whose definition was read.
    pub image: String,
    /// Replaces the image's command. The entrypoint stays.
    pub command: Vec<String>,
    /// `uid:gid`.
    pub user: String,
    /// `LABEL_AGENT` and `LABEL_SERVER`.
    pub labels: Vec<(String, String)>,
    pub mounts: Vec<Mount>,
}

/// A host path bound into the container.
pub struct Mount {
    pub host: PathBuf,
    pub container: String,
    pub read_only: bool,
}

/// A container that carries an agent's label.
#[derive(Debug, Clone, PartialEq)]
pub struct Labelled {
    pub container_id: String,
    /// The value of `LABEL_SERVER`, when the container has one.
    pub server: Option<String>,
    /// False once the container has exited, or when it never started.
    pub running: bool,
}

/// Why a container runtime call failed. Display is safe to send to the broker:
/// it is printable and capped. It may show a mount path or the container command,
/// which are no secrets. The console password is only ever in a file.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ContainerError {
    /// The container does not exist.
    #[error("no such container")]
    NotFound,
    /// Any other failure. The text is already printable.
    #[error("{0}")]
    Failed(String),
}

/// The container runtime, as far as the agent needs it.
/// Display of `ContainerError` is safe to send to the broker.
pub trait Containers: Send + Sync + 'static {
    /// The image of that name or ID on the box. `None` when the box has none.
    /// Any other failure is an error.
    fn image(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<Image>, ContainerError>> + Send;
    /// Pulls the image `name`, which carries a tag. Sends `login` to the registry when given,
    /// else pulls without credentials. Nothing is written to Docker's config.
    fn pull(
        &self,
        name: &str,
        login: Option<&RegistryLogin>,
    ) -> impl Future<Output = Result<(), ContainerError>> + Send;
    /// Each name of each image on the box that carries `LABEL_DEFINITION`,
    /// with the label's text.
    fn packaged(
        &self,
    ) -> impl Future<Output = Result<Vec<(String, String)>, ContainerError>> + Send;
    /// Creates and starts a container on the host network, with a read-only root file system,
    /// all capabilities dropped and no new privileges. Returns the container ID.
    fn start(
        &self,
        spec: &ContainerSpec,
    ) -> impl Future<Output = Result<String, ContainerError>> + Send;
    /// Returns the exit code once the container has exited. Returns at once when it already has.
    fn wait(&self, container_id: &str) -> impl Future<Output = Result<i64, ContainerError>> + Send;
    /// Kills a running container. A container that is gone or has exited is not an error.
    fn kill(&self, container_id: &str) -> impl Future<Output = Result<(), ContainerError>> + Send;
    /// The last `lines` lines the container wrote, oldest first, each made printable.
    fn log_tail(
        &self,
        container_id: &str,
        lines: usize,
    ) -> impl Future<Output = Result<Vec<String>, ContainerError>> + Send;
    /// Writes everything the container wrote to stdout and stderr, as raw bytes in the order
    /// Docker returns them and without timestamps, to a new file at `to` with mode 0600.
    /// Replaces a file that is there. On an error no partial file is left at `to`.
    fn save_log(
        &self,
        container_id: &str,
        to: &Path,
    ) -> impl Future<Output = Result<(), ContainerError>> + Send;
    /// Removes an exited container. A container that is gone is not an error.
    fn remove(&self, container_id: &str)
    -> impl Future<Output = Result<(), ContainerError>> + Send;
    /// Every container, running or exited, that carries this agent's label.
    fn list(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Vec<Labelled>, ContainerError>> + Send;
    /// Every container, running or exited, that carries the agent label, whatever agent it names.
    fn of_any_agent(&self) -> impl Future<Output = Result<Vec<Labelled>, ContainerError>> + Send;
}

/// Docker over the local socket. Creating it does no I/O, so a stopped daemon fails
/// the first call, not the start of the agent.
/// The socket is the `unix://` path in `DOCKER_HOST`, else the one of the current Docker
/// context, else `/var/run/docker.sock`.
pub struct Docker {
    _private: (),
}

impl Docker {
    pub fn local() -> Docker {
        Docker { _private: () }
    }

    /// A client for one call. Connecting again each time picks up a daemon that started
    /// after the agent. It never contacts the daemon: it reads `DOCKER_HOST`, the Docker
    /// CLI config when that is unset, and checks that the socket path exists.
    /// The client keeps no idle connections, so a fresh one costs nothing more.
    fn client(&self) -> Result<bollard::Docker, ContainerError> {
        bollard::Docker::connect_with_unix_defaults().map_err(failed)
    }
}

impl Containers for Docker {
    async fn image(&self, name: &str) -> Result<Option<Image>, ContainerError> {
        let docker = self.client()?;
        match docker
            .inspect_image(name, None::<InspectImageOptions>)
            .await
        {
            Ok(inspect) => Ok(Some(Image {
                id: inspect.id.unwrap_or_default(),
                definition: inspect
                    .config
                    .and_then(|config| config.labels)
                    .and_then(|mut labels| labels.remove(LABEL_DEFINITION)),
            })),
            Err(e) if status(&e) == Some(404) => Ok(None),
            Err(e) => Err(failed(e)),
        }
    }

    async fn pull(&self, name: &str, login: Option<&RegistryLogin>) -> Result<(), ContainerError> {
        let docker = self.client()?;
        let options = CreateImageOptionsBuilder::new().from_image(name).build();
        let credentials = login.map(|login| DockerCredentials {
            username: Some(login.username.clone()),
            password: Some(login.password.clone()),
            serveraddress: Some(login.registry.clone()),
            ..DockerCredentials::default()
        });
        docker
            .create_image(Some(options), None, credentials)
            .try_for_each(|_| async { Ok(()) })
            .await
            .map_err(failed)
    }

    async fn packaged(&self) -> Result<Vec<(String, String)>, ContainerError> {
        let docker = self.client()?;
        let filters = HashMap::from([("label", vec![LABEL_DEFINITION.to_string()])]);
        let options = ListImagesOptionsBuilder::new().filters(&filters).build();
        let images = docker.list_images(Some(options)).await.map_err(failed)?;
        Ok(images
            .into_iter()
            .flat_map(|image| {
                let text = image.labels.get(LABEL_DEFINITION).cloned();
                image
                    .repo_tags
                    .into_iter()
                    .filter_map(move |name| Some((name, text.clone()?)))
            })
            .collect())
    }

    async fn start(&self, spec: &ContainerSpec) -> Result<String, ContainerError> {
        let docker = self.client()?;
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            cmd: Some(spec.command.clone()),
            user: Some(spec.user.clone()),
            labels: Some(spec.labels.iter().cloned().collect()),
            host_config: Some(HostConfig {
                network_mode: Some("host".into()),
                readonly_rootfs: Some(true),
                cap_drop: Some(vec!["ALL".into()]),
                security_opt: Some(vec!["no-new-privileges".into()]),
                mounts: Some(
                    spec.mounts
                        .iter()
                        .map(|m| DockerMount {
                            typ: Some(MountType::BIND),
                            source: Some(m.host.to_string_lossy().into_owned()),
                            target: Some(m.container.clone()),
                            read_only: Some(m.read_only),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let options = CreateContainerOptionsBuilder::new()
            .name(&spec.name)
            .build();
        let id = docker
            .create_container(Some(options), body)
            .await
            .map_err(failed)?
            .id;
        if let Err(e) = docker.start_container(&id, None).await {
            // A container that never ran is of no use to anyone.
            let remove = RemoveContainerOptionsBuilder::new().force(true).build();
            let _ = docker.remove_container(&id, Some(remove)).await;
            return Err(failed(e));
        }
        Ok(id)
    }

    async fn wait(&self, container_id: &str) -> Result<i64, ContainerError> {
        let docker = self.client()?;
        wait_answer(docker.wait_container(container_id, None).next().await)
    }

    async fn kill(&self, container_id: &str) -> Result<(), ContainerError> {
        let docker = self.client()?;
        match docker.kill_container(container_id, None).await {
            // 409: the container is not running.
            Err(e) if matches!(status(&e), Some(404 | 409)) => Ok(()),
            result => result.map_err(failed),
        }
    }

    async fn log_tail(
        &self,
        container_id: &str,
        lines: usize,
    ) -> Result<Vec<String>, ContainerError> {
        let docker = self.client()?;
        let options = LogsOptionsBuilder::new()
            .stdout(true)
            .stderr(true)
            .tail(&lines.to_string())
            .build();
        let chunks: Vec<_> = docker
            .logs(container_id, Some(options))
            .try_collect()
            .await
            .map_err(container_error)?;
        let bytes: Vec<u8> = chunks.into_iter().flat_map(|c| c.into_bytes()).collect();
        let text = String::from_utf8_lossy(&bytes);
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(lines);
        Ok(all[start..].iter().map(|line| printable(line)).collect())
    }

    async fn save_log(&self, container_id: &str, to: &Path) -> Result<(), ContainerError> {
        let docker = self.client()?;
        let options = LogsOptionsBuilder::new().stdout(true).stderr(true).build();
        // The file work runs on the blocking threads, because a large log takes a while to
        // write and sync. The temporary file is beside the target, so the rename stays on one
        // filesystem. It is deleted when it is dropped on an error, even when the caller drops
        // this future. An agent killed meanwhile leaves it in the directory.
        let dir = to.parent().unwrap_or(Path::new(".")).to_path_buf();
        let at = dir.clone();
        let mut file = off_runtime(move || NamedTempFile::new_in(at)).await?;
        // The chunks are written in batches as they arrive, so the log is never held in
        // memory whole.
        let mut batch = Vec::new();
        let mut chunks = docker.logs(container_id, Some(options));
        while let Some(chunk) = chunks.next().await {
            batch.extend_from_slice(&chunk.map_err(container_error)?.into_bytes());
            if batch.len() >= SAVE_LOG_BATCH {
                let bytes = std::mem::take(&mut batch);
                file = off_runtime(move || file.write_all(&bytes).map(|()| file)).await?;
            }
        }
        let to = to.to_path_buf();
        off_runtime(move || {
            file.write_all(&batch)?;
            let written = file.as_file();
            written.set_permissions(fs::Permissions::from_mode(0o600))?;
            written.sync_all()?;
            file.persist(&to).map_err(|e| e.error)?;
            // The rename is durable only once the directory is synced.
            fs::File::open(&dir)?.sync_all()
        })
        .await
    }

    async fn remove(&self, container_id: &str) -> Result<(), ContainerError> {
        let docker = self.client()?;
        match docker.remove_container(container_id, None).await {
            Err(e) if status(&e) == Some(404) => Ok(()),
            result => result.map_err(failed),
        }
    }

    async fn list(&self, agent_id: &str) -> Result<Vec<Labelled>, ContainerError> {
        self.labelled(format!("{LABEL_AGENT}={agent_id}")).await
    }

    async fn of_any_agent(&self) -> Result<Vec<Labelled>, ContainerError> {
        self.labelled(LABEL_AGENT.to_string()).await
    }
}

impl Docker {
    /// Every container, running or exited, that matches the Docker label filter `label`:
    /// a key, or `key=value`.
    async fn labelled(&self, label: String) -> Result<Vec<Labelled>, ContainerError> {
        let docker = self.client()?;
        let filters = HashMap::from([("label", vec![label])]);
        let options = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        let containers = docker
            .list_containers(Some(options))
            .await
            .map_err(failed)?;
        Ok(containers
            .into_iter()
            .map(|c| Labelled {
                container_id: c.id.unwrap_or_default(),
                server: c.labels.and_then(|mut labels| labels.remove(LABEL_SERVER)),
                // Paused and restarting containers have not exited yet.
                running: matches!(
                    c.state,
                    Some(
                        ContainerSummaryStateEnum::RUNNING
                            | ContainerSummaryStateEnum::PAUSED
                            | ContainerSummaryStateEnum::RESTARTING
                    )
                ),
            })
            .collect())
    }
}

/// The HTTP status Docker answered with, if it answered.
fn status(error: &DockerError) -> Option<u16> {
    match error {
        DockerError::DockerResponseServerError { status_code, .. } => Some(*status_code),
        _ => None,
    }
}

/// The exit code in Docker's first answer to a wait.
/// An answer that carries an error message is a failed wait, whatever its exit code.
/// An error without a message is none: Docker sends it with the exit code of a container
/// that has exited, and it would be the same answer on every later wait.
fn wait_answer(
    answer: Option<Result<ContainerWaitResponse, DockerError>>,
) -> Result<i64, ContainerError> {
    let wait_failed = |message: &str| Err(ContainerError::Failed(printable(message)));
    match answer {
        Some(Ok(response)) => {
            let message = response.error.and_then(|error| error.message);
            match message.filter(|m| !m.is_empty()) {
                Some(message) => wait_failed(&message),
                None => Ok(response.status_code),
            }
        }
        // bollard turns an answer with a code above 0 into an error. Its text is the answer's
        // error, empty when the answer had none.
        Some(Err(DockerError::DockerContainerWaitError { error, code })) => {
            if error.is_empty() {
                Ok(code)
            } else {
                wait_failed(&error)
            }
        }
        Some(Err(e)) => Err(container_error(e)),
        None => Err(ContainerError::Failed(
            "Docker ended the wait without an exit code".into(),
        )),
    }
}

/// A failed call on a container ID: a 404 means the container does not exist.
fn container_error(error: DockerError) -> ContainerError {
    match status(&error) {
        Some(404) => ContainerError::NotFound,
        _ => failed(error),
    }
}

/// Runs the file work `work` on tokio's blocking threads. An error, or a panic in `work`, is
/// a failure to write the log file.
async fn off_runtime<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, ContainerError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done.map_err(unwritten),
        Err(_) => Err(unwritten(io::Error::other("the write panicked"))),
    }
}

fn unwritten(error: io::Error) -> ContainerError {
    ContainerError::Failed(format!("cannot write the log file: {}", error.kind()))
}

fn failed(error: DockerError) -> ContainerError {
    ContainerError::Failed(printable(&error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::ContainerWaitExitError;

    fn response(
        code: i64,
        error: Option<&str>,
    ) -> Option<Result<ContainerWaitResponse, DockerError>> {
        Some(Ok(ContainerWaitResponse {
            status_code: code,
            error: error.map(|message| ContainerWaitExitError {
                message: Some(message.into()),
            }),
        }))
    }

    #[test]
    fn a_refused_container_shows_what_docker_said() {
        let said = "invalid mount /var/lib/gspawn/servers/s-1 for arg 1\u{1b}[2J";
        let refused = DockerError::DockerResponseServerError {
            status_code: 500,
            message: said.into(),
        };
        let shown = failed(refused).to_string();
        assert!(
            shown.contains("invalid mount /var/lib/gspawn/servers/s-1 for arg 1"),
            "{shown}"
        );
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
    }

    #[test]
    fn a_wait_answer_without_an_error_is_the_exit_code() {
        assert_eq!(wait_answer(response(0, None)), Ok(0));
        let exited = DockerError::DockerContainerWaitError {
            error: String::new(),
            code: 139,
        };
        assert_eq!(wait_answer(Some(Err(exited))), Ok(139));
    }

    #[test]
    fn a_wait_answer_that_carries_an_error_is_a_failed_wait() {
        let failed = ContainerError::Failed("waiting failed\\n".into());
        assert_eq!(
            wait_answer(response(0, Some("waiting failed\n"))),
            Err(failed.clone())
        );
        assert_eq!(
            wait_answer(response(-1, Some("waiting failed\n"))),
            Err(failed.clone())
        );
        // bollard moves the error of an answer with a code above 0 into its own error.
        let with_code = DockerError::DockerContainerWaitError {
            error: "waiting failed\n".into(),
            code: 137,
        };
        assert_eq!(wait_answer(Some(Err(with_code))), Err(failed));
    }

    #[test]
    fn a_wait_answer_with_an_empty_error_is_the_exit_code() {
        for message in [None, Some(String::new())] {
            let answer = ContainerWaitResponse {
                status_code: 0,
                error: Some(ContainerWaitExitError { message }),
            };
            assert_eq!(wait_answer(Some(Ok(answer))), Ok(0));
        }
    }
}
