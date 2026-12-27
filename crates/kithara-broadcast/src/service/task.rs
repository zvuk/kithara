use kithara_bufpool::{RingCons, SampleBuffer};
use kithara_encode::{StreamBackend, StreamEncoder};
use kithara_output::{Drain, LiveConsumer};
use kithara_pcm_intake::{FormatQueue, is_stereo_channels, pop_stereo_scratch};
use kithara_platform::sync::{Arc, atomic::Ordering, mpsc::Sender};
use kithara_worker::{Task, TickResult};
use ringbuf::{HeapCons, traits::Observer};

use super::{Control, Counters, FormatChange};
use crate::{
    BroadcastResult,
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
    counters: Arc<Counters>,
    origin: Arc<Origin>,
    config: BroadcastConfig<S>,
    formats: FormatQueue<HeapCons<FormatChange>>,
    pcm: RingCons<SampleBuffer>,
    window: LiveWindow,
    completed: Option<Sender<()>>,
    encoder: Option<StreamEncoder>,
    encoder_delay_frames: Option<u32>,
    segmenter: Segmenter,
    counted_drops: u64,
    frames: u64,
    generation_capacity: usize,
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
        let generation_capacity = config.generation_capacity.get();
        let mut snapshot = window.snapshot();
        snapshot.encoder_delay_frames = encoder_delay_frames;
        origin.snapshot.store(Arc::new(snapshot));
        let stream = BroadcastStream {
            completed: Some(completed),
            config,
            control,
            counted_drops: 0,
            counters: Arc::new(Counters::default()),
            encoder: Some(encoder),
            encoder_delay_frames,
            formats: FormatQueue::new(formats),
            frames: 0,
            generation_capacity,
            origin,
            pcm,
            segmenter,
            window,
        };
        Ok(Self { scratch, stream })
    }

    pub(super) fn counters(&self) -> Arc<Counters> {
        Arc::clone(&self.stream.counters)
    }
}

impl<S: Send + Sync + 'static> BroadcastStream<S> {
    fn complete(&mut self) {
        if let Some(completed) = self.completed.take() {
            let _ = completed.send(());
        }
    }

    fn fail(&mut self, error: &dyn std::fmt::Display) -> TickResult {
        tracing::error!(%error, "the live packager stopped");
        self.origin.set_last_error(error.to_string());
        self.control.intake.finish();
        self.encoder.take();
        if let Some(segment) = self.segmenter.flush() {
            self.publish(segment);
        }
        self.window.finish();
        self.publish_snapshot();
        self.complete();
        TickResult::Done
    }

    fn finish(&mut self) -> BroadcastResult<()> {
        self.finish_encoder()?;
        if let Some(segment) = self.segmenter.flush() {
            self.publish(segment);
        }
        self.window.finish();
        self.publish_snapshot();
        Ok(())
    }

    fn finish_encoder(&mut self) -> BroadcastResult<()> {
        if let Some(encoder) = self.encoder.take() {
            for unit in encoder.finish()? {
                if let Some(segment) = self.segmenter.push(&unit)? {
                    self.publish(segment);
                }
            }
        }
        Ok(())
    }

    fn mark_drops(&mut self) {
        let total = self.control.dropped();
        let dropped = total.saturating_sub(self.counted_drops);
        self.counted_drops = total;
        if dropped == 0 {
            return;
        }
        self.counters.dropped.fetch_add(dropped, Ordering::Relaxed);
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

    fn publish(&mut self, segment: Segment) {
        self.window.push(segment);
        self.counters.segments.fetch_add(1, Ordering::Relaxed);
        self.publish_snapshot();
    }

    fn publish_snapshot(&self) {
        let mut snapshot = self.window.snapshot();
        snapshot.encoder_delay_frames = self.encoder_delay_frames;
        self.origin.snapshot.store(Arc::new(snapshot));
    }

    fn reconfigure(&mut self, change: FormatChange) -> BroadcastResult<()> {
        if !is_stereo_channels(change.spec.channels()) {
            return Err(crate::BroadcastError::LiveChannelCount {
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
    type Error = crate::BroadcastError;

    fn check(&self) -> BroadcastResult<()> {
        if self.control.intake.is_generation_overflowed() {
            return Err(crate::BroadcastError::GenerationQueueOverflow {
                capacity: self.generation_capacity,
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
            for unit in encoder.push(samples)? {
                if let Some(segment) = self.segmenter.push(&unit)? {
                    self.publish(segment);
                }
            }
        }
        let frames = u64::try_from(samples.len() / 2)
            .map_err(|_| crate::BroadcastError::CapacityOverflow)?;
        self.frames = self
            .frames
            .checked_add(frames)
            .ok_or(crate::BroadcastError::CapacityOverflow)?;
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
            Drain::Waiting => TickResult::Waiting,
            Drain::Finished => {
                if let Err(error) = stream.finish() {
                    return stream.fail(&error);
                }
                stream.complete();
                TickResult::Done
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara_bufpool::RingProd;
    use kithara_pcm_intake::ReconfigurePolicy;
    use kithara_platform::sync::mpsc;
    use kithara_signal::{AudioSpec, ChannelLayout};
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };
    use kithara_worker::{Worker, WorkerConfig};
    use ringbuf::{
        HeapProd, HeapRb,
        traits::{Producer, Split},
    };

    use super::*;
    use crate::{
        server::{self, Origin},
        window::PlaylistSnapshot,
    };

    struct Fixture {
        task: BroadcastTask<TestPools>,
        formats: HeapProd<FormatChange>,
        samples: RingProd<SampleBuffer>,
    }

    fn task() -> Fixture {
        let config = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools())
            .generation_capacity(NonZeroUsize::new(2).expect("capacity"))
            .build();
        let (samples, pcm) = config.pools.ring::<f32>(8_192).expect("test PCM ring");
        let scratch = config.pools.get_with_len::<f32>(8_192).expect("test scratch");
        let (formats, changes) = HeapRb::new(config.generation_capacity.get()).split();
        let (completed, _) = mpsc::channel();
        let origin = Arc::new(Origin::new(
            Arc::from(server::master_playlist(config.bit_rate)),
            PlaylistSnapshot::empty(),
        ));
        let task = BroadcastTask::new(
            config,
            pcm,
            changes,
            Arc::new(Control::default()),
            scratch,
            completed,
            origin,
        )
        .expect("test broadcast task");
        Fixture {
            task,
            formats,
            samples,
        }
    }

    #[kithara::test(native)]
    fn a_format_inside_one_block_splits_generations_without_losing_frames() {
        let Fixture {
            mut task,
            mut formats,
            mut samples,
        } = task();
        assert!(
            formats
                .try_push(FormatChange {
                    spec: AudioSpec::stereo(NonZeroU32::new(44_100).expect("test rate")),
                    frame: 1_025,
                })
                .is_ok()
        );
        assert_eq!(samples.push_slice(&vec![0.1; 8_192]), 8_192);
        task.stream.control.intake.finish();
        assert_eq!(task.tick(), TickResult::Done);
        assert!(task.stream.origin.last_error().is_none());
        assert_eq!(task.stream.frames, 4_096);
        let snapshot = task.stream.origin.snapshot.load();
        assert!(snapshot.is_finished);
        assert_eq!(snapshot.segments.len(), 2);
        assert_eq!(snapshot.segments[0].timescale, 48_000);
        assert_eq!(snapshot.segments[1].timescale, 44_100);
        assert!(!snapshot.segments[0].discontinuity);
        assert!(snapshot.segments[1].discontinuity);
        assert_eq!(task.stream.counters.dropped.load(Ordering::Acquire), 0);
    }

    #[kithara::test(native)]
    fn a_failed_format_stops_at_its_boundary_and_remains_pending_on_empty_input() {
        let Fixture {
            mut task,
            mut formats,
            mut samples,
        } = task();
        assert!(
            formats
                .try_push(FormatChange {
                    spec: AudioSpec::new(
                        ChannelLayout::unspecified(1),
                        NonZeroU32::new(44_100).expect("test rate")
                    ),
                    frame: 3,
                })
                .is_ok()
        );
        assert_eq!(samples.push_slice(&[0.1; 16]), 16);
        assert!(matches!(
            task.stream.drain(&mut task.scratch),
            Err(crate::BroadcastError::LiveChannelCount { channels: 1 })
        ));
        assert_eq!(task.stream.frames, 3);
        assert!(matches!(
            task.stream.drain(&mut task.scratch),
            Err(crate::BroadcastError::LiveChannelCount { channels: 1 })
        ));
        assert_eq!(task.stream.frames, 3);
    }

    #[kithara::test(native)]
    fn format_overflow_is_terminal_even_with_an_empty_pcm_ring() {
        let Fixture {
            mut task,
            mut formats,
            ..
        } = task();
        let intake = &task.stream.control.intake;
        for (rate, accepted) in [(44_100, true), (48_000, true), (32_000, false)] {
            let change = FormatChange {
                spec: AudioSpec::stereo(NonZeroU32::new(rate).expect("rate")),
                frame: 0,
            };
            assert_eq!(
                intake.reconfigure(&mut formats, change, ReconfigurePolicy::Finish),
                accepted
            );
        }
        assert!(matches!(
            task.stream.drain(&mut task.scratch),
            Err(crate::BroadcastError::GenerationQueueOverflow { capacity: 2 })
        ));
        assert_eq!(task.tick(), TickResult::Done);
        assert!(task.stream.origin.last_error().is_some());
        assert!(task.stream.origin.snapshot.load().is_finished);
    }
}
