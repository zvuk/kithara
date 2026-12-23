use kithara::platform::{
    CancelToken,
    sync::Arc,
    tokio::{
        runtime::Handle,
        sync::{
            mpsc::{self, UnboundedSender},
            watch,
        },
        task::{self, JoinHandle},
    },
};

#[cfg(not(target_os = "macos"))]
use super::bridge::{MediaAdapterError, ProjectedMediaState};
use super::bridge::{MediaRemoteEvent, MediaSessionAdapter, MediaSessionBridge};
use crate::{
    engine::{EngineSnapshot, Envelope},
    gui::{LoopSpawner, wake::UiWake},
};

#[cfg(not(target_os = "macos"))]
struct NoopAdapter;

#[cfg(not(target_os = "macos"))]
impl MediaSessionAdapter for NoopAdapter {
    fn publish(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        Ok(())
    }

    fn shutdown(&mut self) -> Option<JoinHandle<()>> {
        None
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use super::*;

    pub(super) async fn make_adapter(
        remote_tx: UnboundedSender<MediaRemoteEvent>,
        _cancel: CancelToken,
        _runtime: Handle,
        _spawner: LoopSpawner,
    ) -> Box<dyn MediaSessionAdapter> {
        Box::new(super::super::macos::MacOsMediaAdapter::new(remote_tx))
    }
}

#[cfg(target_os = "linux")]
mod backend {
    use tracing::warn;

    use super::*;

    pub(super) async fn make_adapter(
        remote_tx: UnboundedSender<MediaRemoteEvent>,
        cancel: CancelToken,
        _runtime: Handle,
        spawner: LoopSpawner,
    ) -> Box<dyn MediaSessionAdapter> {
        match super::super::linux::LinuxMprisAdapter::new(remote_tx, cancel, spawner).await {
            Ok(a) => Box::new(a),
            Err(error) => {
                warn!(%error, "Linux MPRIS adapter unavailable");
                Box::new(NoopAdapter)
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod backend {
    use tracing::warn;

    use super::*;

    pub(super) async fn make_adapter(
        remote_tx: UnboundedSender<MediaRemoteEvent>,
        _cancel: CancelToken,
        _runtime: Handle,
        _spawner: LoopSpawner,
    ) -> Box<dyn MediaSessionAdapter> {
        match super::super::windows::WindowsSmtcAdapter::new(remote_tx) {
            Ok(a) => Box::new(a),
            Err(error) => {
                warn!(%error, "Windows SMTC adapter unavailable");
                Box::new(NoopAdapter)
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod backend {
    use super::*;

    pub(super) async fn make_adapter(
        _remote_tx: UnboundedSender<MediaRemoteEvent>,
        _cancel: CancelToken,
        _runtime: Handle,
        _spawner: LoopSpawner,
    ) -> Box<dyn MediaSessionAdapter> {
        Box::new(NoopAdapter)
    }
}

/// Starts the platform media-session bridge on the current Tokio runtime.
pub(crate) fn spawn(
    snapshots: watch::Receiver<Arc<EngineSnapshot>>,
    commands: UnboundedSender<Envelope>,
    ui_wake: UiWake,
    cancel: CancelToken,
    runtime: Handle,
    spawner: LoopSpawner,
) -> JoinHandle<()> {
    task::spawn(async move {
        let (remote_tx, remote_rx) = mpsc::unbounded_channel();
        let adapter = backend::make_adapter(remote_tx, cancel.child(), runtime, spawner).await;
        MediaSessionBridge::builder()
            .adapter(adapter)
            .snapshots(snapshots)
            .remote_rx(remote_rx)
            .commands(commands)
            .ui_wake(ui_wake)
            .cancel(cancel)
            .build()
            .run()
            .await;
    })
}
