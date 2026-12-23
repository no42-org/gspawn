/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Capture of the log lines a test provokes.

use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use tracing::Subscriber;
use tracing_subscriber::EnvFilter;

/// The log lines of one capture: of one thread from `Logs::subscriber`, or of every other
/// thread from `Logs::global`.
#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// The `info` lines of every thread of this test binary that has no subscriber of its own,
    /// from the first call on.
    pub(crate) fn global() -> &'static Logs {
        static LOGS: OnceLock<Logs> = OnceLock::new();
        LOGS.get_or_init(|| {
            let logs = Logs::default();
            tracing::subscriber::set_global_default(logs.writing(EnvFilter::new("info"))).unwrap();
            logs
        })
    }

    /// A subscriber that writes the lines `filter` lets through to these logs, without colors.
    /// Install it with `tracing::subscriber::set_default` for the lines of one thread.
    pub(crate) fn subscriber(&self, filter: EnvFilter) -> impl Subscriber + Send + Sync {
        // tracing caches per call site whether anyone listens. While one subscriber is the
        // only one alive, it asks the thread that reaches a call site first. A test on another
        // thread then caches "nobody", and this thread loses the line too. The global
        // subscriber lives as long as the binary, so this one is never the only one.
        Logs::global();
        self.writing(filter)
    }

    fn writing(&self, filter: EnvFilter) -> impl Subscriber + Send + Sync {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_env_filter(filter)
            .with_ansi(false)
            .finish()
    }

    /// Everything written so far.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}
