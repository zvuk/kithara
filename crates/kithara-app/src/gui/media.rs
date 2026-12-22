use kithara::platform::{
    CancelToken,
    sync::Arc,
    tokio::{
        runtime::Handle,
        sync::{mpsc::UnboundedSender, watch},
        task::JoinHandle,
    },
};

use super::{FrontendError, frontend::Boot};
use crate::{
    engine::{Engine, EngineSnapshot, Envelope},
    media_session::{self, UiWake},
};

pub(super) struct Session {
    cancel: CancelToken,
    task: Option<JoinHandle<()>>,
    wake: UiWake,
    commands: UnboundedSender<Envelope>,
    snapshots: watch::Receiver<Arc<EngineSnapshot>>,
    snapshot_tx: watch::Sender<Arc<EngineSnapshot>>,
}

impl Session {
    pub(super) fn new(
        snapshot: Arc<EngineSnapshot>,
        commands: UnboundedSender<Envelope>,
        cancel: CancelToken,
    ) -> Self {
        let (snapshot_tx, snapshots) = watch::channel(snapshot);
        Self {
            cancel,
            task: None,
            wake: UiWake::new(),
            commands,
            snapshots,
            snapshot_tx,
        }
    }

    pub(super) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(super) fn finish(&mut self, runtime: &Handle) -> Result<(), FrontendError> {
        if let Some(task) = self.task.take() {
            runtime.block_on(task)?;
        }
        Ok(())
    }

    pub(super) fn mount(&self, mut boot: Boot) -> Boot {
        boot.ui_wake = self.wake.clone();
        boot
    }

    pub(super) fn snapshot_tx(&self) -> watch::Sender<Arc<EngineSnapshot>> {
        self.snapshot_tx.clone()
    }

    pub(super) fn start(&mut self, runtime: &Handle) {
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

pub(super) fn attach(engine: &mut Engine, tx: watch::Sender<Arc<EngineSnapshot>>) {
    engine.set_snapshot_tx(tx);
}
