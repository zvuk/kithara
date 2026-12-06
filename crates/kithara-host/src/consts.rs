use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};

use kithara_platform::time::Duration;

pub(crate) const SESSION_PUMP_INTERVAL: Duration = Duration::from_millis(10);

/// Web output is partitioned into the existing 128-frame graph processing quantum.
#[cfg(target_arch = "wasm32")]
pub(crate) const WEB_RENDER_QUANTUM: usize = 128;
/// Stereo interleaved storage for one web processing quantum.
#[cfg(target_arch = "wasm32")]
pub(crate) const WEB_OUTPUT_SAMPLES: usize = 256;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::{Duration, NonZeroU32};

    /// Firewheel's existing processing limit when the device chooses its callback size.
    #[cfg(feature = "backend-cpal")]
    pub(crate) const SESSION_OUTPUT_MAX_BLOCK_FRAMES: NonZeroU32 =
        NonZeroU32::new(1024).expect("nonzero graph block limit");

    /// Fixed conversion scratch holds at least one frame for every nonzero CPAL u16 channel count.
    #[cfg(feature = "backend-cpal")]
    pub(crate) const SESSION_OUTPUT_CONVERSION_SAMPLES: usize = 65_536;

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

    #[cfg(feature = "backend-cpal")]
    pub(crate) const OP_OUTPUT_CALLBACK_BEGIN: u64 = kithara_test_utils::probe::operation_id(
        "kithara_host::session::native_engine::cpal::output_callback_begin",
    );
    #[cfg(feature = "backend-cpal")]
    pub(crate) const OP_OUTPUT_CALLBACK_END: u64 = kithara_test_utils::probe::operation_id(
        "kithara_host::session::native_engine::cpal::output_callback_end",
    );
    #[cfg(feature = "backend-cpal")]
    pub(crate) const OP_OUTPUT_STREAM_ERROR: u64 = kithara_test_utils::probe::operation_id(
        "kithara_host::session::native_engine::cpal::output_stream_error",
    );

    #[cfg(feature = "backend-cpal")]
    pub(crate) const CALLBACK_GEOMETRY_CHANNELS_SHIFT: u32 = 16;
    #[cfg(feature = "backend-cpal")]
    pub(crate) const CALLBACK_END_SUBCHUNKS_SHIFT: u32 = 32;
    #[cfg(feature = "backend-cpal")]
    pub(crate) const CALLBACK_FLAG_INFERRED_UNDERFLOW: u64 = 1;
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::*;

pub(crate) const DEFAULT_SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(44_100) {
    Some(sample_rate) => sample_rate,
    None => unreachable!(),
};

/// Highest output rate a session runs at, the Web Audio limit: the output chain takes its
/// lookahead storage for this rate once, so a stream restart never takes more.
pub(crate) const MAX_SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(768_000) {
    Some(sample_rate) => sample_rate,
    None => unreachable!(),
};

/// Nodes of the session output chain: master, limiter, metronome and inbox return.
pub(crate) const SESSION_OUTPUT_NODES: usize = 4;

#[cfg(test)]
pub(crate) const GRAPH_BLOCK_FRAMES: usize = 128;

#[cfg(test)]
pub(crate) const STEREO_CHANNELS: usize = 2;

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const RING_ADMISSION_SAMPLE_RATE: u32 = 48_000;

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const RING_ADMISSION_BLOCK_FRAMES: u32 = 512;

/// The thread a test session that holds probe decks runs on.
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const DECK_SESSION: &str = "host-deck-session";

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
