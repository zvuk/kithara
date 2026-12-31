use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};

use kithara_platform::time::Duration;

pub(crate) const SESSION_PUMP_INTERVAL: Duration = Duration::from_millis(10);

/// The bits of a unity gain: a limiter that reduced nothing.
pub(crate) const UNITY_GAIN_BITS: u32 = 1.0_f32.to_bits();

/// Cycles one transport projects at once.
pub(crate) const CYCLE_MAX_CYCLES: usize = 8;
/// Events one snapshot holds at most.
pub(crate) const CYCLE_MAX_EVENTS: usize = 128;
/// Bindings one cycle holds at most.
pub(crate) const CYCLE_MAX_BINDINGS: usize = 4;
/// Destinations one transport delivers to at once.
pub(crate) const CYCLE_MAX_DESTINATIONS: usize = 8;
/// Greatest lead a destination declares, in frames.
pub(crate) const CYCLE_MAX_LEAD_FRAMES: u32 = 2048;
/// Occurrences one destination receives in one block.
pub(crate) const CYCLE_DESTINATION_EVENTS: usize = 512;
/// Fences one destination receives in one block.
pub(crate) const CYCLE_DESTINATION_RELEASES: usize = 32;
/// Occurrences one cycle holds for their dispatch frame.
pub(crate) const CYCLE_OUTSTANDING_EVENTS: usize = 512;
/// Frames a capacity window counts past its block.
pub(crate) const CYCLE_MARGIN_FRAMES: u32 = 2;
/// Release headroom charged per snapshot at admission.
pub(crate) const CYCLE_RELEASE_RECORDS: u32 = 2;
/// Shortest period one snapshot compiles, in beats.
pub(crate) const CYCLE_MIN_PERIOD_BEATS: f64 = 1.0 / 32.0;
/// Greatest block size a capacity proof assumes without a stream shape, in frames.
pub(crate) const CYCLE_MAX_BLOCK_FALLBACK: u32 = 1024;
/// Greatest data value a MIDI-like event carries.
pub(crate) const MIDI_MAX: u8 = 127;
/// Grid points one frame holds at most for a quantized launch.
pub(crate) const CYCLE_LAUNCH_POINTS_PER_FRAME: f64 = 4096.0;

#[cfg(target_arch = "wasm32")]
mod wasm {
    /// Web output is partitioned into the existing 128-frame graph processing quantum.
    pub(crate) const WEB_RENDER_QUANTUM: usize = 128;
    /// Stereo interleaved storage for one web processing quantum.
    pub(crate) const WEB_OUTPUT_SAMPLES: usize = 256;
}

#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::*;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::{Duration, NonZeroU32};

    /// Default block size for device-free paced realtime output.
    pub(crate) const PACED_OUTPUT_BLOCK_FRAMES: NonZeroU32 = match NonZeroU32::new(512) {
        Some(value) => value,
        None => unreachable!(),
    };

    /// Stereo interleaved channel count for device-free paced realtime output.
    pub(crate) const PACED_OUTPUT_CHANNELS: usize = 2;

    /// Maximum lag before the paced realtime loop resets its deadline to `now`.
    pub(crate) const PACED_OUTPUT_MAX_CATCHUP_LAG: Duration = Duration::from_millis(250);

    /// Thread name for the device-free paced realtime output loop.
    pub(crate) const PACED_OUTPUT_THREAD: &str = "host-paced-output";
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::*;

#[cfg(all(not(target_arch = "wasm32"), feature = "backend-cpal"))]
mod cpal {
    use super::NonZeroU32;

    /// Firewheel's existing processing limit when the device chooses its callback size.
    pub(crate) const SESSION_OUTPUT_MAX_BLOCK_FRAMES: NonZeroU32 =
        NonZeroU32::new(1024).expect("nonzero graph block limit");

    /// Fixed conversion scratch holds at least one frame for every nonzero CPAL u16 channel count.
    pub(crate) const SESSION_OUTPUT_CONVERSION_SAMPLES: usize = 65_536;

    pub(crate) const OP_OUTPUT_CALLBACK_BEGIN: u64 = kithara_test_utils::probe::operation_id(
        "kithara_host::session::native_engine::cpal::output_callback_begin",
    );
    pub(crate) const OP_OUTPUT_CALLBACK_END: u64 = kithara_test_utils::probe::operation_id(
        "kithara_host::session::native_engine::cpal::output_callback_end",
    );
    pub(crate) const OP_OUTPUT_STREAM_ERROR: u64 = kithara_test_utils::probe::operation_id(
        "kithara_host::session::native_engine::cpal::output_stream_error",
    );

    pub(crate) const CALLBACK_GEOMETRY_CHANNELS_SHIFT: u32 = 16;
    pub(crate) const CALLBACK_END_SUBCHUNKS_SHIFT: u32 = 32;
    pub(crate) const CALLBACK_FLAG_INFERRED_UNDERFLOW: u64 = 1;
}

#[cfg(all(not(target_arch = "wasm32"), feature = "backend-cpal"))]
pub(crate) use cpal::*;

/// Default maximum output sample rate a session reserves FX and output storage for.
pub const DEFAULT_MAX_SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(192_000) {
    Some(sample_rate) => sample_rate,
    None => unreachable!(),
};

/// Pool bytes of one production spectral delay history at `DEFAULT_MAX_SAMPLE_RATE`.
/// A higher session ceiling shrinks the budget in proportion. The rack reserve
/// is smaller at `DEFAULT_MAX_SAMPLE_RATE` than at `MAX_SAMPLE_RATE_CEILING`.
pub(crate) const PRODUCTION_SPECTRAL_BYTES: usize = 6 * 1024 * 1024;

pub(crate) const DEFAULT_SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(44_100) {
    Some(sample_rate) => sample_rate,
    None => unreachable!(),
};

/// Web Audio's upper bound on the configured session maximum.
pub(crate) const MAX_SAMPLE_RATE_CEILING: NonZeroU32 = match NonZeroU32::new(768_000) {
    Some(sample_rate) => sample_rate,
    None => unreachable!(),
};

/// Nodes of the session output chain: master, limiter, metronome and inbox return.
pub(crate) const SESSION_OUTPUT_NODES: usize = 4;

#[cfg(test)]
pub(crate) const GRAPH_BLOCK_FRAMES: usize = 128;

pub(crate) const STEREO_CHANNELS: usize = 2;
pub(crate) const STEREO_PORTS: u32 = 2;
pub(crate) const MAX_SAMPLER_BUSES: usize =
    firewheel::channel_config::MAX_CHANNELS / STEREO_CHANNELS;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod native_test {
    pub(crate) const RING_ADMISSION_SAMPLE_RATE: u32 = 48_000;
    pub(crate) const RING_ADMISSION_BLOCK_FRAMES: u32 = 512;
    /// The thread a test session that holds probe decks runs on.
    pub(crate) const DECK_SESSION: &str = "host-deck-session";
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) use native_test::*;

#[cfg(test)]
pub(crate) const TRANSPORT_BLOCK_FRAMES: usize = 480;

#[cfg(test)]
pub(crate) const TRANSPORT_SAMPLE_RATE: u32 = 48_000;

pub(crate) const MAX_DECKS: NonZeroU16 = match NonZeroU16::new(8) {
    Some(value) => value,
    None => unreachable!(),
};
pub(crate) const DECK_CAPACITY: NonZeroUsize = match NonZeroUsize::new(32) {
    Some(value) => value,
    None => unreachable!(),
};
