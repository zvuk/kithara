use kithara::platform::{
    CancelToken,
    sync::Arc,
    tokio::{
        sync::{
            mpsc::{self, UnboundedSender},
            watch,
        },
        task::{self, JoinHandle},
    },
};

use super::bridge::{MediaSessionAdapter, MediaSessionBridge, UiWake};
use crate::engine::{EngineSnapshot, Envelope};

#[cfg(target_os = "macos")]
mod backend {
    use super::*;
    use crate::media_session::bridge::MediaRemoteEvent;

    pub(super) async fn make_adapter(
        remote_tx: UnboundedSender<MediaRemoteEvent>,
        cancel: CancelToken,
    ) -> Box<dyn MediaSessionAdapter> {
        Box::new(super::super::macos::MacOsMediaAdapter::new(
            remote_tx, cancel,
        ))
    }
}

#[cfg(target_os = "linux")]
mod backend {
    use tracing::warn;

    use super::*;
    use crate::media_session::bridge::{MediaAdapterError, MediaRemoteEvent, ProjectedMediaState};

    struct NoopAdapter;

    impl MediaSessionAdapter for NoopAdapter {
        fn publish(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
            Ok(())
        }

        fn shutdown(&mut self) -> Option<JoinHandle<()>> {
            None
        }
    }

    pub(super) async fn make_adapter(
        remote_tx: UnboundedSender<MediaRemoteEvent>,
        cancel: CancelToken,
    ) -> Box<dyn MediaSessionAdapter> {
        match super::super::linux::LinuxMprisAdapter::new(remote_tx, cancel).await {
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
    use crate::media_session::bridge::{MediaAdapterError, MediaRemoteEvent, ProjectedMediaState};

    struct NoopAdapter;

    impl MediaSessionAdapter for NoopAdapter {
        fn publish(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
            Ok(())
        }

        fn shutdown(&mut self) -> Option<JoinHandle<()>> {
            None
        }
    }

    pub(super) async fn make_adapter(
        remote_tx: UnboundedSender<MediaRemoteEvent>,
        cancel: CancelToken,
    ) -> Box<dyn MediaSessionAdapter> {
        match super::super::windows::WindowsSmtcAdapter::new(remote_tx, cancel) {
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
    use crate::media_session::bridge::{MediaAdapterError, MediaRemoteEvent, ProjectedMediaState};

    struct NoopAdapter;

    impl MediaSessionAdapter for NoopAdapter {
        fn publish(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
            Ok(())
        }

        fn shutdown(&mut self) -> Option<JoinHandle<()>> {
            None
        }
    }

    pub(super) async fn make_adapter(
        _remote_tx: UnboundedSender<MediaRemoteEvent>,
        _cancel: CancelToken,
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
) -> JoinHandle<()> {
    task::spawn(async move {
        let (remote_tx, remote_rx) = mpsc::unbounded_channel();
        let adapter = backend::make_adapter(remote_tx, cancel.child()).await;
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
