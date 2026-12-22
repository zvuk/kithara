#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
mod desktop {
    use kithara::platform::{
        CancelToken,
        sync::Arc,
        tokio::{
            runtime::Handle,
            sync::{mpsc::UnboundedSender, watch},
            task::JoinHandle,
        },
    };

    use super::super::{FrontendError, frontend::Boot, wake::UiWake};
    use crate::{
        engine::{Engine, EngineSnapshot, Envelope},
        media_session,
    };

    pub(in crate::gui) struct Session {
        cancel: CancelToken,
        task: Option<JoinHandle<()>>,
        snapshots: watch::Receiver<Arc<EngineSnapshot>>,
        snapshot_tx: watch::Sender<Arc<EngineSnapshot>>,
        wake: UiWake,
        commands: UnboundedSender<Envelope>,
    }

    impl Session {
        pub(in crate::gui) fn new(
            snapshot: Arc<EngineSnapshot>,
            commands: UnboundedSender<Envelope>,
            cancel: CancelToken,
        ) -> Self {
            let (snapshot_tx, snapshots) = watch::channel(snapshot);
            Self {
                cancel,
                task: None,
                snapshots,
                snapshot_tx,
                wake: UiWake::new(),
                commands,
            }
        }

        pub(in crate::gui) fn cancel(&self) {
            self.cancel.cancel();
        }

        pub(in crate::gui) fn finish(&mut self, runtime: &Handle) -> Result<(), FrontendError> {
            if let Some(task) = self.task.take() {
                runtime.block_on(task)?;
            }
            Ok(())
        }

        pub(in crate::gui) fn mount(&self, mut boot: Boot) -> Boot {
            boot.ui_wake = self.wake.clone();
            boot
        }

        pub(in crate::gui) fn snapshot_tx(&self) -> watch::Sender<Arc<EngineSnapshot>> {
            self.snapshot_tx.clone()
        }

        pub(in crate::gui) fn start(&mut self, runtime: &Handle) {
            let _guard = runtime.enter();
            self.task = Some(media_session::spawn(
                self.snapshots.clone(),
                self.commands.clone(),
                self.wake.clone(),
                self.cancel.child(),
            ));
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.cancel();
        }
    }

    pub(in crate::gui) fn attach(engine: &mut Engine, tx: watch::Sender<Arc<EngineSnapshot>>) {
        engine.set_snapshot_tx(tx);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod desktop {
    use kithara::platform::{
        CancelToken,
        sync::Arc,
        tokio::{runtime::Handle, sync::mpsc::UnboundedSender},
    };

    use super::super::{FrontendError, frontend::Boot};
    use crate::engine::{Engine, EngineSnapshot, Envelope};

    pub(in crate::gui) struct Session;

    impl Session {
        pub(in crate::gui) fn new(
            _: Arc<EngineSnapshot>,
            _: UnboundedSender<Envelope>,
            _: CancelToken,
        ) -> Self {
            Self
        }

        pub(in crate::gui) fn cancel(&self) {}

        pub(in crate::gui) fn finish(&mut self, _: &Handle) -> Result<(), FrontendError> {
            Ok(())
        }

        pub(in crate::gui) fn mount(&self, boot: Boot) -> Boot {
            boot
        }

        pub(in crate::gui) fn snapshot_tx(&self) {}

        pub(in crate::gui) fn start(&mut self, _: &Handle) {}
    }

    pub(in crate::gui) fn attach(_: &mut Engine, (): ()) {}
}

pub(super) use desktop::{Session, attach};
