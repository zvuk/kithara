use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, RingProd, SampleBuffer};
use kithara_output::{LiveProducer, LiveSender};
use kithara_pcm_intake::{
    FormatChange, LiveIntakeControl, ReconfigurePolicy, STEREO_CHANNELS, is_stereo_channels,
    stereo_sample_capacities,
};
use kithara_platform::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use kithara_signal::{AudioSpec, ChannelLayout};
use kithara_worker::{Dispatcher, DispatcherConfig, TaskConfig, TaskHandle, Wake, Worker};
use ringbuf::{
    HeapProd, HeapRb,
    traits::{Observer, Producer, Split},
};

use super::task::RecordingTask;
use crate::{LiveRecordingConfig, LiveRecordingError, PartSinkFactory, consts};

/// Completed live-recording counts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct LiveRecordingReport {
    /// Total complete stereo frames committed across all parts.
    pub frames: u64,
    /// Number of independently playable parts committed.
    pub parts: u64,
}

type ResultSlot = Mutex<Option<Result<LiveRecordingReport, LiveRecordingError>>>;

/// One committed, independently playable recording part.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PartCommitted {
    pub part: u64,
    pub frames: u64,
    pub bytes: u64,
}

/// Callback invoked on the recorder worker after a part commits.
pub type PartCommittedCallback = Arc<dyn Fn(PartCommitted) + Send + Sync>;

/// Point-in-time live recorder counters and latches.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct LiveRecordingStatus {
    pub is_recording: bool,
    pub frames: u64,
    pub sample_rate: u32,
    pub parts: u64,
    pub bytes_written: u64,
    pub clipped: bool,
    pub overflowed: bool,
}

#[derive(Default)]
pub(super) struct Control {
    pub(super) cut_at: AtomicU64,
    pub(super) result: ResultSlot,
    pub(super) intake: LiveIntakeControl,
    pub(super) overflowed: AtomicBool,
    published_frames: AtomicU64,
    pending_cuts: AtomicU64,
    pre_gain_bits: AtomicU32,
    clipped: AtomicBool,
    pub(super) sample_rate: AtomicU32,
    pub(super) parts: AtomicU64,
    pub(super) bytes_written: AtomicU64,
}

impl Control {
    fn new(sample_rate: u32) -> Self {
        Self {
            cut_at: AtomicU64::new(consts::NO_CUT),
            pre_gain_bits: AtomicU32::new(1.0_f32.to_bits()),
            sample_rate: AtomicU32::new(sample_rate),
            ..Self::default()
        }
    }
}

/// Real-time recording endpoint. Pressure rejects the whole block.
pub type RecordingOutput = LiveSender<RecordingFeed>;

/// Record complete blocks with the current gain and pending cuts.
#[non_exhaustive]
pub struct RecordingFeed {
    control: Arc<Control>,
    wake: Wake,
}

impl RecordingFeed {
    fn overflow(&self) -> usize {
        self.control.overflowed.store(true, Ordering::Release);
        self.control.intake.stop_accepting();
        0
    }

    fn schedule_cut(&self, frame: u64) {
        if self.control.pending_cuts.load(Ordering::Acquire) > 0
            && self
                .control
                .cut_at
                .compare_exchange(consts::NO_CUT, frame, Ordering::Release, Ordering::Relaxed)
                .is_ok()
        {
            self.control.pending_cuts.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl LiveProducer for RecordingFeed {
    type Formats = HeapProd<FormatChange>;
    type Pcm = RingProd<SampleBuffer>;

    fn try_begin_write(&self, frames: usize) -> Option<impl Drop + '_> {
        self.control.intake.try_begin_write(frames)
    }

    fn try_begin_format(&self, current: AudioSpec, spec: AudioSpec) -> Option<impl Drop + '_> {
        let intake = &self.control.intake;
        intake.format_boundary(current, spec)?;
        intake.try_enter_write()
    }

    fn queue(&self, formats: &mut Self::Formats, frame: u64, spec: AudioSpec) -> bool {
        self.control.intake.reconfigure(
            formats,
            FormatChange { spec, frame },
            ReconfigurePolicy::StopAccepting,
        )
    }

    fn send(
        &self,
        pcm: &mut Self::Pcm,
        frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize {
        let Some(samples) = frames.checked_mul(STEREO_CHANNELS) else {
            return self.overflow();
        };
        let Some(end) = u64::try_from(frames)
            .ok()
            .and_then(|n| frame.checked_add(n))
        else {
            return self.overflow();
        };
        if left.len() < frames || right.len() < frames || pcm.vacant_len() < samples {
            return self.overflow();
        }

        self.schedule_cut(frame);
        let gain = f32::from_bits(self.control.pre_gain_bits.load(Ordering::Relaxed));
        let mut clipped = false;
        let pushed = pcm.push_iter(left[..frames].iter().zip(&right[..frames]).flat_map(
            |(&left, &right)| {
                let l = left * gain;
                let r = right * gain;
                clipped |= l.abs() >= 1.0 || r.abs() >= 1.0;
                [l, r]
            },
        ));
        if clipped {
            self.control.clipped.store(true, Ordering::Release);
        }
        if pushed != samples {
            return self.overflow();
        }
        self.control.published_frames.store(end, Ordering::Release);
        frames
    }

    fn finish(&self) {
        self.control.intake.finish();
        self.defer();
    }

    fn defer(&self) {
        self.wake.defer();
    }
}

/// Off-RT recording controls and completion observation.
#[non_exhaustive]
pub struct LiveRecordingHandle {
    control: Arc<Control>,
    dispatcher: Dispatcher,
    task: TaskHandle,
    wake: Wake,
    _worker: Worker,
}

impl LiveRecordingHandle {
    /// Request a part boundary before the next observable audio block.
    pub fn cut(&self) {
        if self.control.intake.is_accepting() {
            self.control.pending_cuts.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Set the linear gain applied before samples enter the PCM ring.
    ///
    /// Non-finite values are ignored. Negative values clamp to zero.
    pub fn set_pre_gain(&self, linear: f32) {
        if linear.is_finite() {
            self.control
                .pre_gain_bits
                .store(linear.max(0.0).to_bits(), Ordering::Relaxed);
        }
    }

    /// Linear pre-gain applied on the real-time path.
    #[must_use]
    pub fn pre_gain(&self) -> f32 {
        f32::from_bits(self.control.pre_gain_bits.load(Ordering::Relaxed))
    }

    /// Clear the latched clip indicator.
    pub fn clear_clip(&self) {
        self.control.clipped.store(false, Ordering::Release);
    }

    /// Snapshot of recorder counters and latches.
    #[must_use]
    pub fn status(&self) -> LiveRecordingStatus {
        LiveRecordingStatus {
            is_recording: self.control.intake.is_accepting(),
            frames: self.control.published_frames.load(Ordering::Acquire),
            sample_rate: self.control.sample_rate.load(Ordering::Acquire),
            parts: self.control.parts.load(Ordering::Acquire),
            bytes_written: self.control.bytes_written.load(Ordering::Acquire),
            clipped: self.control.clipped.load(Ordering::Acquire),
            overflowed: self.control.overflowed.load(Ordering::Acquire),
        }
    }

    /// Take the terminal result if the worker has already finished or failed.
    #[must_use]
    pub fn take_result(&self) -> Option<Result<LiveRecordingReport, LiveRecordingError>> {
        self.control.result.lock().take()
    }

    /// Stop accepting PCM and take the terminal result when it is ready.
    #[must_use]
    pub fn finish(&self) -> Option<Result<LiveRecordingReport, LiveRecordingError>> {
        self.control.intake.finish();
        self.wake.wake();
        self.control.result.lock().take()
    }
}

impl Drop for LiveRecordingHandle {
    fn drop(&mut self) {
        self.control.intake.stop_accepting();
        self.task.cancel();
        self.dispatcher.shutdown();
    }
}

/// Starts one bounded live-recorder worker and its RT endpoint.
pub struct LiveRecorder;

impl LiveRecorder {
    /// Start recording with the configured worker, pools, and part factory.
    ///
    /// # Errors
    /// Returns an invalid configuration or worker admission failure.
    pub fn start<F, S>(
        config: LiveRecordingConfig<F, S>,
    ) -> Result<(RecordingOutput, LiveRecordingHandle), LiveRecordingError>
    where
        F: PartSinkFactory,
        S: HasPool<f32> + Send + Sync + 'static,
    {
        let channels = config.recording.encode().channels;
        if !is_stereo_channels(channels) {
            return Err(LiveRecordingError::ChannelCount(channels));
        }
        let buffer_frames = config.buffer_frames.get();
        let (buffer_samples, tick_samples) =
            stereo_sample_capacities(buffer_frames, config.tick_frames.get())
                .ok_or(LiveRecordingError::CapacityOverflow)?;
        let scratch = config.pools.get_with_len::<f32>(tick_samples)?;
        let (pcm_tx, pcm_rx) = config.pools.ring::<f32>(buffer_samples)?;
        let (format_tx, format_rx) = HeapRb::new(config.generation_capacity.get()).split();
        let sample_rate = NonZeroU32::new(config.recording.encode().sample_rate)
            .ok_or(LiveRecordingError::InvalidSampleRate)?;
        let spec = AudioSpec::new(ChannelLayout::unspecified(channels), sample_rate);
        let worker = config.worker.clone();
        let dispatcher = worker.dispatcher(
            DispatcherConfig::builder()
                .name("kithara-record")
                .capacity(config.dispatcher_capacity)
                .fairness_yield_interval(config.fairness_yield_interval)
                .idle_timeout(config.idle_timeout)
                .slow_tick_threshold(config.slow_tick_threshold)
                .task_burst(config.task_burst)
                .wait_timeout(config.wait_timeout)
                .build(),
        );
        let wake = dispatcher.wake_handle();
        let control = Arc::new(Control::new(sample_rate.get()));
        let task_control = Arc::clone(&control);
        let task = dispatcher.register(
            TaskConfig::new()
                .with_max_compute_tasks(config.max_compute_tasks)
                .with_priority(config.priority),
            move |_| RecordingTask::new(config, pcm_rx, format_rx, task_control, scratch),
        )?;
        let output = RecordingOutput::new(
            RecordingFeed {
                control: Arc::clone(&control),
                wake: wake.clone(),
            },
            spec,
            pcm_tx,
            format_tx,
        );
        let handle = LiveRecordingHandle {
            control,
            dispatcher,
            task,
            wake,
            _worker: worker,
        };
        Ok((output, handle))
    }
}
