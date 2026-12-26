use std::num::NonZeroUsize;

pub(crate) const MAX_CHANNELS: usize = 8;
pub(crate) const VOICE_CHUNK: usize = 64;
#[cfg(feature = "stream")]
pub(crate) const LOAD_CHUNK_FRAMES: usize = 4096;
pub(crate) const MAX_RATE: f64 = 64.0;
pub(crate) const MIN_CUTOFF_HZ: f64 = 5.0;
pub(crate) const MIN_Q: f64 = 0.05;
pub(crate) const MAX_Q: f64 = 32.0;
pub(crate) const DRONE_FADE_FRAMES: u32 = 64;
pub(crate) const DRONE_WINDOW_FRAMES: usize = 256;
pub(crate) const GRAIN_SALT: u64 = 0x9e37_79b9;
pub(crate) const GRAIN_MUL: u64 = 0x517c_c1b7_2722_0a95;
pub(crate) const GRAIN_ADD: u64 = 0x9e37_79b9_7f4a_7c15;
pub(crate) const GRAIN_DIV: usize = 4;
pub(crate) const GRAIN_SIDES: u64 = 2;
pub(crate) const DEFAULT_CUTOFF_HZ: f64 = 1_000.0;
pub(crate) const TRIANGLE_SLOPE: f64 = 4.0;
pub(crate) const SAW_SLOPE: f64 = 2.0;
pub(crate) const HALF_CYCLE: f64 = 0.5;
pub(crate) const VOICES: NonZeroUsize = NonZeroUsize::new(32).expect("invariant: 32 is non-zero");
pub(crate) const SLOTS: NonZeroUsize = NonZeroUsize::new(64).expect("invariant: 64 is non-zero");
pub(crate) const COMMANDS: NonZeroUsize = NonZeroUsize::new(64).expect("invariant: 64 is non-zero");
pub(crate) const HORIZON_FRAMES: NonZeroUsize =
    NonZeroUsize::new(48_000).expect("invariant: 48000 is non-zero");
pub(crate) const MOD_ROUTES: usize = 4;
pub(crate) const DFD_STREAMS: usize = 8;
#[cfg(feature = "dfd")]
pub(crate) const DFD_HISTORY: usize = 2;
#[cfg(feature = "dfd")]
pub(crate) const PACKETS_PER_TAP: usize = 4;
pub(crate) const BIQUAD_SECTIONS: NonZeroUsize = NonZeroUsize::MIN;
pub(crate) const FILTER_CHANNELS: NonZeroUsize =
    NonZeroUsize::new(MAX_CHANNELS).expect("invariant: MAX_CHANNELS is non-zero");
