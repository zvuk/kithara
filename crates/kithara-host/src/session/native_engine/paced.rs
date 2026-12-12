use std::num::NonZeroU32;

use bevy_platform::time::Instant as ProcessInstant;
use firewheel::{
    ActivateInfo, backend::BackendProcessInfo, error::ActivateError, node::StreamStatus,
};
use kithara_platform::{
    sync::{mpsc, mpsc::RecvTimeoutError},
    thread::{JoinHandle, spawn_named},
    time::{Duration, Instant as ClockInstant},
};

use crate::{
    consts,
    session::{context::SessionGraph, processor::SessionProcessor},
};

/// Owns the device-free realtime pacer loop whose processor settles before returning to its context.
pub(in crate::session::native_engine) struct PacedStream {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl PacedStream {
    pub(in crate::session::native_engine) fn start(
        ctx: &mut SessionGraph,
        sample_rate: u32,
        output_block_frames: Option<NonZeroU32>,
    ) -> Result<Self, String> {
        let rate = NonZeroU32::new(sample_rate)
            .ok_or_else(|| "sample rate must be non-zero".to_owned())?;
        let max_block_frames = output_block_frames.unwrap_or(consts::PACED_OUTPUT_BLOCK_FRAMES);
        tracing::info!(
            sample_rate = rate.get(),
            max_block_frames = max_block_frames.get(),
            "starting device-free paced realtime stream"
        );
        ctx.cycle_detected().map_err(|error| error.to_string())?;
        if ctx.is_active() {
            return Err(ActivateError::AlreadyActive.to_string());
        }
        let num_stream_out_channels =
            u32::try_from(consts::PACED_OUTPUT_CHANNELS).map_err(|error| error.to_string())?;
        let info = ActivateInfo {
            sample_rate: rate,
            max_block_frames,
            num_stream_in_channels: 0,
            num_stream_out_channels,
            input_to_output_latency_seconds: 0.0,
        };
        let processor = ctx.activate(info).map_err(|error| error.to_string())?;
        let block_frames =
            usize::try_from(max_block_frames.get()).map_err(|error| error.to_string())?;
        let (stop_tx, stop_rx) = mpsc::channel();
        let worker = spawn_named(consts::PACED_OUTPUT_THREAD, move || {
            pace_loop(processor, rate, block_frames, &stop_rx);
        });
        Ok(Self {
            stop: Some(stop_tx),
            worker: Some(worker),
        })
    }
}

impl Drop for PacedStream {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn pace_loop(
    mut processor: SessionProcessor,
    rate: NonZeroU32,
    block_frames: usize,
    stop_rx: &mpsc::Receiver<()>,
) {
    let mut scratch = vec![0.0_f32; block_frames.saturating_mul(consts::PACED_OUTPUT_CHANNELS)];
    let block_duration = frames_duration(u64::try_from(block_frames).unwrap_or(u64::MAX), rate);
    let mut next_due = ClockInstant::now();
    let mut rendered_frames: u64 = 0;

    loop {
        if matches!(
            stop_rx.try_recv(),
            Ok(()) | Err(mpsc::TryRecvError::Disconnected)
        ) {
            break;
        }
        match stop_rx.recv_timeout(next_due) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }

        processor.render(
            &mut scratch,
            BackendProcessInfo {
                frames: block_frames,
                process_timestamp: Some(ProcessInstant::now()),
                duration_since_stream_start: frames_duration(rendered_frames, rate),
                input_stream_status: StreamStatus::empty(),
                output_stream_status: StreamStatus::empty(),
                dropped_frames: 0,
                process_to_playback_delay: Some(Duration::ZERO),
            },
        );
        rendered_frames =
            rendered_frames.saturating_add(u64::try_from(block_frames).unwrap_or(u64::MAX));

        next_due += block_duration;
        let now = ClockInstant::now();
        if now.saturating_duration_since(next_due) > consts::PACED_OUTPUT_MAX_CATCHUP_LAG {
            next_due = now;
        }
    }
}

fn frames_duration(frames: u64, rate: NonZeroU32) -> Duration {
    let nanos = u128::from(frames).saturating_mul(1_000_000_000) / u128::from(rate.get());
    let secs = u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let subsec_nanos = u32::try_from(nanos % 1_000_000_000).unwrap_or(0);
    Duration::new(secs, subsec_nanos)
}
