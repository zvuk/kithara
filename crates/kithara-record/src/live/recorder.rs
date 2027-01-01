use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, RingProd, SampleBuffer};
use kithara_output::{LiveIntakeControl, LiveProducer, LiveSender};
use kithara_pcm_intake::{
    MarkerWriter, STEREO_CHANNELS, is_stereo_channels, stereo_sample_capacities,
};
use kithara_platform::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use kithara_signal::{AudioSpec, ChannelLayout};
use kithara_worker::{Dispatcher, DispatcherConfig, TaskConfig, TaskHandle, Wake, Worker};
use ringbuf::traits::{Observer, Producer};

use super::task::RecordingTask;
use crate::{LiveRecordingConfig, LiveRecordingError, PartSinkFactory};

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

/// Point-in-time live recorder counters, peaks, and latches.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct LiveRecordingStatus {
    pub is_recording: bool,
    pub frames: u64,
    pub sample_rate: u32,
    pub parts: u64,
    pub bytes_written: u64,
    pub clipped: bool,
    pub overflowed: bool,
    /// Bounded linear post-gain peaks of the last accepted stereo block.
    pub peaks: [f32; 2],
}

#[derive(Default)]
pub(super) struct Control {
    pub(super) overflowed: AtomicBool,
    pub(super) sample_rate: AtomicU32,
    pub(super) bytes_written: AtomicU64,
    pub(super) parts: AtomicU64,
    pub(super) intake: LiveIntakeControl,
    pub(super) result: ResultSlot,
    clipped: AtomicBool,
    peaks: AtomicU64,
    pre_gain_bits: AtomicU32,
    pending_cuts: AtomicU64,
}

impl Control {
    fn new(sample_rate: u32) -> Self {
        Self {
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
        self.control.intake.finish();
        0
    }
}

impl LiveProducer for RecordingFeed {
    type Markers = MarkerWriter;
    type Pcm = RingProd<SampleBuffer>;

    fn defer(&self) {
        self.wake.defer();
    }

    fn intake(&self) -> &LiveIntakeControl {
        &self.control.intake
    }

    fn queue(markers: &mut Self::Markers, frame: u64, spec: AudioSpec) -> bool {
        markers.try_format(frame, spec).is_ok()
    }

    fn send(
        &self,
        pcm: &mut Self::Pcm,
        markers: &mut Self::Markers,
        frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize {
        let Some(samples) = frames.checked_mul(STEREO_CHANNELS) else {
            return self.overflow();
        };
        if u64::try_from(frames)
            .ok()
            .and_then(|n| frame.checked_add(n))
            .is_none()
        {
            return self.overflow();
        }
        if left.len() < frames || right.len() < frames || pcm.vacant_len() < samples {
            return self.overflow();
        }

        if self.control.pending_cuts.load(Ordering::Acquire) > 0 {
            if markers.try_split(frame).is_err() {
                return self.overflow();
            }
            self.control.pending_cuts.fetch_sub(1, Ordering::AcqRel);
        }
        let gain = f32::from_bits(self.control.pre_gain_bits.load(Ordering::Relaxed));
        let mut clipped = false;
        let mut peaks = [0.0_f32; STEREO_CHANNELS];
        let pushed = pcm.push_iter(left[..frames].iter().zip(&right[..frames]).flat_map(
            |(&left, &right)| {
                let gained = [left * gain, right * gain];
                clipped |= gained[0].abs() >= 1.0 || gained[1].abs() >= 1.0;
                peaks[0] = peaks[0].max(linear_peak(gained[0]));
                peaks[1] = peaks[1].max(linear_peak(gained[1]));
                gained
            },
        ));
        if clipped {
            self.control.clipped.store(true, Ordering::Release);
        }
        if pushed != samples {
            return self.overflow();
        }
        let [left, right] = peaks.map(f32::to_bits);
        self.control.peaks.store(
            (u64::from(left) << u32::BITS) | u64::from(right),
            Ordering::Release,
        );
        frames
    }
}

fn linear_peak(sample: f32) -> f32 {
    let magnitude = sample.abs();
    if magnitude.is_finite() {
        magnitude.min(1.0)
    } else {
        0.0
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

    /// Snapshot of recorder counters, peaks, and latches.
    #[must_use]
    pub fn status(&self) -> LiveRecordingStatus {
        let [l0, l1, l2, l3, r0, r1, r2, r3] =
            self.control.peaks.load(Ordering::Acquire).to_be_bytes();
        LiveRecordingStatus {
            is_recording: self.control.intake.is_accepting(),
            frames: self.control.intake.frames(),
            sample_rate: self.control.sample_rate.load(Ordering::Acquire),
            parts: self.control.parts.load(Ordering::Acquire),
            bytes_written: self.control.bytes_written.load(Ordering::Acquire),
            clipped: self.control.clipped.load(Ordering::Acquire),
            overflowed: self.control.overflowed.load(Ordering::Acquire),
            peaks: [
                f32::from_be_bytes([l0, l1, l2, l3]),
                f32::from_be_bytes([r0, r1, r2, r3]),
            ],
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
        let sizes = stereo_sample_capacities(buffer_frames, config.tick_frames.get())
            .ok_or(LiveRecordingError::CapacityOverflow)?;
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
        let (output, receiver) = RecordingOutput::channel(
            RecordingFeed {
                control: Arc::clone(&control),
                wake: wake.clone(),
            },
            spec,
            sizes,
            config.generation_capacity,
            |n| config.pools.ring::<f32>(n),
            |n| config.pools.get_with_len::<f32>(n),
            MarkerWriter::channel,
        )?;
        let task_control = Arc::clone(&control);
        let task = dispatcher.register(
            TaskConfig::new()
                .with_max_compute_tasks(config.max_compute_tasks)
                .with_priority(config.priority),
            move |context| {
                RecordingTask::new(config, receiver, task_control, context.token().clone())
            },
        )?;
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
