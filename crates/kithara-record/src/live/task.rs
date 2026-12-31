use std::num::NonZeroU64;

use kithara_bufpool::{RingCons, SampleBuffer};
use kithara_output::{Drain, LiveConsumer, LiveIntakeControl, LiveReceiver};
use kithara_pcm_intake::{MarkerReader, STEREO_CHANNELS, is_stereo_channels, pop_stereo_scratch};
use kithara_platform::{
    CancelToken,
    sync::{Arc, atomic::Ordering},
};
use kithara_signal::AudioSpec;
use kithara_worker::{Task, TickResult};

use super::{
    LiveRecordingReport,
    recorder::{Control, PartCommitted, PartCommittedCallback},
};
use crate::{
    LiveRecordingConfig, LiveRecordingError, PartSinkFactory, RecordingConfig, RecordingCore,
};

pub(super) struct RecordingTask<F: PartSinkFactory> {
    receiver: LiveReceiver<RingCons<SampleBuffer>, SampleBuffer, MarkerReader>,
    recording: Recording<F>,
}

struct Recording<F: PartSinkFactory> {
    control: Arc<Control>,
    cancel: CancelToken,
    factory: F,
    core: Option<RecordingCore<F::Sink>>,
    on_part_committed: Option<PartCommittedCallback>,
    rotation_frames: Option<NonZeroU64>,
    config: RecordingConfig,
    committed_bytes: u64,
    part_frames: u64,
    parts: u64,
    buffer_frames: usize,
    generation_capacity: usize,
}

impl<F> RecordingTask<F>
where
    F: PartSinkFactory,
{
    pub(super) fn new<S>(
        config: LiveRecordingConfig<F, S>,
        receiver: LiveReceiver<RingCons<SampleBuffer>, SampleBuffer, MarkerReader>,
        control: Arc<Control>,
        cancel: CancelToken,
    ) -> Self {
        let recording = Recording {
            control,
            cancel,
            factory: config.factory,
            core: None,
            on_part_committed: config.on_part_committed,
            rotation_frames: config.rotation_frames,
            config: config.recording,
            committed_bytes: 0,
            part_frames: 0,
            parts: 0,
            buffer_frames: config.buffer_frames.get(),
            generation_capacity: config.generation_capacity.get(),
        };
        Self {
            receiver,
            recording,
        }
    }
}

impl<F: PartSinkFactory> Recording<F> {
    fn fail(&mut self, error: LiveRecordingError) -> TickResult {
        self.control.intake.finish();
        self.core.take();
        self.publish(Err(error));
        TickResult::Done
    }

    fn finish_part(&mut self) -> Result<(), LiveRecordingError> {
        if self.part_frames == 0 {
            return Ok(());
        }
        if self.cancel.is_cancelled() {
            return Err(LiveRecordingError::Cancelled);
        }
        let part = self.next_part()?;
        let Some(core) = self.core.take() else {
            return Err(LiveRecordingError::FrameCountOverflow);
        };
        let (_output, part_bytes) = core
            .finish_with_len()
            .map_err(|source| LiveRecordingError::part(part, source))?;
        let part_index = self.parts;
        let part_frames = self.part_frames;
        self.parts = part;
        self.part_frames = 0;
        self.committed_bytes = self.committed_bytes.saturating_add(part_bytes);
        self.control.parts.store(self.parts, Ordering::Release);
        self.control
            .bytes_written
            .store(self.committed_bytes, Ordering::Release);
        if let Some(callback) = &self.on_part_committed {
            callback(PartCommitted {
                part: part_index,
                frames: part_frames,
                bytes: part_bytes,
            });
        }
        Ok(())
    }

    fn next_part(&self) -> Result<u64, LiveRecordingError> {
        self.parts
            .checked_add(1)
            .ok_or(LiveRecordingError::FrameCountOverflow)
    }

    fn open_part(&mut self, part: u64) -> Result<&mut RecordingCore<F::Sink>, LiveRecordingError> {
        match &mut self.core {
            Some(core) => Ok(core),
            slot @ None => {
                let sink =
                    self.factory
                        .open(part)
                        .map_err(|source| LiveRecordingError::OpenPart {
                            part,
                            source: Box::new(source),
                        })?;
                let core = RecordingCore::new(&self.config, sink, None)
                    .map_err(|source| LiveRecordingError::part(part, source))?;
                Ok(slot.insert(core))
            }
        }
    }

    fn publish(&self, result: Result<LiveRecordingReport, LiveRecordingError>) {
        let mut slot = self.control.result.lock();
        if slot.is_none() {
            *slot = Some(result);
        }
    }
}

impl<F: PartSinkFactory> LiveConsumer for Recording<F> {
    type Error = LiveRecordingError;

    fn boundary(&mut self, spec: Option<AudioSpec>) -> Result<(), Self::Error> {
        if let Some(spec) = spec
            && !is_stereo_channels(spec.channels())
        {
            return Err(LiveRecordingError::ChannelCount(spec.channels()));
        }
        self.finish_part()?;
        if let Some(spec) = spec {
            let rate = spec.sample_rate.get();
            self.config.set_sample_rate(rate);
            self.control.sample_rate.store(rate, Ordering::Release);
        }
        Ok(())
    }

    fn check(&self) -> Result<(), Self::Error> {
        if self.control.intake.is_generation_overflowed() {
            return Err(LiveRecordingError::GenerationQueueOverflow {
                capacity: self.generation_capacity,
            });
        }
        if self.control.overflowed.load(Ordering::Acquire) {
            return Err(LiveRecordingError::BufferOverflow {
                buffer_frames: self.buffer_frames,
            });
        }
        Ok(())
    }

    fn intake(&self) -> &LiveIntakeControl {
        &self.control.intake
    }

    fn limit(&self) -> Option<NonZeroU64> {
        self.rotation_frames
            .and_then(|rotation| NonZeroU64::new(rotation.get() - self.part_frames))
    }

    fn push(&mut self, samples: &[f32]) -> Result<(), Self::Error> {
        let frames = u64::try_from(samples.len() / STEREO_CHANNELS)
            .map_err(|_| LiveRecordingError::FrameCountOverflow)?;
        let part = self.next_part()?;
        let core = self.open_part(part)?;
        core.push(samples)
            .map_err(|source| LiveRecordingError::part(part, source))?;
        let bytes = core.bytes_written();
        self.control.bytes_written.store(
            self.committed_bytes.saturating_add(bytes),
            Ordering::Release,
        );
        self.part_frames = self
            .part_frames
            .checked_add(frames)
            .ok_or(LiveRecordingError::FrameCountOverflow)?;
        if self
            .rotation_frames
            .is_some_and(|rotation| self.part_frames == rotation.get())
        {
            self.finish_part()?;
        }
        Ok(())
    }
}

impl<F: PartSinkFactory> Task for RecordingTask<F> {
    fn on_cancel(&mut self) {
        self.recording.control.intake.finish();
        self.recording.core.take();
        self.recording.publish(Err(LiveRecordingError::Cancelled));
    }

    fn tick(&mut self) -> TickResult {
        let recording = &mut self.recording;
        match self.receiver.drain(recording, pop_stereo_scratch) {
            Err(error) => recording.fail(error),
            Ok(Drain::Progress) => TickResult::Progress,
            Ok(Drain::Finished) => {
                if let Err(error) = recording.finish_part() {
                    return recording.fail(error);
                }
                recording.publish(Ok(LiveRecordingReport {
                    frames: self.receiver.frames(),
                    parts: recording.parts,
                }));
                TickResult::Done
            }
            Ok(_) => TickResult::Waiting,
        }
    }
}
