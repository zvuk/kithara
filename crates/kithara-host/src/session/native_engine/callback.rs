use std::num::NonZeroU32;

use bevy_platform::time::Instant;
use firewheel::{backend::BackendProcessInfo, cpal::cpal, node::StreamStatus};
use kithara_platform::time::Duration;
use num_traits::AsPrimitive;
use ringbuf::{HeapCons, traits::Consumer};

use crate::session::processor::SessionProcessor;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CallbackOutcome {
    pub(super) inferred_underflow: bool,
    pub(super) inferred_dropped_frames: u64,
}

pub(super) struct OutputCallback {
    processor: Option<SessionProcessor>,
    incoming: HeapCons<SessionProcessor>,
    channels: usize,
    rate: NonZeroU32,
    processed_frames: u64,
    previous: Option<Instant>,
    predicted: Duration,
}

impl OutputCallback {
    pub(super) fn new(
        incoming: HeapCons<SessionProcessor>,
        channels: usize,
        rate: NonZeroU32,
    ) -> Self {
        Self {
            processor: None,
            incoming,
            channels,
            rate,
            processed_frames: 0,
            previous: None,
            predicted: Duration::ZERO,
        }
    }

    /// Processes one device output block through the installed session processor.
    pub(super) fn process(
        &mut self,
        output: &mut [f32],
        callback: &cpal::OutputCallbackInfo,
    ) -> CallbackOutcome {
        let now = Instant::now();
        let frames = output.len() / self.channels;
        let timestamp = callback.timestamp();
        let delay = timestamp.playback.duration_since(timestamp.callback);
        let process_info = self.build_process_info(frames, now, delay);
        let outcome = CallbackOutcome {
            inferred_underflow: process_info
                .output_stream_status
                .contains(StreamStatus::OUTPUT_UNDERFLOW),
            inferred_dropped_frames: u64::from(process_info.dropped_frames),
        };
        if self.processor.is_none() {
            self.processor = self.incoming.try_pop();
        }
        self.processor
            .as_mut()
            .expect("the acquired stream starts only after processor installation")
            .render(output, process_info);
        outcome
    }

    fn build_process_info(
        &mut self,
        frames: usize,
        now: Instant,
        delay: Duration,
    ) -> BackendProcessInfo {
        let elapsed = self.previous.map(|previous| now.duration_since(previous));
        let late = elapsed.is_some_and(|elapsed| elapsed > self.predicted);
        self.previous = Some(now);
        let rate = f64::from(self.rate.get());
        let frame_count = u32::try_from(frames).expect("CPAL callback frame count fits u32");
        self.predicted = Duration::from_secs_f64(f64::from(frame_count) / rate * 1.5);
        let sample_rate = u64::from(self.rate.get());
        let duration_since_stream_start = Duration::from_secs(self.processed_frames / sample_rate)
            + Duration::from_nanos(
                (self.processed_frames % sample_rate) * 1_000_000_000 / sample_rate,
            );
        self.processed_frames = self.processed_frames.saturating_add(u64::from(frame_count));
        BackendProcessInfo {
            frames,
            process_timestamp: Some(now),
            duration_since_stream_start,
            input_stream_status: StreamStatus::empty(),
            output_stream_status: if late {
                StreamStatus::OUTPUT_UNDERFLOW
            } else {
                StreamStatus::empty()
            },
            dropped_frames: if late {
                (elapsed
                    .expect("late callback has a predecessor")
                    .as_secs_f64()
                    * rate)
                    .round()
                    .as_()
            } else {
                0
            },
            process_to_playback_delay: Some(delay),
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use ringbuf::{HeapRb, traits::Split};

    use super::*;

    #[kithara::test]
    fn callback_duration_tracks_rendered_samples_for_variable_blocks() {
        let rate = NonZeroU32::new(44_100).expect("rate");
        let mut graph =
            crate::session::context::SessionGraph::new(firewheel::FirewheelConfig::default());
        let mut processor = graph
            .activate(firewheel::ActivateInfo {
                sample_rate: rate,
                max_block_frames: NonZeroU32::new(512).expect("block"),
                num_stream_in_channels: 0,
                num_stream_out_channels: 2,
                input_to_output_latency_seconds: 0.0,
            })
            .expect("processor");
        let (_install, incoming) = HeapRb::new(1).split();
        let mut callback = OutputCallback::new(incoming, 2, rate);
        let mut now = Instant::now();
        for frames in [127, 480, 3, 511] {
            let info = callback.build_process_info(frames, now, Duration::ZERO);
            let samples = graph.audio_clock().samples.0;
            let sample_time = Duration::from_secs_f64(
                f64::from(u32::try_from(samples).expect("fixture clock fits u32"))
                    / f64::from(rate.get()),
            );
            assert!(
                info.duration_since_stream_start.abs_diff(sample_time) <= Duration::from_nanos(1)
            );
            assert_eq!(info.dropped_frames, 0);
            processor.render(&mut vec![0.0; frames * 2], info);
            assert_eq!(
                graph.audio_clock().samples.0,
                samples + i64::try_from(frames).expect("fixture block fits i64")
            );
            now += Duration::from_secs_f64(
                f64::from(u32::try_from(frames).expect("fixture block fits u32"))
                    / f64::from(rate.get()),
            );
        }
    }

    #[kithara::test]
    fn a_reopened_callback_starts_a_fresh_clock_without_underflow() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let (_install, incoming) = HeapRb::new(1).split();
        let mut callback = OutputCallback::new(incoming, 2, rate);
        let now = Instant::now();
        let first = callback.build_process_info(480, now + Duration::from_secs(5), Duration::ZERO);
        assert_eq!(first.duration_since_stream_start, Duration::ZERO);
        assert_eq!(first.output_stream_status, StreamStatus::empty());
        assert_eq!(first.dropped_frames, 0);
        let stalled =
            callback.build_process_info(480, now + Duration::from_secs(7), Duration::ZERO);
        assert_eq!(
            stalled.duration_since_stream_start,
            Duration::from_millis(10)
        );
        assert_eq!(stalled.output_stream_status, StreamStatus::OUTPUT_UNDERFLOW);
        assert_eq!(stalled.dropped_frames, 96_000);
    }
}
