use core::num::NonZeroUsize;

use kithara_platform::time::Duration;

use super::page::Operand;

pub(super) const BEAT_HZ: f64 = 1_760.0;
pub(super) const DOWNBEAT_HZ: f64 = 2_200.0;
/// Rise of a click and its duck from silence to peak. A
/// raised-cosine rise and fall keep both band-limited.
///
/// Between samples, duck modulation folds content near Nyquist over the
/// limiter's true-peak ceiling. Only the rise sets how much; fall,
/// hold, and release add nothing. With a ceiling tone at 44.1 kHz,
/// worst phase, full duck, and ceiling click: ~0.0001 dB at DC and
/// <0.001 dB to 16 kHz. Peaks stay <0.01 dB to 20 kHz, <0.04 dB to
/// 21 kHz, and ~3.7 dB at 22 kHz.
pub(super) const ATTACK_SECONDS: f64 = 0.002;
pub(super) const BEAT_RATIO: f64 = 0.625;
pub(super) const DEFAULT_ENABLED: bool = false;
pub(super) const DEFAULT_LEVEL: f32 = 1.0;
pub(super) const DEFAULT_DUCK: f32 = 1.0;
pub(super) const DEFAULT_DECAY: Duration = Duration::from_millis(35);
pub(super) const DEFAULT_HOLD: Duration = Duration::from_millis(20);
pub(super) const DEFAULT_RELEASE: Duration = Duration::from_millis(80);
pub(super) const MIN_DECAY: Duration = Duration::from_millis(8);
pub(super) const MAX_DECAY: Duration = Duration::from_millis(50);
pub(super) const MAX_HOLD: Duration = Duration::from_secs(1);
pub(super) const MIN_RELEASE: Duration = Duration::from_millis(8);
pub(super) const MAX_RELEASE: Duration = Duration::from_secs(1);
pub(super) const DELAY_CHUNK_FRAMES: usize = 256;
pub(super) const PAIR: NonZeroUsize = match NonZeroUsize::new(2) {
    Some(value) => value,
    None => unreachable!(),
};
pub(super) const IDENTITY_GAIN: [f32; DELAY_CHUNK_FRAMES] = [1.0; DELAY_CHUNK_FRAMES];
pub(super) const IDENTITY_CLICK: [f32; DELAY_CHUNK_FRAMES] = [-0.0; DELAY_CHUNK_FRAMES];
/// Planes of one click page. Each operand the callback needs travels as
/// its exact `f64` value split into three `f32` parts.
pub(super) const PLANE_PARTS: usize = 3;
pub(super) const CLICK_PLANES: u16 = 12;
pub(super) const BEAT_SINE_HEAD: usize = 0;
pub(super) const DOWNBEAT_SINE_HEAD: usize = 3;
pub(super) const TONE_HEAD: usize = 6;
pub(super) const DUCK_HEAD: usize = 9;
pub(super) const CLICK_SOURCE: u64 = 1;
pub(super) const HASH_ROTATION: u32 = 7;
/// The operands in the plane order of a click page.
pub(super) const OPERANDS: [Operand; 4] = [
    Operand::BeatSine,
    Operand::DownbeatSine,
    Operand::Tone,
    Operand::Duck,
];
