/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Uploads the broker receives: the tickets it issues and the handler that writes each PUT.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::extract::{self, State};
use axum::http::StatusCode;
use futures_util::StreamExt;
use gspawn_protocol::UploadUrl;
use rand::distr::{Alphanumeric, SampleString};
use ring::digest::{Context, SHA256};
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast;

use crate::{App, BrokerEvent};

/// The directory uploads go to, and the tickets that let a PUT in.
pub(crate) struct Uploads {
    dir: PathBuf,
    /// Part of every upload path. Fresh for each start, so a URL of an earlier run is refused.
    token: String,
    events: broadcast::Sender<BrokerEvent>,
    /// Ticket to the server and artifact it was issued for.
    tickets: Mutex<HashMap<String, (String, String)>>,
    /// Numbers the temporary files, so PUTs at the same time never share one.
    parts: AtomicU64,
}

impl Uploads {
    /// Uploads into `dir`, which is created when missing.
    pub(crate) fn open(
        dir: PathBuf,
        events: broadcast::Sender<BrokerEvent>,
    ) -> io::Result<Uploads> {
        std::fs::create_dir_all(&dir)?;
        Ok(Uploads {
            dir,
            token: Alphanumeric.sample_string(&mut rand::rng(), 32),
            events,
            tickets: Mutex::default(),
            parts: AtomicU64::new(0),
        })
    }

    /// Issues a ticket for this artifact and returns its URL below `base`, such as
    /// `http://127.0.0.1:8787`. The ticket takes any number of PUTs, and the last one wins.
    pub(crate) fn issue(&self, base: &str, server: &str, artifact: &str) -> UploadUrl {
        let mut tickets = self.tickets.lock().unwrap();
        let ticket = (tickets.len() + 1).to_string();
        let url = format!("{base}/uploads/{}/{ticket}", self.token);
        tickets.insert(ticket, (server.into(), artifact.into()));
        UploadUrl::new(url)
    }
}

/// `PUT /uploads/{token}/{ticket}`: writes the body to `<ticket>-<server>-<artifact>` in the
/// uploads directory and publishes `Uploaded`.
/// 404 when the broker takes no uploads, or the token or the ticket is not one it issued.
pub(crate) async fn receive(
    State(app): State<App>,
    extract::Path((token, ticket)): extract::Path<(String, String)>,
    body: Body,
) -> StatusCode {
    let Some(uploads) = &app.shared.uploads else {
        return StatusCode::NOT_FOUND;
    };
    let issued = uploads.tickets.lock().unwrap().get(&ticket).cloned();
    let Some((server, artifact)) = issued.filter(|_| token == uploads.token) else {
        return StatusCode::NOT_FOUND;
    };
    // The body goes to a temporary file first, so a broken PUT never replaces a whole one.
    let part = uploads.parts.fetch_add(1, Ordering::Relaxed);
    let partial = uploads.dir.join(format!(".part-{part}"));
    let path = uploads.dir.join(file_name(&ticket, &server, &artifact));
    let written = match write(&partial, body).await {
        Ok(written) => tokio::fs::rename(&partial, &path).await.map(|()| written),
        Err(e) => Err(e),
    };
    let Ok((size_bytes, sha256)) = written else {
        let _ = tokio::fs::remove_file(&partial).await;
        return StatusCode::INTERNAL_SERVER_ERROR;
    };
    let _ = uploads.events.send(BrokerEvent::Uploaded {
        server,
        artifact,
        size_bytes,
        sha256,
        path,
    });
    StatusCode::OK
}

/// Streams `body` into a new file at `path`.
/// Returns its size in bytes and its SHA-256 as lower-case hex.
async fn write(path: &Path, body: Body) -> io::Result<(u64, String)> {
    let mut file = tokio::fs::File::create(path).await?;
    let mut sha = Context::new(&SHA256);
    let mut size = 0;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(io::Error::other)?;
        sha.update(&chunk);
        size += chunk.len() as u64;
        file.write_all(&chunk).await?;
    }
    // A tokio file writes in the background. Flushing waits until all of it is written.
    file.flush().await?;
    let hex = sha
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((size, hex))
}

/// `<ticket>-<server>-<artifact>`, with every character outside `A-Z a-z 0-9 . _ -`
/// replaced by `_`. It starts with the ticket number, so it is never `.` or `..`.
fn file_name(ticket: &str, server: &str, artifact: &str) -> String {
    format!("{ticket}-{server}-{artifact}")
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}
