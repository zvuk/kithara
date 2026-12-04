use std::num::NonZeroU32;

use bevy_platform::time::Instant;
use firewheel::{backend::BackendProcessInfo, cpal::cpal, node::StreamStatus};
use kithara_platform::time::Duration;
use num_traits::AsPrimitive;
use ringbuf::{HeapCons, traits::Consumer};

use crate::session::processor::SessionProcessor;

pub(super) struct OutputCallback {
    processor: Option<SessionProcessor>,
    incoming: HeapCons<SessionProcessor>,
    clock_reset: HeapCons<()>,
    channels: usize,
    rate: NonZeroU32,
    started: Instant,
    previous: Option<Instant>,
    predicted: Duration,
}

impl OutputCallback {
    pub(super) fn new(
        incoming: HeapCons<SessionProcessor>,
        clock_reset: HeapCons<()>,
        channels: usize,
        rate: NonZeroU32,
    ) -> Self {
        Self {
            processor: None,
            incoming,
            clock_reset,
            channels,
            rate,
            started: Instant::now(),
            previous: None,
            predicted: Duration::ZERO,
        }
    }

    /// Processes one device output block through the installed session processor.
    pub(super) fn process(&mut self, output: &mut [f32], callback: &cpal::OutputCallbackInfo) {
        let now = Instant::now();
        let frames = output.len() / self.channels;
        let timestamp = callback.timestamp();
        let delay = timestamp.playback.duration_since(timestamp.callback);
        let process_info = self.build_process_info(frames, now, delay);
        if self.processor.is_none() {
            self.processor = self.incoming.try_pop();
        }
        self.processor
            .as_mut()
            .expect("the acquired stream starts only after processor installation")
            .render(output, process_info);
    }

    fn build_process_info(
        &mut self,
        frames: usize,
        now: Instant,
        delay: Duration,
    ) -> BackendProcessInfo {
        if self.clock_reset.try_pop().is_some() {
            self.previous = None;
        }
        let elapsed = self.previous.map(|previous| now.duration_since(previous));
        let late = elapsed.is_some_and(|elapsed| elapsed > self.predicted);
        self.previous = Some(now);
        let rate = f64::from(self.rate.get());
        let frame_count = u32::try_from(frames).expect("CPAL callback frame count fits u32");
        self.predicted = Duration::from_secs_f64(f64::from(frame_count) / rate * 1.5);
        BackendProcessInfo {
            frames,
            process_timestamp: Some(now),
            duration_since_stream_start: now.duration_since(self.started),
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
    use ringbuf::{
        HeapRb,
        traits::{Producer, Split},
    };

    use super::*;

    #[kithara::test]
    fn clock_reset_suppresses_underflow_after_pause_gap() {
        let rate = NonZeroU32::new(48_000).expect("non-zero test rate");
        let (_proc_tx, proc_rx) = HeapRb::new(1).split();
        let (mut reset_tx, reset_rx) = HeapRb::new(1).split();
        let mut callback = OutputCallback::new(proc_rx, reset_rx, 2, rate);

        let t0 = Instant::now();
        let first = callback.build_process_info(480, t0, Duration::ZERO);
        assert_eq!(first.output_stream_status, StreamStatus::empty());
        assert_eq!(first.dropped_frames, 0);

        let t1 = t0 + Duration::from_millis(10);
        let regular = callback.build_process_info(480, t1, Duration::ZERO);
        assert_eq!(regular.output_stream_status, StreamStatus::empty());
        assert_eq!(regular.dropped_frames, 0);

        // Long pause gap WITH reset clears the previous timestamp and suppresses underflow.
        assert!(reset_tx.try_push(()).is_ok());
        let t2 = t1 + Duration::from_secs(5);
        let resumed = callback.build_process_info(480, t2, Duration::ZERO);
        assert_eq!(resumed.output_stream_status, StreamStatus::empty());
        assert_eq!(resumed.dropped_frames, 0);

        let t3 = t2 + Duration::from_millis(10);
        let post_resume = callback.build_process_info(480, t3, Duration::ZERO);
        assert_eq!(post_resume.output_stream_status, StreamStatus::empty());
        assert_eq!(post_resume.dropped_frames, 0);

        // A genuine stall WITHOUT reset still reports OUTPUT_UNDERFLOW and dropped frames.
        let t4 = t3 + Duration::from_secs(2);
        let stalled = callback.build_process_info(480, t4, Duration::ZERO);
        assert_eq!(stalled.output_stream_status, StreamStatus::OUTPUT_UNDERFLOW);
        assert_eq!(stalled.dropped_frames, 96_000);
    }
}
