use std::{
    num::NonZeroUsize,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
};

use kithara_beat::{
    BeatDetectError, BeatDetector, BeatError, BeatThis, PreparedMelWindow, RawBeats,
};
use kithara_bufpool::{HasPool, SampleBuffer};
use kithara_platform::{sync::Arc, time::Instant};
use kithara_worker::{
    Dispatcher, DispatcherConfig, Task, TaskConfig, TaskHandle, TickResult, Wake, Worker,
    WorkerConfig,
};

mod consts {
    use kithara_platform::time::Duration;

    /// How long a partial batch waits for the chunks that would fill it.
    pub(super) const COALESCE_WINDOW: Duration = Duration::from_millis(3);
    /// Queued chunks per batch slot, so a caller is not blocked by one busy batch.
    pub(super) const QUEUE_DEPTH_PER_BATCH_SLOT: usize = 4;
    /// Queue depth floor, so a small batch size still absorbs a whole window.
    pub(super) const MIN_QUEUE_DEPTH: usize = 8;
    /// Maximum supported GPU batch size.
    pub(super) const MAX_BATCH_SIZE: usize = 64;
}

/// What the scheduler hands back for one submitted chunk. A batch fails as a
/// whole, so the refusal reaches every waiting chunk as its rendered reason.
type BatchReply = Result<(SampleBuffer, SampleBuffer), String>;

/// The detector contract states a failure as [`BeatDetectError`]; the model
/// states it as [`BeatError`]. This is the owner's own rendering.
fn detect_error(error: BeatError) -> BeatDetectError {
    BeatDetectError::Detect {
        reason: error.to_string(),
    }
}

struct BatchItem {
    samples: SampleBuffer,
    reply: SyncSender<BatchReply>,
}

struct BatchTask<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    model: Arc<BeatThis<S>>,
    receiver: Receiver<BatchItem>,
    max_batch_size: NonZeroUsize,
    #[cfg(test)]
    observed_batches: Option<mpsc::Sender<usize>>,
}

impl<S> Task for BatchTask<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn tick(&mut self) -> TickResult {
        let first = match self.receiver.try_recv() {
            Ok(item) => item,
            Err(TryRecvError::Empty) => return TickResult::UpstreamPending,
            Err(TryRecvError::Disconnected) => return TickResult::Done,
        };
        let mut items: Vec<BatchItem> = Vec::with_capacity(self.max_batch_size.get());
        items.push(first);
        let deadline = Instant::now() + consts::COALESCE_WINDOW;
        while items.len() < self.max_batch_size.get() {
            let next = match self.receiver.try_recv() {
                Ok(item) => Some(item),
                Err(TryRecvError::Disconnected) => None,
                Err(TryRecvError::Empty) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        None
                    } else {
                        match self.receiver.recv_timeout(remaining) {
                            Ok(item) => Some(item),
                            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
                        }
                    }
                }
            };
            match next {
                Some(item) => items.push(item),
                None => break,
            }
        }
        #[cfg(test)]
        if let Some(observer) = &self.observed_batches {
            observer.send(items.len()).ok();
        }
        dispatch(&self.model, &items);
        TickResult::Progress
    }
}

/// One `beat_this` model behind a bounded queue and a single scheduler dispatcher.
///
/// Mel preparation and logit decoding stay on the calling thread, so several
/// analysis passes prepare in parallel. Only the model run is serialized, and
/// it runs on chunks gathered from every caller at once.
pub(super) struct BatchBeatDetector<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    model: Arc<BeatThis<S>>,
    sender: Option<SyncSender<BatchItem>>,
    wake: Wake,
    dispatcher: Dispatcher,
    _handle: TaskHandle,
    _worker: Worker,
}

impl<S> BatchBeatDetector<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    /// # Errors
    ///
    /// Returns [`BeatDetectError::Init`] when the scheduler task cannot start.
    pub(super) fn new(
        model: Arc<BeatThis<S>>,
        max_batch_size: NonZeroUsize,
    ) -> Result<Self, BeatDetectError> {
        Self::build_with_observer(
            model,
            max_batch_size,
            #[cfg(test)]
            None,
        )
    }

    fn build_with_observer(
        model: Arc<BeatThis<S>>,
        max_batch_size: NonZeroUsize,
        #[cfg(test)] observed_batches: Option<mpsc::Sender<usize>>,
    ) -> Result<Self, BeatDetectError> {
        if max_batch_size.get() > consts::MAX_BATCH_SIZE {
            return Err(BeatDetectError::Init {
                reason: format!(
                    "CUDA batch size {} exceeds maximum {}",
                    max_batch_size.get(),
                    consts::MAX_BATCH_SIZE
                ),
            });
        }
        let depth = max_batch_size
            .get()
            .saturating_mul(consts::QUEUE_DEPTH_PER_BATCH_SLOT)
            .max(consts::MIN_QUEUE_DEPTH);
        let (sender, receiver) = mpsc::sync_channel(depth);
        let worker = Worker::new(WorkerConfig::new());
        let dispatcher = worker.dispatcher(
            DispatcherConfig::builder()
                .name("kithara-beat-batch")
                .idle_timeout(consts::COALESCE_WINDOW)
                .wait_timeout(consts::COALESCE_WINDOW)
                .build(),
        );
        let wake = dispatcher.wake_handle();
        let scheduled = Arc::clone(&model);
        let pending =
            dispatcher
                .reserve(TaskConfig::new())
                .map_err(|error| BeatDetectError::Init {
                    reason: error.to_string(),
                })?;
        let handle = pending
            .start(move |_| BatchTask {
                model: scheduled,
                receiver,
                max_batch_size,
                #[cfg(test)]
                observed_batches,
            })
            .map_err(|error| BeatDetectError::Init {
                reason: error.to_string(),
            })?;
        Ok(Self {
            model,
            sender: Some(sender),
            wake,
            dispatcher,
            _handle: handle,
            _worker: worker,
        })
    }
    fn submit_prepared(&self, prepared: PreparedMelWindow) -> Result<RawBeats, BeatDetectError> {
        let (layout, chunks) = prepared.split();
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| BeatDetectError::Detect {
                reason: "beat batch scheduler is shut down".into(),
            })?;
        let mut replies: Vec<Receiver<BatchReply>> = Vec::with_capacity(chunks.len());
        for samples in chunks {
            let (reply, received) = mpsc::sync_channel(1);
            sender
                .send(BatchItem { samples, reply })
                .map_err(|_| BeatDetectError::Detect {
                    reason: "beat batch scheduler stopped".into(),
                })?;
            self.wake.wake();
            replies.push(received);
        }
        let mut logits: Vec<(SampleBuffer, SampleBuffer)> = Vec::with_capacity(replies.len());
        for reply in replies {
            let pair = reply.recv().map_err(|_| BeatDetectError::Detect {
                reason: "beat batch scheduler dropped a chunk reply".into(),
            })?;
            logits.push(pair.map_err(|reason| BeatDetectError::Detect { reason })?);
        }
        self.model
            .decode_chunk_logits(&layout, &logits)
            .map_err(detect_error)
    }
}

impl<S> BeatDetector for BatchBeatDetector<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn detect(&self, mono_window: &[f32]) -> Result<RawBeats, BeatDetectError> {
        let prepared = self
            .model
            .prepare_mel_chunks(mono_window)
            .map_err(detect_error)?;
        self.submit_prepared(prepared)
    }
}

impl<S> Drop for BatchBeatDetector<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.sender = None;
        self.wake.wake();
        self.dispatcher.shutdown();
    }
}

/// Run one batch and answer every chunk it produced. A chunk the batch left
/// unanswered is released by the dropped reply sender, so no caller waits.
fn dispatch<S>(model: &BeatThis<S>, items: &[BatchItem])
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    let slices: Vec<&[f32]> = items.iter().map(|item| &item.samples[..]).collect();
    match model.predict_chunk_batch(&slices) {
        Ok(logits) => {
            for (item, pair) in items.iter().zip(logits) {
                item.reply.send(Ok(pair)).ok();
            }
        }
        Err(error) => {
            let reason = error.to_string();
            for item in items {
                item.reply.send(Err(reason.clone())).ok();
            }
        }
    }
}

#[cfg(all(test, feature = "beat-nn-small"))]
mod tests {
    use std::{sync::Barrier, thread};

    use kithara_beat::{BEAT_MODEL_BYTES, BeatConfig, MEL_MODEL_BYTES};
    use kithara_test_fixtures::analysis_beat_fixtures::nn_tone;
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;

    fn shifted_signal(base: &[f32], offset: usize, scale: f32) -> Vec<f32> {
        let mut out = vec![0.0_f32; base.len()];
        for (i, sample) in out.iter_mut().enumerate() {
            *sample = base[(i + offset) % base.len()] * scale;
        }
        out
    }

    #[kithara::test(native)]
    fn concurrent_windows_share_one_batched_detector(nn_tone: Vec<f32>) {
        const THREADS: usize = 4;
        let pools = pools();
        let model = BeatThis::builder()
            .mel_model(MEL_MODEL_BYTES)
            .beat_model(BEAT_MODEL_BYTES)
            .pools(pools.clone())
            .config(BeatConfig::default())
            .build()
            .expect("the embedded models load");
        let signals: Vec<Vec<f32>> = (0..THREADS)
            .map(|idx| {
                let scale = 1.0 - f32::from(u8::try_from(idx).expect("small index")) * 0.15;
                shifted_signal(&nn_tone, idx * 4_410, scale)
            })
            .collect();
        let expected: Vec<RawBeats> = signals
            .iter()
            .map(|pcm| model.detect(pcm).expect("a direct window detects"))
            .collect();
        assert!(
            expected.iter().any(|item| item != &expected[0]),
            "distinct inputs must yield distinguishable expected marks"
        );
        let (batch_tx, batch_rx) = mpsc::channel();
        let batched = Arc::new(
            BatchBeatDetector::build_with_observer(
                Arc::new(model),
                NonZeroUsize::new(THREADS).expect("batch size is non-zero"),
                Some(batch_tx),
            )
            .expect("the scheduler starts"),
        );
        let barrier = Arc::new(Barrier::new(THREADS));
        let workers: Vec<_> = signals
            .into_iter()
            .enumerate()
            .map(|(idx, pcm)| {
                let detector = Arc::clone(&batched);
                let gate = Arc::clone(&barrier);
                thread::spawn(move || {
                    let prepared = detector
                        .model
                        .prepare_mel_chunks(&pcm)
                        .expect("mel prepares");
                    gate.wait();
                    (
                        idx,
                        detector
                            .submit_prepared(prepared)
                            .expect("a batched window detects"),
                    )
                })
            })
            .collect();
        for worker in workers {
            let (idx, got) = worker.join().expect("a worker finishes");
            assert_eq!(
                got, expected[idx],
                "track {idx} batched beside others must match its own direct detection"
            );
        }
        drop(batched);
        let max_batch = batch_rx.into_iter().max().unwrap_or(0);
        assert!(
            max_batch >= 2,
            "concurrent callers must coalesce into a combined batch, got max={max_batch}"
        );
    }

    #[kithara::test(native)]
    fn oversized_batch_size_is_rejected() {
        let pools = pools();
        let model = BeatThis::builder()
            .mel_model(MEL_MODEL_BYTES)
            .beat_model(BEAT_MODEL_BYTES)
            .pools(pools)
            .config(BeatConfig::default())
            .build()
            .expect("the embedded models load");
        let oversized = NonZeroUsize::new(consts::MAX_BATCH_SIZE + 1).expect("non-zero");
        assert!(matches!(
            BatchBeatDetector::new(Arc::new(model), oversized),
            Err(BeatDetectError::Init { .. })
        ));
    }
}
