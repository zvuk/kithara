use kithara_platform::{
    SerialLane,
    sync::Arc,
    tokio::{sync::mpsc, task},
};

use crate::{
    DownloaderConfig,
    downloader::{Downloader, DownloaderInner, RegisteredPeerEntry},
};

impl Downloader {
    /// Serial lane bound to the configured Tokio runtime.
    pub(crate) fn lane(config: &DownloaderConfig) -> SerialLane {
        SerialLane::new(config.runtime.clone())
    }

    /// Runs the download loop on the configured Tokio runtime.
    pub(crate) fn spawn_run(
        inner: Arc<DownloaderInner>,
        rx: mpsc::UnboundedReceiver<RegisteredPeerEntry>,
    ) {
        let handle = inner.config.runtime.clone();
        task::spawn_on(&handle, Self::run(inner, rx));
    }
}
