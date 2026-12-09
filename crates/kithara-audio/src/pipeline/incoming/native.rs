use kithara_decode::{DecodeError, DecodeResult, PrepareWait};
#[cfg(test)]
use kithara_platform::tokio::task::{spawn, spawn_blocking};
use kithara_platform::{
    sync::{Arc, mpsc},
    tokio::{
        runtime::Handle,
        select,
        sync::mpsc as requests,
        task::{spawn_blocking_on, spawn_on},
    },
};
use kithara_stream::{ReaderControl, WorkerWake};

use crate::pipeline::decode::{
    DecoderGeneration,
    transition::IncomingPrime,
    transition_promotion::preparation::{
        IncomingPreparationOwner, IncomingPreparationRequest, PreparedIncoming,
    },
};

pub(crate) type PreparationRequests = requests::Sender<IncomingPreparationRequest>;
pub(crate) type PreparationInbox = requests::Receiver<IncomingPreparationRequest>;

/// The owner submits one generation at a time, so one slot carries the request.
pub(crate) fn preparation_channel() -> (PreparationRequests, PreparationInbox) {
    requests::channel(1)
}

impl IncomingPreparationOwner {
    /// Returns a rejected generation for retirement by its owner.
    pub(crate) fn submit(&self, request: IncomingPreparationRequest) -> Option<DecoderGeneration> {
        self.requests
            .try_send(request)
            .err()
            .map(|error| error.into_inner().generation)
    }
}

impl IncomingPreparationRequest {
    fn is_abandoned(requested: &mut PreparationInbox) -> bool {
        match requested.try_recv() {
            Err(requests::error::TryRecvError::Empty) => false,
            Err(requests::error::TryRecvError::Disconnected) => true,
            Ok(_) => unreachable!("incoming preparation owns the only generation"),
        }
    }

    pub(crate) async fn prepare_on(
        mut self,
        runtime: &Handle,
        control: &ReaderControl,
        requested: &mut PreparationInbox,
    ) -> Option<DecodeResult<PreparedIncoming>> {
        let wait = if control.is_blocking() {
            PrepareWait::Poll
        } else {
            PrepareWait::Wait
        };
        loop {
            if Self::is_abandoned(requested) {
                return None;
            }
            let target = self.target;
            let prepared = match spawn_blocking_on(runtime, move || self.prepare(wait)).await {
                Ok(prepared) => prepared,
                Err(error) => return Some(Err(DecodeError::backend(error))),
            };
            if !matches!(prepared.outcome, Ok(IncomingPrime::WaitingForInput)) {
                return Some(Ok(prepared));
            }
            select! {
                biased;
                request = requested.recv() => {
                    assert!(request.is_none(), "incoming preparation owns the only generation");
                    return None;
                }
                () = control.wait_for_progress() => {}
            }
            self = Self {
                generation: prepared.generation,
                target,
            };
        }
    }
}

/// Builds the incoming generation on the blocking pool, then prepares each
/// submitted generation, parking on reader progress while input is missing.
pub(crate) fn spawn_preparation<B>(
    runtime: &Handle,
    control: &ReaderControl,
    build: B,
    mut requested: PreparationInbox,
    completed: mpsc::Sender<DecodeResult<PreparedIncoming>>,
    wake: Arc<dyn WorkerWake>,
) where
    B: FnOnce() -> DecodeResult<IncomingPreparationRequest> + Send + 'static,
{
    let blocking = runtime.clone();
    let control = control.clone();
    drop(spawn_on(runtime, async move {
        if IncomingPreparationRequest::is_abandoned(&mut requested) {
            return;
        }
        let mut request = match spawn_blocking_on(&blocking, build).await {
            Ok(result) => result,
            Err(error) => Err(DecodeError::backend(error)),
        };
        loop {
            let result = match request {
                Ok(request) => {
                    let Some(result) = request
                        .prepare_on(&blocking, &control, &mut requested)
                        .await
                    else {
                        return;
                    };
                    result
                }
                Err(error) => Err(error),
            };
            if completed.send(result).is_err() {
                return;
            }
            wake.wake();
            let Some(next) = requested.recv().await else {
                return;
            };
            request = Ok(next);
        }
    }));
}

/// Prepares every submitted generation on the ambient runtime's blocking pool.
#[cfg(test)]
pub(crate) fn serve_preparations(
    mut requested: PreparationInbox,
    completed: mpsc::Sender<DecodeResult<PreparedIncoming>>,
) {
    drop(spawn(async move {
        while let Some(request) = requested.recv().await {
            let result = spawn_blocking(move || request.prepare(PrepareWait::Wait))
                .await
                .map_err(DecodeError::backend);
            if completed.send(result).is_err() {
                return;
            }
        }
    }));
}
