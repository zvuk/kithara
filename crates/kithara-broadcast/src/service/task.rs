use kithara_bufpool::{RingCons, SampleBuffer};
use kithara_encode::{EncodedAccessUnit, StreamBackend, StreamEncoder};
use kithara_output::{Drain, LiveConsumer, LiveIntakeControl, LiveReceiver};
use kithara_pcm_intake::{MarkerReader, is_stereo_channels};
use kithara_platform::sync::{Arc, atomic::Ordering, mpsc::Sender};
use kithara_signal::AudioSpec;
use kithara_worker::{Task, TickResult};
use ringbuf::traits::Consumer;

use super::feed::Control;
use crate::{
    BroadcastError, BroadcastResult,
    config::BroadcastConfig,
    segment::{Segment, Segmenter},
    server::Origin,
    window::LiveWindow,
};

pub(super) struct BroadcastTask<S> {
    stream: BroadcastStream<S>,
    receiver: LiveReceiver<RingCons<SampleBuffer>, SampleBuffer, MarkerReader>,
}

struct BroadcastStream<S> {
    control: Arc<Control>,
    origin: Arc<Origin>,
    config: BroadcastConfig<S>,
    window: LiveWindow,
    completed: Option<Sender<()>>,
    encoder: Option<StreamEncoder>,
    encoder_delay_frames: Option<u32>,
    has_pcm: bool,
    segmenter: Segmenter,
}

impl<S> BroadcastTask<S>
where
    S: Send + Sync + 'static,
{
    pub(super) fn new(
        config: BroadcastConfig<S>,
        receiver: LiveReceiver<RingCons<SampleBuffer>, SampleBuffer, MarkerReader>,
        control: Arc<Control>,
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
            window,
            completed: Some(completed),
            encoder: Some(encoder),
            encoder_delay_frames,
            has_pcm: false,
            segmenter,
        };
        Ok(Self { stream, receiver })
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

    fn finish_encoder(&mut self) -> BroadcastResult<()> {
        if self.has_pcm
            && let Some(encoder) = self.encoder.take()
        {
            self.has_pcm = false;
            self.package(encoder.finish()?)?;
        }
        Ok(())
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
        self.publish_snapshot();
        self.control.segments.fetch_add(1, Ordering::Release);
    }

    fn publish_snapshot(&self) {
        let mut snapshot = self.window.snapshot();
        snapshot.encoder_delay_frames = self.encoder_delay_frames;
        self.origin.snapshot.store(Arc::new(snapshot));
    }

    fn reconfigure(&mut self, spec: AudioSpec) -> BroadcastResult<()> {
        if !is_stereo_channels(spec.channels()) {
            return Err(BroadcastError::LiveChannelCount {
                channels: spec.channels(),
            });
        }
        self.finish_encoder()?;
        let config = self.config.with_sample_rate(spec.sample_rate.get());
        if let Some(segment) = self.segmenter.reconfigure(&config)? {
            self.publish(segment);
        }
        let encoder = Self::open_encoder(&config)?;
        self.encoder_delay_frames = encoder.encoder_delay_frames();
        self.encoder = Some(encoder);
        self.publish_snapshot();
        self.config = config;
        Ok(())
    }
}

impl<S: Send + Sync + 'static> LiveConsumer for BroadcastStream<S> {
    type Error = BroadcastError;

    fn boundary(&mut self, spec: Option<AudioSpec>) -> BroadcastResult<()> {
        if let Some(spec) = spec {
            return self.reconfigure(spec);
        }
        self.finish_encoder()?;
        if let Some(segment) = self.segmenter.mark_drop() {
            self.publish(segment);
        }
        Ok(())
    }

    fn check(&self) -> BroadcastResult<()> {
        if self.control.capacity_overflowed.load(Ordering::Acquire) {
            return Err(BroadcastError::CapacityOverflow);
        }
        if self.control.intake.is_generation_overflowed() {
            return Err(BroadcastError::GenerationQueueOverflow {
                capacity: self.config.generation_capacity.get(),
            });
        }
        Ok(())
    }

    fn intake(&self) -> &LiveIntakeControl {
        &self.control.intake
    }

    fn push(&mut self, samples: &[f32]) -> BroadcastResult<()> {
        let encoder = match &mut self.encoder {
            Some(encoder) => encoder,
            slot @ None => slot.insert(Self::open_encoder(&self.config)?),
        };
        let units = encoder.push(samples)?;
        self.has_pcm = true;
        self.package(units)
    }
}

impl<S: Send + Sync + 'static> Task for BroadcastTask<S> {
    fn on_cancel(&mut self) {
        self.stream.control.intake.finish();
        self.stream.encoder.take();
        self.stream.complete();
    }

    fn tick(&mut self) -> TickResult {
        let stream = &mut self.stream;
        let state = match self.receiver.drain(stream, Consumer::pop_slice) {
            Ok(state) => state,
            Err(error) => return stream.fail(&error),
        };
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
#[path = "task_tests.rs"]
mod tests;
