use super::GAPLESS_SAMPLE_RATE;

pub const BLOCK_FRAMES: usize = 512;
pub const POST_ROLL_BLOCKS: usize = 8;
pub(super) const TRAILING_FRAMES: u64 = 1;

pub struct ContinuityMetric;

impl ContinuityMetric {
    pub const CONTROL_STRIDE_FRAMES: usize = GAPLESS_SAMPLE_RATE as usize / 4;
    pub const HALF_WINDOW_FRAMES: usize = 64;
    pub const MAX_RATIO: f32 = 3.0;
    pub const MIN_CONTROL_WINDOWS: usize = 2;
}

/// How much audio a wait for an item's end can render before it reports that
/// the item never ended.
///
/// Rendering moves that wait, so audio bounds it. A clock cannot: under
/// flash, `Instant::now()` skips ahead whenever tasks park, like at
/// handovers. A 659 ms stress try panicked on a 15 s virtual deadline at
/// 86416 s, while the item needed more blocks. Material here is a few
/// seconds long, so this catches stalls without failing queued items.
pub const ITEM_END_BUDGET_FRAMES: usize = 64 * GAPLESS_SAMPLE_RATE as usize;
pub const SILENCE_THRESHOLD: f32 = 1.0e-3;
pub const FUSED_FIXTURE_SOURCE_RATE: u32 = 44_100;
pub const FUSED_FIXTURE_DEVICE_RATE: u32 = 48_000;
pub const FUSED_FIXTURE_SOURCE_FRAMES: u64 = 44_100;
pub const FUSED_FIXTURE_IDEAL_DEVICE_FRAMES: usize = 48_000;
pub const FUSED_FIXTURE_MASTER_LEVEL: f32 = 0.32;
/// Phase-locked tone: 100-frame period at 48 kHz, dividing the sample rate.
/// `1024 / 100 != int`, yet the wave stays periodic over large blocks.
/// Only segment-boundary alignment matters here.
pub const SINE_HZ: f64 = 480.0;

#[cfg(all(
    feature = "apple-fused-src",
    any(target_os = "macos", target_os = "ios")
))]
mod apple {
    pub const APPLE_FUSED_DEFICIT_SOURCE_FRAMES: u64 = 261_120;
    pub const APPLE_FUSED_DEFICIT_SEGMENT_SECS: f64 = 5.921_088_435_374_15;
    pub const APPLE_FUSED_DEFICIT_SEGMENTS: usize = 1;
}

#[cfg(all(
    feature = "apple-fused-src",
    any(target_os = "macos", target_os = "ios")
))]
pub use apple::*;
