use std::num::NonZeroU64;

use kithara_bufpool::{RingCons, SampleBuffer};
use kithara_output::{Drain, LiveConsumer};
use kithara_pcm_intake::{FormatChange, FormatQueue, is_stereo_channels, pop_stereo_scratch};
use kithara_platform::sync::{Arc, atomic::Ordering};
use kithara_worker::{Task, TickResult};
use ringbuf::{HeapCons, traits::Observer};

use super::{
    LiveRecordingReport,
    recorder::{Control, PartCommitted, PartCommittedCallback},
};
use crate::{
    LiveRecordingConfig, LiveRecordingError, PartSinkFactory, RecordingConfig, RecordingCore,
    consts,
};

pub(super) struct RecordingTask<F: PartSinkFactory> {
    scratch: SampleBuffer,
    recording: Recording<F>,
}

struct Recording<F: PartSinkFactory> {
    control: Arc<Control>,
    factory: F,
    formats: FormatQueue<HeapCons<FormatChange>>,
    pcm: RingCons<SampleBuffer>,
    core: Option<RecordingCore<F::Sink>>,
    rotation_frames: Option<NonZeroU64>,
    config: RecordingConfig,
    frames: u64,
    part_frames: u64,
    parts: u64,
    committed_bytes: u64,
    on_part_committed: Option<PartCommittedCallback>,
    buffer_frames: usize,
    generation_capacity: usize,
}

impl<F> RecordingTask<F>
where
    F: PartSinkFactory,
{
    pub(super) fn new<S>(
        config: LiveRecordingConfig<F, S>,
        pcm: RingCons<SampleBuffer>,
        formats: HeapCons<FormatChange>,
        control: Arc<Control>,
        scratch: SampleBuffer,
    ) -> Self {
        let recording = Recording {
            control,
            factory: config.factory,
            formats: FormatQueue::new(formats),
            pcm,
            core: None,
            rotation_frames: config.rotation_frames,
            config: config.recording,
            frames: 0,
            part_frames: 0,
            parts: 0,
            committed_bytes: 0,
            on_part_committed: config.on_part_committed,
            buffer_frames: config.buffer_frames.get(),
            generation_capacity: config.generation_capacity.get(),
        };
        Self { scratch, recording }
    }
}

impl<F: PartSinkFactory> Recording<F> {
    fn apply_format(&mut self, change: FormatChange) -> Result<(), LiveRecordingError> {
        if !is_stereo_channels(change.spec.channels()) {
            return Err(LiveRecordingError::ChannelCount(change.spec.channels()));
        }
        self.finish_part()?;
        let sample_rate = change.spec.sample_rate.get();
        self.config.set_sample_rate(sample_rate);
        self.control
            .sample_rate
            .store(sample_rate, Ordering::Release);
        self.formats.clear();
        Ok(())
    }

    fn take_cut(&self) -> bool {
        let at = self.control.cut_at.load(Ordering::Acquire);
        at != consts::NO_CUT
            && at <= self.frames
            && self
                .control
                .cut_at
                .compare_exchange(at, consts::NO_CUT, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    }

    fn fail(&mut self, error: LiveRecordingError) -> TickResult {
        self.control.intake.stop_accepting();
        self.core.take();
        self.publish(Err(error));
        TickResult::Done
    }

    fn next_part(&self) -> Result<u64, LiveRecordingError> {
        self.parts
            .checked_add(1)
            .ok_or(LiveRecordingError::FrameCountOverflow)
    }

    fn finish_part(&mut self) -> Result<(), LiveRecordingError> {
        if self.part_frames == 0 {
            return Ok(());
        }
        let part = self.next_part()?;
        let Some(core) = self.core.take() else {
            return Err(LiveRecordingError::FrameCountOverflow);
        };
        let (_output, part_bytes) =
            core.finish_with_len()
                .map_err(|source| LiveRecordingError::Part {
                    part,
                    source: Box::new(source),
                })?;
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

    fn open_part(&mut self, part: u64) -> Result<(), LiveRecordingError> {
        if self.core.is_some() {
            return Ok(());
        }
        let sink = self
            .factory
            .open(part)
            .map_err(|source| LiveRecordingError::OpenPart {
                part,
                source: Box::new(source),
            })?;
        let core = RecordingCore::new(&self.config, sink, None).map_err(|source| {
            LiveRecordingError::Part {
                part,
                source: Box::new(source),
            }
        })?;
        self.core = Some(core);
        Ok(())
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

    fn pop(&mut self, scratch: &mut [f32]) -> usize {
        pop_stereo_scratch(&mut self.pcm, scratch)
    }

    fn is_finished(&self) -> bool {
        self.control.intake.is_finished(|| self.pcm.is_empty())
    }

    fn apply_boundary(&mut self) -> Result<bool, Self::Error> {
        if let Some(change) = self.formats.due_format(self.frames) {
            self.apply_format(change)?;
            return Ok(true);
        }
        if self.take_cut() {
            self.finish_part()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn next_span<'a>(&mut self, samples: &'a [f32]) -> &'a [f32] {
        let cut = self.control.cut_at.load(Ordering::Acquire);
        let cut_bound = (cut != consts::NO_CUT).then(|| cut.saturating_sub(self.frames));
        let rotation_bound = self
            .rotation_frames
            .map(|rotation| rotation.get() - self.part_frames);
        let bound = cut_bound.into_iter().chain(rotation_bound).min();
        if bound == Some(0) {
            return &[];
        }
        self.formats
            .next_span(samples, self.frames, bound.and_then(NonZeroU64::new))
    }

    fn push(&mut self, samples: &[f32]) -> Result<(), Self::Error> {
        let frames = u64::try_from(samples.len() / consts::STEREO)
            .map_err(|_| LiveRecordingError::FrameCountOverflow)?;
        let part = self.next_part()?;
        self.open_part(part)?;
        let core = self
            .core
            .as_mut()
            .ok_or(LiveRecordingError::FrameCountOverflow)?;
        core.push(samples)
            .map_err(|source| LiveRecordingError::Part {
                part,
                source: Box::new(source),
            })?;
        self.control.bytes_written.store(
            self.committed_bytes.saturating_add(core.bytes_written()),
            Ordering::Release,
        );
        self.frames = self
            .frames
            .checked_add(frames)
            .ok_or(LiveRecordingError::FrameCountOverflow)?;
        self.part_frames = self
            .part_frames
            .checked_add(frames)
            .ok_or(LiveRecordingError::FrameCountOverflow)?;
        if self.take_cut()
            || self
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
        self.recording.control.intake.stop_accepting();
        self.recording.core.take();
        self.recording.publish(Err(LiveRecordingError::Cancelled));
    }

    fn tick(&mut self) -> TickResult {
        let recording = &mut self.recording;
        match recording.drain(&mut self.scratch) {
            Err(error) => recording.fail(error),
            Ok(Drain::Progress) => TickResult::Progress,
            Ok(Drain::Waiting) => TickResult::Waiting,
            Ok(Drain::Finished) => {
                if let Err(error) = recording.finish_part() {
                    return recording.fail(error);
                }
                recording.publish(Ok(LiveRecordingReport {
                    frames: recording.frames,
                    parts: recording.parts,
                }));
                TickResult::Done
            }
        }
    }
}
