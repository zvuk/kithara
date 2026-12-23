use kithara::platform::{
    CancelToken,
    sync::Arc,
    tokio::{
        runtime::Handle,
        sync::{mpsc::UnboundedSender, watch},
        task::JoinHandle,
    },
};

use super::{FrontendError, desktop::LoopSpawner, frontend::Boot, wake::UiWake};
use crate::{
    engine::{AppCmd, Command, Engine, EngineSnapshot, Envelope},
    media_session,
};

pub(super) struct Session {
    cancel: CancelToken,
    task: Option<JoinHandle<()>>,
    snapshots: watch::Receiver<Arc<EngineSnapshot>>,
    snapshot_tx: watch::Sender<Arc<EngineSnapshot>>,
    wake: UiWake,
    commands: UnboundedSender<Envelope>,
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
            snapshots,
            snapshot_tx,
            wake: UiWake::new(),
            commands,
        }
    }

    pub(super) fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Asks the engine to shut down while this session still holds its sender.
    pub(super) fn shutdown_engine(&self) {
        self.commands
            .send(Envelope {
                command: Command::App(AppCmd::Shutdown),
                seq: 0,
            })
            .ok();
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

    pub(super) fn start(&mut self, runtime: &Handle, spawner: LoopSpawner) {
        let _guard = runtime.enter();
        self.task = Some(media_session::spawn(
            self.snapshots.clone(),
            self.commands.clone(),
            self.wake.clone(),
            self.cancel.child(),
            runtime.clone(),
            spawner,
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
