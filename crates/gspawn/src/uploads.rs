/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Sending an artifact to a URL the broker names, with one HTTP PUT.
//!
//! The URL grants access to the store, so no text made here holds it.
//! A failure is one of a fixed set of lines, never the text of reqwest or of the receiver.

use crate::artifacts::Opened;
use crate::hex::lower_hex;
use crate::tls::Trust;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, sleep_until};
use tracing_subscriber::EnvFilter;
use url::Url;

/// The most uploads that run at once.
pub const MAX_UPLOADS: usize = 4;
/// How long the connection to the receiver may take, TLS included.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a transfer may move no byte before it fails. The wait for the answer counts.
const STALL_LIMIT: Duration = Duration::from_secs(60);
/// The most bytes read from the file at once.
const CHUNK_BYTES: usize = 64 << 10;

const CANNOT_CONNECT: &str = "cannot connect to the server";
const STALLED: &str = "the transfer stalled";
const FILE_CHANGED: &str = "the file changed while it was sent";
const CANNOT_READ: &str = "cannot read the file";
const FAILED: &str = "the transfer failed";

/// `filter`, with the directive `hyper_util=info` added. It replaces a `hyper_util` directive
/// of `filter`, but a more specific one, such as `hyper_util::client=debug`, still wins.
/// Below `info` hyper-util names the host of each connection, and the host of an upload URL
/// can be part of what grants access.
pub fn without_client_detail(filter: EnvFilter) -> EnvFilter {
    filter.add_directive("hyper_util=info".parse().expect("a valid directive"))
}

/// Sends files to URLs with HTTP PUT, at most `MAX_UPLOADS` at a time.
#[derive(Clone)]
pub struct Uploads {
    client: reqwest::Client,
    slots: Arc<Semaphore>,
    stall_limit: Duration,
}

/// What was sent: the size and the SHA-256 of the bytes that went out.
#[derive(Debug, Clone, PartialEq)]
pub struct Sent {
    pub size_bytes: u64,
    /// 64 lower-case hex digits.
    pub sha256: String,
}

/// The right to run one upload. Taken from `Uploads::slot`, given back when `send` returns.
pub struct Slot {
    client: reqwest::Client,
    stall_limit: Duration,
    _permit: OwnedSemaphorePermit,
}

impl Uploads {
    /// Trusts what `trust` trusts. Follows no redirect, retries nothing, sends no credential.
    pub fn new(trust: &Trust) -> Uploads {
        Uploads::with_client(trust.http_client_builder())
    }

    /// `new`, from a client builder the caller set up.
    fn with_client(builder: reqwest::ClientBuilder) -> Uploads {
        let client = builder
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            // A proxy from the environment would see the upload URL. The broker link uses none.
            .no_proxy()
            .build()
            .expect("a client with preconfigured TLS builds");
        Uploads {
            client,
            slots: Arc::new(Semaphore::new(MAX_UPLOADS)),
            stall_limit: STALL_LIMIT,
        }
    }

    /// For tests: another limit for a transfer that moves no byte.
    #[cfg(test)]
    fn with_stall_limit(self, limit: Duration) -> Uploads {
        Uploads {
            stall_limit: limit,
            ..self
        }
    }

    /// A free slot, or `None` when `MAX_UPLOADS` uploads run.
    pub fn slot(&self) -> Option<Slot> {
        let permit = Arc::clone(&self.slots).try_acquire_owned().ok()?;
        Some(Slot {
            client: self.client.clone(),
            stall_limit: self.stall_limit,
            _permit: permit,
        })
    }
}

/// What the body has done so far. The body writes it, `send` and its watchdog read it.
struct Progress {
    /// When the body last handed bytes on, or the upload began.
    moved: Instant,
    /// Set once the body has handed on `size_bytes` bytes.
    sent: Option<Sent>,
    /// Set when the file failed the body.
    failure: Option<&'static str>,
}

/// The state of the body between two reads.
struct Reading {
    file: tokio::fs::File,
    /// Bytes still to send.
    left: u64,
    size_bytes: u64,
    sha: ring::digest::Context,
    progress: Arc<Mutex<Progress>>,
}

impl Slot {
    /// One PUT of `file` to `url`. Returns once, with what was sent or one line that says
    /// what failed, from a fixed set of texts. Frees the slot when it returns.
    /// The body is the first `file.size_bytes` bytes of the file, whatever it grew to since.
    pub async fn send(self, url: Url, file: Opened) -> Result<Sent, String> {
        let sha = ring::digest::Context::new(&ring::digest::SHA256);
        // An empty body is whole before the first read, and may never be read at all.
        let sent = (file.size_bytes == 0).then(|| sent(&sha, 0));
        let progress = Arc::new(Mutex::new(Progress {
            moved: Instant::now(),
            sent,
            failure: None,
        }));
        let reading = Reading {
            file: tokio::fs::File::from_std(file.file),
            left: file.size_bytes,
            size_bytes: file.size_bytes,
            sha,
            progress: Arc::clone(&progress),
        };
        let body = futures_util::stream::unfold(Some(reading), |reading| async {
            reading?.next_chunk().await
        });
        let request = self
            .client
            .put(url)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, file.size_bytes)
            .body(reqwest::Body::wrap_stream(body))
            .send();
        let answered = tokio::select! {
            answered = request => answered,
            () = stalled(&progress, self.stall_limit) => return Err(STALLED.into()),
        };
        let progress = lock(&progress);
        let failure = match answered {
            Ok(response) if response.status().is_success() => {
                // A receiver that answers before it has the whole body has not taken the file.
                return progress.sent.clone().ok_or_else(|| FAILED.into());
            }
            Ok(response) => {
                let code = response.status().as_u16();
                return Err(format!("the server answered {code}"));
            }
            // The error is never formatted: its text holds the URL.
            Err(e) => match progress.failure {
                Some(failure) => failure,
                None if e.is_connect() || e.is_timeout() => CANNOT_CONNECT,
                None => FAILED,
            },
        };
        Err(failure.into())
    }
}

impl Reading {
    /// The next chunk of the body and the state after it. `None` once the body is whole or failed.
    async fn next_chunk(mut self) -> Option<(io::Result<Vec<u8>>, Option<Reading>)> {
        if self.left == 0 {
            return None;
        }
        let mut chunk = vec![0; self.left.min(CHUNK_BYTES as u64) as usize];
        let read = match self.file.read(&mut chunk).await {
            Ok(0) => Err(FILE_CHANGED),
            Ok(n) => Ok(n),
            Err(_) => Err(CANNOT_READ),
        };
        let mut progress = lock(&self.progress);
        let n = match read {
            Ok(n) => n,
            Err(failure) => {
                progress.failure = Some(failure);
                return Some((Err(io::Error::other(failure)), None));
            }
        };
        chunk.truncate(n);
        self.sha.update(&chunk);
        self.left -= n as u64;
        progress.moved = Instant::now();
        if self.left == 0 {
            progress.sent = Some(sent(&self.sha, self.size_bytes));
        }
        drop(progress);
        Some((Ok(chunk), Some(self)))
    }
}

/// What was sent: `size_bytes` bytes, hashed into `sha`.
fn sent(sha: &ring::digest::Context, size_bytes: u64) -> Sent {
    let sha256 = lower_hex(sha.clone().finish().as_ref());
    Sent { size_bytes, sha256 }
}

/// Returns once `progress` has not moved for `limit`.
async fn stalled(progress: &Mutex<Progress>, limit: Duration) {
    loop {
        let deadline = lock(progress).moved + limit;
        if Instant::now() >= deadline {
            return;
        }
        sleep_until(deadline).await;
    }
}

fn lock(progress: &Mutex<Progress>) -> std::sync::MutexGuard<'_, Progress> {
    progress.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::net::SocketAddr;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;

    /// The host of every test URL. The test client resolves it to the loopback address.
    const MARKER_HOST: &str = "marker-host.example.org";
    /// The words of `url` that no text or log line may hold.
    pub(crate) const MARKERS: [&str; 3] = ["marker-host", "marker-path", "marker-query"];
    /// SHA-256 of `abc`.
    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    /// SHA-256 of no bytes.
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    /// `Uploads` as the agent builds it, with the host of `url` resolved to the loopback address.
    pub(crate) fn resolving_markers() -> Uploads {
        let trust = Trust::new(None).unwrap();
        let loopback = SocketAddr::from(([127, 0, 0, 1], 0));
        let builder = trust.http_client_builder().resolve(MARKER_HOST, loopback);
        Uploads::with_client(builder)
    }

    fn uploads() -> Uploads {
        resolving_markers().with_stall_limit(Duration::from_millis(300))
    }

    /// A URL with a marker in its host, its path and its query, to `port` on the loopback.
    pub(crate) fn url(port: u16) -> Url {
        let text = format!("http://{MARKER_HOST}:{port}/marker-path/put?sig=marker-query");
        Url::parse(&text).unwrap()
    }

    /// A file with `content` in a temporary directory, and the file opened as an artifact.
    fn opened(content: &[u8]) -> (tempfile::TempDir, std::path::PathBuf, Opened) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("games.log");
        std::fs::write(&path, content).unwrap();
        let file = File::open(&path).unwrap();
        let size_bytes = content.len() as u64;
        (dir, path, Opened { file, size_bytes })
    }

    /// What a receiver got: the request head, lower-cased, and the body.
    pub(crate) struct Received {
        pub(crate) head: String,
        pub(crate) body: Vec<u8>,
    }

    /// What a receiver does with the one connection it takes.
    #[derive(Clone, Copy)]
    enum Receiver {
        /// Reads the request, then answers with this status.
        Answers(u16),
        /// Reads the request, then answers a redirect to this port.
        Redirects(u16),
        /// Never reads.
        Stalls,
        /// Reads the request, then never answers.
        Silent,
    }

    async fn listen() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// A receiver on a port of its own. Its task ends with what it read.
    async fn receiver(does: Receiver) -> (u16, JoinHandle<Received>) {
        let (listener, port) = listen().await;
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            if let Receiver::Stalls = does {
                std::future::pending::<()>().await;
            }
            let received = read_request(&mut socket).await;
            let answer = match does {
                Receiver::Answers(code) => {
                    format!("HTTP/1.1 {code} X\r\ncontent-length: 0\r\n\r\n")
                }
                Receiver::Redirects(to) => format!(
                    "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{to}/\r\ncontent-length: 0\r\n\r\n"
                ),
                _ => std::future::pending().await,
            };
            socket.write_all(answer.as_bytes()).await.unwrap();
            received
        });
        (port, task)
    }

    /// Reads one request head and as much body as it announces.
    pub(crate) async fn read_request(socket: &mut TcpStream) -> Received {
        let mut bytes = Vec::new();
        let mut buffer = [0; 8192];
        let end = loop {
            if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let n = socket.read(&mut buffer).await.unwrap();
            assert!(n > 0, "the request ended in its head");
            bytes.extend_from_slice(&buffer[..n]);
        };
        let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
        let length: usize = (head.lines())
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |n| n.trim().parse().unwrap());
        let mut body = bytes[end..].to_vec();
        while body.len() < length {
            let n = socket.read(&mut buffer).await.unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buffer[..n]);
        }
        Received { head, body }
    }

    async fn send(content: &[u8], port: u16) -> Result<Sent, String> {
        send_on(uploads().slot().unwrap(), content, port).await
    }

    async fn send_on(slot: Slot, content: &[u8], port: u16) -> Result<Sent, String> {
        let (_dir, _, file) = opened(content);
        slot.send(url(port), file).await
    }

    #[tokio::test]
    async fn a_file_is_put_with_its_length_and_type() {
        let (port, received) = receiver(Receiver::Answers(201)).await;
        let sent = send(b"abc", port).await.unwrap();
        assert_eq!(
            sent,
            Sent {
                size_bytes: 3,
                sha256: ABC_SHA256.into()
            }
        );
        let received = received.await.unwrap();
        assert!(
            received
                .head
                .starts_with("put /marker-path/put?sig=marker-query http/1.1\r\n"),
            "{}",
            received.head
        );
        assert!(received.head.contains("\r\ncontent-length: 3\r\n"));
        assert!((received.head).contains("\r\ncontent-type: application/octet-stream\r\n"));
        assert!(!received.head.contains("transfer-encoding"));
        assert_eq!(received.body, b"abc");
    }

    #[tokio::test]
    async fn an_empty_file_is_sent() {
        let (port, received) = receiver(Receiver::Answers(200)).await;
        let sent = send(b"", port).await.unwrap();
        assert_eq!(sent.size_bytes, 0);
        assert_eq!(sent.sha256, EMPTY_SHA256);
        let received = received.await.unwrap();
        assert!(received.head.contains("\r\ncontent-length: 0\r\n"));
        assert!(received.body.is_empty());
    }

    /// Each way an upload fails, as `no_failure_text_and_no_log_line_holds_the_url` runs them.
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        Refused,
        Forbidden,
        Redirected,
        Stalled,
        Unanswered,
        Shrank,
    }

    /// Runs `failure` on the last free slot and returns the text the upload failed with.
    /// Asserts that the failed upload gives its slot back.
    async fn fail(failure: Failure) -> String {
        let uploads = uploads();
        let _others: Vec<Slot> = (1..MAX_UPLOADS).map(|_| uploads.slot().unwrap()).collect();
        let last = uploads.slot().unwrap();
        assert!(uploads.slot().is_none());
        // Larger than the socket buffers on both ends, so the body itself stalls.
        let content = vec![b'x'; 32 << 20];
        let failed = match failure {
            Failure::Refused => {
                let (listener, port) = listen().await;
                drop(listener);
                send_on(last, b"abc", port).await
            }
            Failure::Forbidden => {
                let (port, _) = receiver(Receiver::Answers(403)).await;
                send_on(last, b"abc", port).await
            }
            Failure::Redirected => {
                let (target, to) = listen().await;
                let (port, _) = receiver(Receiver::Redirects(to)).await;
                let failed = send_on(last, b"abc", port).await;
                let followed = tokio::time::timeout(Duration::from_millis(200), target.accept());
                assert!(followed.await.is_err(), "the redirect was followed");
                failed
            }
            Failure::Stalled => {
                let (port, _) = receiver(Receiver::Stalls).await;
                send_on(last, &content, port).await
            }
            Failure::Unanswered => send_on(last, b"abc", receiver(Receiver::Silent).await.0).await,
            Failure::Shrank => {
                let (port, _) = receiver(Receiver::Answers(200)).await;
                let (_dir, path, file) = opened(&content);
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(3)
                    .unwrap();
                last.send(url(port), file).await
            }
        };
        assert!(uploads.slot().is_some(), "{failure:?} kept its slot");
        failed.expect_err("a failure")
    }

    #[tokio::test]
    async fn a_403_and_a_redirect_are_failures() {
        assert_eq!(fail(Failure::Forbidden).await, "the server answered 403");
        assert_eq!(fail(Failure::Redirected).await, "the server answered 302");
    }

    #[tokio::test]
    async fn a_refused_connection_is_a_failure() {
        assert_eq!(fail(Failure::Refused).await, "cannot connect to the server");
    }

    #[tokio::test]
    async fn a_stalled_receiver_fails_the_upload() {
        assert_eq!(fail(Failure::Stalled).await, "the transfer stalled");
    }

    #[tokio::test]
    async fn a_receiver_that_never_answers_fails_the_upload() {
        assert_eq!(fail(Failure::Unanswered).await, "the transfer stalled");
    }

    #[tokio::test]
    async fn a_file_that_shrank_fails_and_one_that_grew_is_cut() {
        assert_eq!(
            fail(Failure::Shrank).await,
            "the file changed while it was sent"
        );

        let (port, received) = receiver(Receiver::Answers(200)).await;
        let (_dir, path, file) = opened(b"abc");
        let mut grower = OpenOptions::new().append(true).open(&path).unwrap();
        grower.write_all(b"defgh").unwrap();
        let sent = uploads()
            .slot()
            .unwrap()
            .send(url(port), file)
            .await
            .unwrap();
        assert_eq!(sent.size_bytes, 3);
        assert_eq!(sent.sha256, ABC_SHA256);
        let received = received.await.unwrap();
        assert!(received.head.contains("\r\ncontent-length: 3\r\n"));
        assert_eq!(received.body, b"abc");
    }

    #[tokio::test]
    async fn a_deleted_file_is_still_sent() {
        let (port, received) = receiver(Receiver::Answers(200)).await;
        let (_dir, path, file) = opened(b"abc");
        std::fs::remove_file(&path).unwrap();
        let sent = uploads()
            .slot()
            .unwrap()
            .send(url(port), file)
            .await
            .unwrap();
        assert_eq!(sent.sha256, ABC_SHA256);
        assert_eq!(received.await.unwrap().body, b"abc");
    }

    #[tokio::test]
    async fn a_fifth_slot_is_refused_and_a_finished_upload_frees_one() {
        let uploads = uploads();
        let mut slots: Vec<Slot> = (0..MAX_UPLOADS).map(|_| uploads.slot().unwrap()).collect();
        assert!(uploads.slot().is_none());
        assert!(uploads.clone().slot().is_none(), "a clone shares the slots");
        let (port, _) = receiver(Receiver::Answers(200)).await;
        let (_dir, _, file) = opened(b"abc");
        slots.pop().unwrap().send(url(port), file).await.unwrap();
        assert!(uploads.slot().is_some());
    }

    #[test]
    fn the_client_logs_nothing_below_info_whatever_the_filter_asks() {
        for asked in ["trace", "hyper_util=trace", "info,hyper_util=debug"] {
            let filter = without_client_detail(EnvFilter::new(asked));
            assert!(filter.to_string().contains("hyper_util=info"), "{filter}");
            assert!(!filter.to_string().contains("hyper_util=trace"), "{filter}");
            assert!(!filter.to_string().contains("hyper_util=debug"), "{filter}");
        }
    }

    /// Everything logged on this thread while the guard lives, as the agent filters it at its
    /// most verbose.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn no_failure_text_and_no_log_line_holds_the_url() {
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_env_filter(without_client_detail(EnvFilter::new("trace")))
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::trace!("the capture listens");
        for failure in [
            Failure::Refused,
            Failure::Forbidden,
            Failure::Redirected,
            Failure::Stalled,
            Failure::Unanswered,
            Failure::Shrank,
        ] {
            let text = fail(failure).await;
            for marker in MARKERS {
                assert!(!text.contains(marker), "{failure:?}: {text}");
            }
        }
        let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        // The capture works: the upload code itself logs nothing, the HTTP client may.
        assert!(logged.contains("the capture listens"), "{logged}");
        for marker in MARKERS {
            assert!(!logged.contains(marker), "{logged}");
        }
    }
}
