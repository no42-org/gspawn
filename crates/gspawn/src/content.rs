/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The files a server needs beyond its image, fetched once and kept by checksum.

use crate::tls::Trust;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, WeakShared};
use gspawn_protocol::SpawnFile;
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// The largest file the agent fetches.
pub const MAX_FILE_BYTES: u64 = 4 << 30;
/// A download that delivers nothing for this long has failed.
pub const STALL_AFTER: Duration = Duration::from_secs(60);

/// How the name of a download in progress starts. No SHA-256 starts like this.
const TEMP_PREFIX: &str = ".fetch-";

/// The agent's cache of fetched files, one per SHA-256.
pub struct Cache {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    source: Arc<dyn Source>,
    max_bytes: u64,
    /// The download under way for each checksum. An entry whose download is over or
    /// dropped no longer upgrades.
    downloads: Mutex<HashMap<String, WeakShared<Download>>>,
}

type Download = BoxFuture<'static, Result<(), FetchFailure>>;

impl Cache {
    /// Creates `dir` with mode 0700 when missing and removes the temporary files an
    /// earlier run left there. Anything else in `dir` is left alone. A relative `dir` starts at the current directory. Every
    /// path the cache returns is absolute, because Docker mounts no relative path.
    pub fn open(dir: &Path, source: Arc<dyn Source>) -> io::Result<Cache> {
        Cache::with_limit(dir, source, MAX_FILE_BYTES)
    }

    /// `open`, with `max_bytes` in place of `MAX_FILE_BYTES`.
    fn with_limit(dir: &Path, source: Arc<dyn Source>, max_bytes: u64) -> io::Result<Cache> {
        let dir = &std::path::absolute(dir)?;
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let temporary = entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX);
            if temporary && entry.file_type()?.is_file() {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(Cache {
            inner: Arc::new(Inner {
                dir: dir.to_path_buf(),
                source,
                max_bytes,
                downloads: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// The host path of each file, in the order given. Downloads what the cache lacks
    /// and keeps only what has the SHA-256 the file names.
    /// Two calls that need one checksum share one download. When that download fails,
    /// the call that did not start it tries once with its own URL.
    /// Dropping the future stops a download nobody else waits for.
    /// A cached file is trusted by its name and not hashed again.
    pub async fn fetch(&self, files: &[SpawnFile]) -> Result<Vec<PathBuf>, FetchError> {
        let mut paths = Vec::with_capacity(files.len());
        for file in files {
            let fetched = self.fetch_one(file).await.map_err(|why| FetchError {
                path: file.path.clone(),
                why,
            })?;
            paths.push(fetched);
        }
        Ok(paths)
    }

    async fn fetch_one(&self, file: &SpawnFile) -> Result<PathBuf, FetchFailure> {
        let inner = &self.inner;
        // The checksum becomes a file name, so it is checked here and not only where
        // the request was read.
        if !is_sha256(&file.sha256) {
            return Err(FetchFailure::Checksum);
        }
        let cached = inner.dir.join(&file.sha256);
        loop {
            if cached.exists() {
                return Ok(cached);
            }
            let (download, mine) = {
                let mut downloads = inner.lock();
                let running = downloads.get(&file.sha256).and_then(WeakShared::upgrade);
                match running {
                    Some(download) => (download, false),
                    None => {
                        let download = Arc::clone(inner)
                            .download(file.url.clone(), file.sha256.clone())
                            .boxed()
                            .shared();
                        let weak = download.downgrade().expect("a new future is not over");
                        downloads.insert(file.sha256.clone(), weak);
                        (download, true)
                    }
                }
            };
            match download.await {
                Ok(()) => return Ok(cached),
                Err(why) if mine => return Err(why),
                // Another call's URL failed. The next round starts a download with this one.
                Err(_) => {}
            }
        }
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, WeakShared<Download>>> {
        self.downloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Downloads `url` into the cache as `sha256`. Leaves nothing behind when it fails
    /// or is dropped, because the temporary file removes itself.
    async fn download(self: Arc<Self>, url: String, sha256: String) -> Result<(), FetchFailure> {
        let fetched = self.write_checked(&url, &sha256).await;
        // A finished download no longer upgrades. Removing it keeps the map small.
        self.lock().remove(&sha256);
        fetched
    }

    async fn write_checked(&self, url: &str, sha256: &str) -> Result<(), FetchFailure> {
        let save = |e: io::Error| FetchFailure::Save(e.kind());
        let mut body = self.source.open(url).await?;
        // Beside the target, so the rename stays on one filesystem.
        let mut file = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(&self.dir)
            .map_err(save)?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut size = 0u64;
        while let Some(chunk) = body.chunk().await? {
            size += chunk.len() as u64;
            if size > self.max_bytes {
                return Err(FetchFailure::TooLarge);
            }
            hash.update(&chunk);
            file.write_all(&chunk).map_err(save)?;
        }
        let digest: String = hash
            .finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if digest != sha256 {
            return Err(FetchFailure::Checksum);
        }
        let (dir, target) = (self.dir.clone(), self.dir.join(sha256));
        // Syncing a large file takes a while, so it runs off the async threads.
        let keep = move || -> io::Result<()> {
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(0o444))?;
            file.as_file().sync_all()?;
            file.persist(&target)?;
            // The rename is durable only once the directory is synced.
            File::open(dir)?.sync_all()
        };
        match tokio::task::spawn_blocking(keep).await {
            Ok(kept) => kept.map_err(save),
            Err(_) => Err(FetchFailure::Save(io::ErrorKind::Other)),
        }
    }
}

/// True for 64 lowercase hexadecimal digits, the name of a cached file.
fn is_sha256(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Why a file could not be fetched. Display is safe to send to the broker:
/// it names the path and never the URL.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchError {
    /// The `path` of the file in the spawn.
    pub path: String,
    pub why: FetchFailure,
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot fetch {}: {}", self.path, self.why)
    }
}

/// What went wrong with one file. Display never holds the URL or text from the response.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum FetchFailure {
    #[error("the server answered {0}")]
    Status(u16),
    #[error("no data for 60 seconds")]
    Stalled,
    #[error("the file is larger than 4 GiB")]
    TooLarge,
    #[error("the download failed")]
    Download,
    #[error("the file could not be saved: {0}")]
    Save(io::ErrorKind),
    #[error("the checksum does not match")]
    Checksum,
}

/// Where the bytes of a URL come from. The real one is `Http`.
pub trait Source: Send + Sync + 'static {
    /// Opens `url`. Fails with `Status`, `Stalled` or `Download`.
    fn open<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Body>, FetchFailure>>;
}

/// The content behind a URL, piece by piece.
pub trait Body: Send {
    /// The next piece, `None` at the end. Fails with `Stalled` or `Download`.
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, FetchFailure>>;
}

/// HTTP and HTTPS with the system root certificates. Follows redirects.
/// Sends no credential: a URL carries its own authorisation.
/// Sends no `Referer`, so the target of a redirect does not learn the URL.
pub struct Http {
    client: reqwest::Client,
    stall_after: Duration,
}

impl Http {
    pub fn new() -> io::Result<Http> {
        Http::with_stall(STALL_AFTER)
    }

    /// `new`, with `stall_after` in place of `STALL_AFTER`.
    #[doc(hidden)]
    pub fn with_stall(stall_after: Duration) -> io::Result<Http> {
        let client = Trust::new(None)
            .map_err(io::Error::other)?
            .http_client_builder()
            // reqwest would name the whole URL, a secret, to the host it is redirected to.
            .referer(false)
            .build()
            .map_err(io::Error::other)?;
        Ok(Http {
            client,
            stall_after,
        })
    }
}

impl Source for Http {
    fn open<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Body>, FetchFailure>> {
        async move {
            let sent = tokio::time::timeout(self.stall_after, self.client.get(url).send()).await;
            // reqwest's error text can hold the URL, so it is dropped here.
            let response = match sent {
                Err(_) => return Err(FetchFailure::Stalled),
                Ok(Err(_)) => return Err(FetchFailure::Download),
                Ok(Ok(response)) => response,
            };
            if response.status() != reqwest::StatusCode::OK {
                return Err(FetchFailure::Status(response.status().as_u16()));
            }
            let body: Box<dyn Body> = Box::new(HttpBody {
                response,
                stall_after: self.stall_after,
            });
            Ok(body)
        }
        .boxed()
    }
}

struct HttpBody {
    response: reqwest::Response,
    stall_after: Duration,
}

impl Body for HttpBody {
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, FetchFailure>> {
        async move {
            match tokio::time::timeout(self.stall_after, self.response.chunk()).await {
                Err(_) => Err(FetchFailure::Stalled),
                Ok(Err(_)) => Err(FetchFailure::Download),
                Ok(Ok(chunk)) => Ok(chunk.map(|bytes| bytes.to_vec())),
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::servers::fakes::{FakeSource, sha256_hex};

    const URL: &str = "https://files.example/s3cret/a.pk3";
    const OTHER_URL: &str = "https://mirror.example/s3cret/a.pk3";
    const BYTES: &[u8] = b"a small pk3";

    fn file(path: &str, url: &str, bytes: &[u8]) -> SpawnFile {
        SpawnFile {
            path: path.into(),
            url: url.into(),
            sha256: sha256_hex(bytes),
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        source: FakeSource,
        cache: Arc<Cache>,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let source = FakeSource::new();
        source.serve(URL, BYTES);
        let cache = Cache::open(dir.path(), Arc::new(source.clone())).unwrap();
        Rig {
            dir,
            source,
            cache: Arc::new(cache),
        }
    }

    impl Rig {
        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }

        /// Starts a fetch of one file in the background and lets it run to its first wait.
        async fn start(
            &self,
            file: SpawnFile,
        ) -> tokio::task::JoinHandle<Result<Vec<PathBuf>, FetchError>> {
            let cache = Arc::clone(&self.cache);
            let task = tokio::spawn(async move { cache.fetch(&[file]).await });
            tokio::time::sleep(Duration::from_millis(1)).await;
            task
        }
    }

    fn failure(result: Result<Vec<PathBuf>, FetchError>) -> FetchFailure {
        result.expect_err("a failed fetch").why
    }

    #[tokio::test]
    async fn a_file_is_downloaded_once_and_then_served_from_the_cache() {
        let rig = rig();
        let wanted = file("base/a.pk3", URL, BYTES);
        let first = rig
            .cache
            .fetch(std::slice::from_ref(&wanted))
            .await
            .unwrap();
        let second = rig
            .cache
            .fetch(std::slice::from_ref(&wanted))
            .await
            .unwrap();
        assert_eq!(first, [rig.dir.path().join(&wanted.sha256)]);
        assert_eq!(second, first);
        assert_eq!(rig.source.opens(), [URL]);
        assert_eq!(fs::read(&first[0]).unwrap(), BYTES);
        let mode = fs::metadata(&first[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o444);
        assert_eq!(rig.names(), [wanted.sha256]);
    }

    #[tokio::test(start_paused = true)]
    async fn two_fetches_of_one_checksum_share_one_download() {
        let rig = rig();
        rig.source.hold(true);
        let one = rig.start(file("base/a.pk3", URL, BYTES)).await;
        let two = rig.start(file("base/a.pk3", URL, BYTES)).await;
        rig.source.hold(false);
        let (one, two) = (one.await.unwrap().unwrap(), two.await.unwrap().unwrap());
        assert_eq!(one, two);
        assert_eq!(rig.source.opens(), [URL]);
    }

    #[tokio::test]
    async fn two_paths_with_one_checksum_get_one_download_and_two_paths() {
        let rig = rig();
        let files = [
            file("base/a.pk3", URL, BYTES),
            file("mod/b.pk3", URL, BYTES),
        ];
        let paths = rig.cache.fetch(&files).await.unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], paths[1]);
        assert_eq!(rig.source.opens(), [URL]);
    }

    #[tokio::test]
    async fn a_wrong_checksum_is_refused_and_leaves_nothing() {
        let rig = rig();
        let wanted = file("base/a.pk3", URL, b"other bytes");
        assert_eq!(
            failure(rig.cache.fetch(&[wanted]).await),
            FetchFailure::Checksum
        );
        assert!(rig.names().is_empty());
    }

    #[tokio::test]
    async fn a_failed_download_leaves_nothing() {
        let rig = rig();
        rig.source.fail(URL, FetchFailure::Status(404));
        let wanted = file("base/a.pk3", URL, BYTES);
        let refused = rig.cache.fetch(std::slice::from_ref(&wanted)).await;
        assert_eq!(failure(refused), FetchFailure::Status(404));
        rig.source.break_after_first_chunk(URL, BYTES);
        let broken = rig.cache.fetch(&[wanted]).await;
        assert_eq!(failure(broken), FetchFailure::Download);
        assert!(rig.names().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_tries_its_own_url_when_the_shared_download_fails() {
        let rig = rig();
        rig.source.fail(URL, FetchFailure::Status(403));
        rig.source.serve(OTHER_URL, BYTES);
        rig.source.hold(true);
        let starter = rig.start(file("base/a.pk3", URL, BYTES)).await;
        let waiter = rig.start(file("base/a.pk3", OTHER_URL, BYTES)).await;
        assert_eq!(rig.source.opens(), [URL]);
        rig.source.hold(false);
        assert_eq!(failure(starter.await.unwrap()), FetchFailure::Status(403));
        assert!(waiter.await.unwrap().is_ok());
        assert_eq!(rig.source.opens(), [URL, OTHER_URL]);
    }

    #[tokio::test]
    async fn a_file_past_the_size_limit_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = FakeSource::new();
        source.serve(URL, BYTES);
        let cache = Cache::with_limit(dir.path(), Arc::new(source), 8).unwrap();
        let refused = cache.fetch(&[file("base/a.pk3", URL, BYTES)]).await;
        assert_eq!(failure(refused), FetchFailure::TooLarge);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_failed_write_is_a_save_error_and_leaves_nothing() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let rig = rig();
        fs::set_permissions(rig.dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let refused = rig.cache.fetch(&[file("base/a.pk3", URL, BYTES)]).await;
        fs::set_permissions(rig.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            failure(refused),
            FetchFailure::Save(io::ErrorKind::PermissionDenied)
        );
        assert!(rig.names().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_only_fetch_stops_the_download() {
        let rig = rig();
        rig.source.hold(true);
        let only = rig.start(file("base/a.pk3", URL, BYTES)).await;
        only.abort();
        assert!(only.await.unwrap_err().is_cancelled());
        rig.source.hold(false);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(rig.names().is_empty(), "the dropped download saved nothing");
        rig.cache
            .fetch(&[file("base/a.pk3", URL, BYTES)])
            .await
            .unwrap();
        assert_eq!(rig.source.opens(), [URL, URL]);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_one_of_two_fetches_keeps_the_download() {
        let rig = rig();
        rig.source.hold(true);
        let dropped = rig.start(file("base/a.pk3", URL, BYTES)).await;
        let kept = rig.start(file("base/a.pk3", URL, BYTES)).await;
        dropped.abort();
        assert!(dropped.await.unwrap_err().is_cancelled());
        rig.source.hold(false);
        assert!(kept.await.unwrap().is_ok());
        assert_eq!(rig.source.opens(), [URL]);
    }

    #[tokio::test]
    async fn open_removes_temporary_files_and_keeps_cached_ones() {
        let dir = tempfile::tempdir().unwrap();
        let cached = sha256_hex(BYTES);
        fs::write(dir.path().join(&cached), BYTES).unwrap();
        fs::write(dir.path().join(".fetch-AbC123"), b"half a file").unwrap();
        let source = FakeSource::new();
        let cache = Cache::open(dir.path(), Arc::new(source.clone())).unwrap();
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [cached.as_str()]);
        // The cached file is served without a download.
        cache
            .fetch(&[file("base/a.pk3", URL, BYTES)])
            .await
            .unwrap();
        assert!(source.opens().is_empty());
    }

    #[test]
    fn open_leaves_what_is_not_its_own_alone() {
        // A volume mounted as the cache directory brings a `lost+found` directory.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("lost+found")).unwrap();
        fs::write(dir.path().join("notes.txt"), b"the operator's").unwrap();
        Cache::open(dir.path(), Arc::new(FakeSource::new())).unwrap();
        assert!(dir.path().join("lost+found").is_dir());
        assert!(dir.path().join("notes.txt").exists());
    }

    #[tokio::test]
    async fn a_checksum_that_is_no_sha256_is_refused_without_a_download() {
        let rig = rig();
        fs::write(rig.dir.path().join("planted"), b"x").unwrap();
        for sha256 in [
            "../planted",
            "planted",
            "",
            &sha256_hex(BYTES).to_uppercase(),
        ] {
            let mut wanted = file("base/a.pk3", URL, BYTES);
            wanted.sha256 = sha256.into();
            assert_eq!(
                failure(rig.cache.fetch(&[wanted]).await),
                FetchFailure::Checksum
            );
        }
        assert!(rig.source.opens().is_empty());
    }

    #[tokio::test]
    async fn a_relative_dir_gives_absolute_paths() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let relative = Path::new(dir.path().file_name().unwrap());
        let source = FakeSource::new();
        source.serve(URL, BYTES);
        let cache = Cache::open(relative, Arc::new(source)).unwrap();
        let paths = cache
            .fetch(&[file("base/a.pk3", URL, BYTES)])
            .await
            .unwrap();
        assert!(paths[0].is_absolute(), "{}", paths[0].display());
        assert!(paths[0].exists());
    }

    #[test]
    fn the_display_of_an_error_names_the_path_and_no_url() {
        let failures = [
            (FetchFailure::Status(404), "the server answered 404"),
            (FetchFailure::Stalled, "no data for 60 seconds"),
            (FetchFailure::TooLarge, "the file is larger than 4 GiB"),
            (FetchFailure::Download, "the download failed"),
            (
                FetchFailure::Save(io::ErrorKind::StorageFull),
                "the file could not be saved: no storage space",
            ),
            (FetchFailure::Checksum, "the checksum does not match"),
        ];
        for (why, text) in failures {
            let error = FetchError {
                path: "base/a.pk3".into(),
                why,
            };
            assert_eq!(
                error.to_string(),
                format!("cannot fetch base/a.pk3: {text}")
            );
        }
    }
}
