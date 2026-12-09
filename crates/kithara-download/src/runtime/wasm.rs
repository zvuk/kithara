use kithara_platform::{
    SerialLane,
    sync::Arc,
    thread::{keep_worker_alive, spawn},
    tokio::{sync::mpsc, task},
};

use crate::{
    DownloaderConfig,
    downloader::{Downloader, DownloaderInner, RegisteredPeerEntry},
};

impl Downloader {
    /// Serial lane on the blocking pool; a wasm lane binds no runtime.
    pub(crate) fn lane(_config: &DownloaderConfig) -> SerialLane {
        SerialLane::default()
    }

    /// Runs the download loop on a dedicated Web Worker: the decoder blocks the engine worker in
    /// `wait_range` via `Atomics.wait`, so a `spawn_local` loop on that same worker would never be
    /// polled and its fetches would never complete the bytes the blocking read waits for.
    pub(crate) fn spawn_run(
        inner: Arc<DownloaderInner>,
        rx: mpsc::UnboundedReceiver<RegisteredPeerEntry>,
    ) {
        spawn(move || {
            keep_worker_alive();
            drop(task::spawn(Self::run(inner, rx)));
        });
    }
}
