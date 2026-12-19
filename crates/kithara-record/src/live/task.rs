use std::num::NonZeroU64;

use kithara_bufpool::{RingCons, SampleBuffer};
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

pub(super) struct RecordingTask<F>
where
    F: PartSinkFactory,
{
    control: Arc<Control>,
    factory: F,
    formats: FormatQueue<HeapCons<FormatChange>>,
    pcm: RingCons<SampleBuffer>,
    core: Option<RecordingCore<F::Sink>>,
    rotation_frames: Option<NonZeroU64>,
    scratch: Option<SampleBuffer>,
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
        buffer_frames: usize,
        scratch: SampleBuffer,
    ) -> Self {
        let generation_capacity = config.generation_capacity.get();
        let rotation_frames = config.rotation_frames;
        let recording = config.recording;
        let factory = config.factory;
        let on_part_committed = config.on_part_committed;
        Self {
            buffer_frames,
            control,
            factory,
            formats: FormatQueue::new(formats),
            generation_capacity,
            pcm,
            rotation_frames,
            config: recording,
            core: None,
            frames: 0,
            part_frames: 0,
            parts: 0,
            committed_bytes: 0,
            on_part_committed,
            scratch: Some(scratch),
        }
    }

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

    fn clear_cut(&self, at: u64) {
        self.control
            .cut_at
            .compare_exchange(at, consts::NO_CUT, Ordering::AcqRel, Ordering::Relaxed)
            .ok();
    }

    fn fail(&mut self, error: LiveRecordingError) -> TickResult {
        self.control.intake.stop_accepting();
        self.core.take();
        self.publish(Err(error));
        TickResult::Done
    }

    fn finish_part(&mut self) -> Result<(), LiveRecordingError> {
        if self.part_frames == 0 {
            return Ok(());
        }
        let part = self
            .parts
            .checked_add(1)
            .ok_or(LiveRecordingError::FrameCountOverflow)?;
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

    fn open_part(&mut self) -> Result<(), LiveRecordingError> {
        if self.core.is_some() {
            return Ok(());
        }
        let part = self
            .parts
            .checked_add(1)
            .ok_or(LiveRecordingError::FrameCountOverflow)?;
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

    fn next_take(&mut self, pcm: &[f32], cut_at: u64) -> usize {
        let cut_bound = (cut_at != consts::NO_CUT).then(|| cut_at - self.frames);
        let rotation_bound = self
            .rotation_frames
            .map(|rotation| rotation.get() - self.part_frames);
        let bound = cut_bound
            .into_iter()
            .chain(rotation_bound)
            .min()
            .and_then(NonZeroU64::new);
        self.formats.next_span(pcm, self.frames, bound).len()
    }

    fn process(&mut self, samples: &[f32]) -> Result<(), LiveRecordingError> {
        let mut sample = 0;
        loop {
            if let Some(change) = self.formats.due_format(self.frames) {
                self.apply_format(change)?;
                continue;
            }
            let cut_at = self.control.cut_at.load(Ordering::Acquire);
            if cut_at != consts::NO_CUT && cut_at <= self.frames {
                self.clear_cut(cut_at);
                self.finish_part()?;
                continue;
            }
            if sample >= samples.len() {
                break;
            }
            let take = self.next_take(&samples[sample..], cut_at);
            self.push(&samples[sample..sample + take])?;
            sample += take;

            let cut_at = self.control.cut_at.load(Ordering::Acquire);
            if cut_at != consts::NO_CUT && cut_at == self.frames {
                self.clear_cut(cut_at);
                self.finish_part()?;
            } else if self
                .rotation_frames
                .is_some_and(|rotation| self.part_frames == rotation.get())
            {
                self.finish_part()?;
            }
        }
        Ok(())
    }

    fn publish(&self, result: Result<LiveRecordingReport, LiveRecordingError>) {
        let mut slot = self.control.result.lock();
        if slot.is_none() {
            *slot = Some(result);
        }
    }

    fn push(&mut self, samples: &[f32]) -> Result<(), LiveRecordingError> {
        let frames = u64::try_from(samples.len() / consts::STEREO)
            .map_err(|_| LiveRecordingError::FrameCountOverflow)?;
        self.open_part()?;
        let part = self
            .parts
            .checked_add(1)
            .ok_or(LiveRecordingError::FrameCountOverflow)?;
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
        Ok(())
    }
}

impl<F> Task for RecordingTask<F>
where
    F: PartSinkFactory,
{
    fn on_cancel(&mut self) {
        self.core.take();
        self.publish(Err(LiveRecordingError::Cancelled));
    }

    fn tick(&mut self) -> TickResult {
        if self.control.intake.is_generation_overflowed() {
            return self.fail(LiveRecordingError::GenerationQueueOverflow {
                capacity: self.generation_capacity,
            });
        }
        if self.control.overflowed.load(Ordering::Acquire) {
            return self.fail(LiveRecordingError::BufferOverflow {
                buffer_frames: self.buffer_frames,
            });
        }

        let Some(mut scratch) = self.scratch.take() else {
            return self.fail(LiveRecordingError::Cancelled);
        };
        let taken = pop_stereo_scratch(&mut self.pcm, &mut scratch);
        let processed = self.process(&scratch[..taken]);
        self.scratch = Some(scratch);
        if let Err(error) = processed {
            return self.fail(error);
        }

        if self.control.intake.is_finished(|| self.pcm.is_empty()) {
            if self.control.overflowed.load(Ordering::Acquire) {
                return self.fail(LiveRecordingError::BufferOverflow {
                    buffer_frames: self.buffer_frames,
                });
            }
            if let Err(error) = self.finish_part() {
                return self.fail(error);
            }
            self.publish(Ok(LiveRecordingReport {
                frames: self.frames,
                parts: self.parts,
            }));
            return TickResult::Done;
        }
        if taken > 0 {
            TickResult::Progress
        } else {
            TickResult::Waiting
        }
    }
}
