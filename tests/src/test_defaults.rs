use std::num::NonZeroU32;

use kithara::{platform::time::Duration, signal::AudioSpec};

/// Default audio parameters for generated WAV test fixtures.
pub struct SawWav {
    pub sample_rate: u32,
    pub channels: u16,
    pub segment_size: usize,
}

impl SawWav {
    const BYTES_PER_SAMPLE: usize = 2;

    /// 44.1 kHz stereo, 200 KB segments (native) or 32 KB (wasm).
    pub const DEFAULT: Self = Self {
        sample_rate: 44100,
        channels: 2,
        #[cfg(not(target_arch = "wasm32"))]
        segment_size: 200_000,
        #[cfg(target_arch = "wasm32")]
        segment_size: 32_000,
    };

    pub fn segment_duration_secs(&self) -> f64 {
        self.segment_size as f64
            / (f64::from(self.sample_rate)
                * f64::from(self.channels)
                * Self::BYTES_PER_SAMPLE as f64)
    }

    pub const fn total_bytes(&self, segments: usize) -> usize {
        segments * self.segment_size
    }
}

#[must_use]
pub const fn frames_in_segments(segments: usize, segment_size: usize, channels: u16) -> usize {
    segments * segment_size / (channels as usize * size_of::<i16>())
}

/// Rounded-up packaged frame count (whole encoder frames). `None` on overflow.
#[must_use]
pub fn packaged_content_frames(
    requested_segment_frames: usize,
    frame_samples: usize,
    segments: usize,
) -> Option<usize> {
    requested_segment_frames
        .div_ceil(frame_samples)
        .max(1)
        .checked_mul(frame_samples)?
        .checked_mul(segments)
}

impl Default for SawWav {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Shared scalar constants used across two or more test modules.
pub mod consts {
    use super::{AudioSpec, Duration, NonZeroU32, SawWav};

    pub const SAMPLE_RATE: u32 = SawWav::DEFAULT.sample_rate;
    pub const NON_ZERO_SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(SAMPLE_RATE) {
        Some(sample_rate) => sample_rate,
        None => unreachable!(),
    };
    pub const CHANNELS: u16 = SawWav::DEFAULT.channels;
    pub const AUDIO_SPEC: AudioSpec = AudioSpec::stereo(NON_ZERO_SAMPLE_RATE);
    pub const SEGMENT_SIZE: usize = SawWav::DEFAULT.segment_size;

    /// Nominal duration of `signal_mp3_track_sine440_187s` in seconds.
    pub const TEST_MP3_DURATION_SECS: f64 = 187.0;

    pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
}

pub fn blocks_for_seconds(seconds: f64, block_frames: usize) -> u32 {
    let blocks = (seconds * f64::from(consts::SAMPLE_RATE) / block_frames as f64).ceil();
    #[expect(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "positive ceiling fits in u32 for second-scale windows"
    )]
    let result = blocks as u32;
    result
}
