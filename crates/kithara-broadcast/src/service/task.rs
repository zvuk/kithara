use kithara_bufpool::{RingCons, SampleBuffer};
use kithara_encode::{EncodedAccessUnit, StreamBackend, StreamEncoder};
use kithara_output::{Drain, LiveConsumer};
use kithara_pcm_intake::{
    FormatChange, FormatQueue, STEREO_CHANNELS, is_stereo_channels, pop_stereo_scratch,
};
use kithara_platform::sync::{Arc, atomic::Ordering, mpsc::Sender};
use kithara_worker::{Task, TickResult};
use ringbuf::{HeapCons, traits::Observer};

use super::feed::Control;
use crate::{
    BroadcastError, BroadcastResult,
    config::BroadcastConfig,
    segment::{Segment, Segmenter},
    server::Origin,
    window::LiveWindow,
};

pub(super) struct BroadcastTask<S> {
    scratch: SampleBuffer,
    stream: BroadcastStream<S>,
}

struct BroadcastStream<S> {
    control: Arc<Control>,
    origin: Arc<Origin>,
    config: BroadcastConfig<S>,
    formats: FormatQueue<HeapCons<FormatChange>>,
    pcm: RingCons<SampleBuffer>,
    window: LiveWindow,
    completed: Option<Sender<()>>,
    encoder: Option<StreamEncoder>,
    encoder_delay_frames: Option<u32>,
    segmenter: Segmenter,
    marked_drops: u64,
    frames: u64,
}

impl<S> BroadcastTask<S>
where
    S: Send + Sync + 'static,
{
    pub(super) fn new(
        config: BroadcastConfig<S>,
        pcm: RingCons<SampleBuffer>,
        formats: HeapCons<FormatChange>,
        control: Arc<Control>,
        scratch: SampleBuffer,
        completed: Sender<()>,
        origin: Arc<Origin>,
    ) -> BroadcastResult<Self> {
        let window = LiveWindow::new(&config)?;
        let encoder = BroadcastStream::open_encoder(&config)?;
        let encoder_delay_frames = encoder.encoder_delay_frames();
        let segmenter = Segmenter::new(&config)?;
        let mut snapshot = window.snapshot();
        snapshot.encoder_delay_frames = encoder_delay_frames;
        origin.snapshot.store(Arc::new(snapshot));
        let stream = BroadcastStream {
            control,
            origin,
            config,
            formats: FormatQueue::new(formats),
            pcm,
            window,
            completed: Some(completed),
            encoder: Some(encoder),
            encoder_delay_frames,
            segmenter,
            marked_drops: 0,
            frames: 0,
        };
        Ok(Self { scratch, stream })
    }
}

impl<S: Send + Sync + 'static> BroadcastStream<S> {
    fn complete(&mut self) {
        if let Some(completed) = self.completed.take()
            && completed.send(()).is_err()
        {
            tracing::debug!("the broadcast handle closed before completion");
        }
    }

    fn fail(&mut self, error: &BroadcastError) -> TickResult {
        tracing::error!(%error, "the live packager stopped");
        self.origin.set_last_error(error.to_string());
        self.control.intake.finish();
        self.encoder.take();
        self.finish_window()
    }

    fn finish_window(&mut self) -> TickResult {
        if let Some(segment) = self.segmenter.flush() {
            self.publish(segment);
        }
        self.window.finish();
        self.publish_snapshot();
        self.complete();
        TickResult::Done
    }

    fn finish_encoder(&mut self) -> BroadcastResult<()> {
        if let Some(encoder) = self.encoder.take() {
            self.package(encoder.finish()?)?;
        }
        Ok(())
    }

    fn mark_drops(&mut self) {
        let total = self.control.dropped();
        if total == self.marked_drops {
            return;
        }
        self.marked_drops = total;
        if let Some(segment) = self.segmenter.mark_drop() {
            self.publish(segment);
        }
    }

    fn open_encoder(config: &BroadcastConfig<S>) -> BroadcastResult<StreamEncoder> {
        Ok(StreamEncoder::builder()
            .backend(StreamBackend::Fdk)
            .sample_rate(config.sample_rate)
            .channels(config.channels)
            .bit_rate(config.bit_rate)
            .timescale(config.sample_rate)
            .build()?)
    }

    fn package(&mut self, units: Vec<EncodedAccessUnit>) -> BroadcastResult<()> {
        for unit in units {
            let Some(segment) = self.segmenter.push(&unit)? else {
                continue;
            };
            self.publish(segment);
        }
        Ok(())
    }

    fn publish(&mut self, segment: Segment) {
        self.window.push(segment);
        self.control.segments.fetch_add(1, Ordering::Relaxed);
        self.publish_snapshot();
    }

    fn publish_snapshot(&self) {
        let mut snapshot = self.window.snapshot();
        snapshot.encoder_delay_frames = self.encoder_delay_frames;
        self.origin.snapshot.store(Arc::new(snapshot));
    }

    fn reconfigure(&mut self, change: FormatChange) -> BroadcastResult<()> {
        if !is_stereo_channels(change.spec.channels()) {
            return Err(BroadcastError::LiveChannelCount {
                channels: change.spec.channels(),
            });
        }
        self.finish_encoder()?;
        let config = self.config.with_sample_rate(change.spec.sample_rate.get());
        if let Some(segment) = self.segmenter.reconfigure(&config)? {
            self.publish(segment);
        }
        let encoder = Self::open_encoder(&config)?;
        self.encoder_delay_frames = encoder.encoder_delay_frames();
        self.encoder = Some(encoder);
        self.publish_snapshot();
        self.config = config;
        self.formats.clear();
        Ok(())
    }
}

impl<S: Send + Sync + 'static> LiveConsumer for BroadcastStream<S> {
    type Error = BroadcastError;

    fn check(&self) -> BroadcastResult<()> {
        if self.control.intake.is_generation_overflowed() {
            return Err(BroadcastError::GenerationQueueOverflow {
                capacity: self.config.generation_capacity.get(),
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

    fn apply_boundary(&mut self) -> BroadcastResult<bool> {
        let Some(change) = self.formats.due_format(self.frames) else {
            return Ok(false);
        };
        self.reconfigure(change)?;
        Ok(true)
    }

    fn next_span<'a>(&mut self, samples: &'a [f32]) -> &'a [f32] {
        self.formats.next_span(samples, self.frames, None)
    }

    fn push(&mut self, samples: &[f32]) -> BroadcastResult<()> {
        if let Some(encoder) = self.encoder.as_mut() {
            let units = encoder.push(samples)?;
            self.package(units)?;
        }
        let frames = u64::try_from(samples.len() / STEREO_CHANNELS)
            .map_err(|_| BroadcastError::CapacityOverflow)?;
        self.frames = self
            .frames
            .checked_add(frames)
            .ok_or(BroadcastError::CapacityOverflow)?;
        Ok(())
    }
}

impl<S: Send + Sync + 'static> Task for BroadcastTask<S> {
    fn on_cancel(&mut self) {
        self.stream.control.intake.stop_accepting();
        self.stream.encoder.take();
        self.stream.complete();
    }

    fn tick(&mut self) -> TickResult {
        let stream = &mut self.stream;
        let state = match stream.drain(&mut self.scratch) {
            Ok(state) => state,
            Err(error) => return stream.fail(&error),
        };
        stream.mark_drops();
        match state {
            Drain::Progress => TickResult::Progress,
            Drain::Finished => {
                if let Err(error) = stream.finish_encoder() {
                    return stream.fail(&error);
                }
                stream.finish_window()
            }
            _ => TickResult::Waiting,
        }
    }
}

#[cfg(test)]
mod tests;
