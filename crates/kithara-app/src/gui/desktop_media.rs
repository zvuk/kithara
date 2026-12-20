use kithara::platform::{
    CancelToken,
    sync::Arc,
    tokio::{
        runtime::Handle,
        sync::{mpsc::UnboundedSender, watch},
        task::JoinHandle,
    },
};

use super::{Boot, FrontendError};
use crate::{
    engine::{Engine, EngineSnapshot, Envelope},
    media_session::{self, UiWake},
};

pub(super) struct Session {
    snapshots: watch::Receiver<Arc<EngineSnapshot>>,
    snapshot_tx: watch::Sender<Arc<EngineSnapshot>>,
    commands: UnboundedSender<Envelope>,
    wake: UiWake,
    cancel: CancelToken,
    task: Option<JoinHandle<()>>,
}

impl Session {
    pub(super) fn new(
        snapshot: Arc<EngineSnapshot>,
        commands: UnboundedSender<Envelope>,
        cancel: CancelToken,
    ) -> Self {
        let (snapshot_tx, snapshots) = watch::channel(snapshot);
        Self {
            snapshots,
            snapshot_tx,
            commands,
            wake: UiWake::new(),
            cancel,
            task: None,
        }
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

    pub(super) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(super) fn finish(&mut self, runtime: &Handle) -> Result<(), FrontendError> {
        if let Some(task) = self.task.take() {
            runtime.block_on(task)?;
        }
        Ok(())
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
