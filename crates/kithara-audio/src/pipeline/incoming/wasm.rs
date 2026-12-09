use kithara_decode::{DecodeResult, PrepareWait};
#[cfg(test)]
use kithara_platform::thread;
use kithara_platform::{
    sync::{Arc, mpsc},
    tokio::{runtime::Handle, task::spawn_blocking_on},
};
use kithara_stream::{ReaderControl, WorkerWake};

use crate::pipeline::decode::{
    DecoderGeneration,
    transition_promotion::preparation::{
        IncomingPreparationOwner, IncomingPreparationRequest, PreparedIncoming,
    },
};

pub(crate) type PreparationRequests = mpsc::Sender<IncomingPreparationRequest>;
pub(crate) type PreparationInbox = mpsc::Receiver<IncomingPreparationRequest>;

pub(crate) fn preparation_channel() -> (PreparationRequests, PreparationInbox) {
    mpsc::channel()
}

impl IncomingPreparationOwner {
    /// Returns a rejected generation for retirement by its owner.
    pub(crate) fn submit(&self, request: IncomingPreparationRequest) -> Option<DecoderGeneration> {
        self.requests
            .send(request)
            .err()
            .map(|error| error.0.generation)
    }
}

/// Builds the incoming generation, then prepares each submitted generation
/// with blocking waits on one pool task.
pub(crate) fn spawn_preparation<B>(
    runtime: &Handle,
    _control: &ReaderControl,
    build: B,
    requested: PreparationInbox,
    completed: mpsc::Sender<DecodeResult<PreparedIncoming>>,
    wake: Arc<dyn WorkerWake>,
) where
    B: FnOnce() -> DecodeResult<IncomingPreparationRequest> + Send + 'static,
{
    drop(spawn_blocking_on(runtime, move || {
        if completed
            .send(build().map(|request| request.prepare(PrepareWait::Wait)))
            .is_err()
        {
            return;
        }
        wake.wake();
        while let Ok(request) = requested.recv() {
            if completed
                .send(Ok(request.prepare(PrepareWait::Wait)))
                .is_err()
            {
                return;
            }
            wake.wake();
        }
    }));
}

/// Prepares every submitted generation on a dedicated thread.
#[cfg(test)]
pub(crate) fn serve_preparations(
    requested: PreparationInbox,
    completed: mpsc::Sender<DecodeResult<PreparedIncoming>>,
) {
    drop(thread::spawn(move || {
        while let Ok(request) = requested.recv() {
            if completed
                .send(Ok(request.prepare(PrepareWait::Wait)))
                .is_err()
            {
                return;
            }
        }
    }));
}
