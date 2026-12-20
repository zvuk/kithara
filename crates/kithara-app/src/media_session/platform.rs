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
#[cfg(not(target_os = "macos"))]
use tracing::warn;

#[cfg(not(target_os = "macos"))]
use super::bridge::{MediaAdapterError, ProjectedMediaState};
use super::bridge::{MediaSessionAdapter, MediaSessionBridge, UiWake};
use crate::engine::{EngineSnapshot, Envelope};

#[cfg(not(target_os = "macos"))]
struct NoopAdapter;

#[cfg(not(target_os = "macos"))]
impl MediaSessionAdapter for NoopAdapter {
    fn publish(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        Ok(())
    }

    fn shutdown(&mut self) -> Option<::kithara::platform::tokio::task::JoinHandle<()>> {
        None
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
        let adapter_cancel = cancel.child();
        let adapter: Box<dyn MediaSessionAdapter> = {
            #[cfg(target_os = "macos")]
            {
                Box::new(super::macos::MacOsMediaAdapter::new(
                    remote_tx,
                    adapter_cancel,
                ))
            }
            #[cfg(target_os = "linux")]
            match super::linux::LinuxMprisAdapter::new(remote_tx, adapter_cancel).await {
                Ok(a) => Box::new(a),
                Err(error) => {
                    warn!(%error, "Linux MPRIS adapter unavailable");
                    Box::new(NoopAdapter)
                }
            }
            #[cfg(target_os = "windows")]
            match super::windows::WindowsSmtcAdapter::new(remote_tx, adapter_cancel) {
                Ok(a) => Box::new(a),
                Err(error) => {
                    warn!(%error, "Windows SMTC adapter unavailable");
                    Box::new(NoopAdapter)
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
            {
                let _ = (adapter_cancel, remote_tx);
                Box::new(NoopAdapter)
            }
        };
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
