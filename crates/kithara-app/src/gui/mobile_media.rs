use kithara::platform::{
    CancelToken,
    sync::Arc,
    tokio::{runtime::Handle, sync::mpsc::UnboundedSender},
};

use super::{Boot, FrontendError};
use crate::engine::{Engine, EngineSnapshot, Envelope};

pub(super) struct Session;

impl Session {
    pub(super) fn new(
        _: Arc<EngineSnapshot>,
        _: UnboundedSender<Envelope>,
        _: CancelToken,
    ) -> Self {
        Self
    }

    pub(super) fn mount(&self, boot: Boot) -> Boot {
        boot
    }

    pub(super) fn snapshot_tx(&self) {}
    pub(super) fn start(&mut self, _: &Handle) {}
    pub(super) fn cancel(&self) {}

    pub(super) fn finish(&mut self, _: &Handle) -> Result<(), FrontendError> {
        Ok(())
    }
}

pub(super) fn attach(_: &mut Engine, (): ()) {}
