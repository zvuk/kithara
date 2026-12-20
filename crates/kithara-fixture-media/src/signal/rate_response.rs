use super::goertzel_magnitude;
use crate::consts;

/// Output rate of the registered live-rate fixture.
pub const SAMPLE_RATE: u32 = 44_100;
/// Interleaved output channels used by the live-rate oracle.
pub const CHANNELS: u16 = 2;
/// Frames needed to distinguish the fixture tones.
pub const TARGET_WINDOW_FRAMES: usize = 128;

/// RMS of the left channel of interleaved stereo output.
#[must_use]
pub fn signal_rms(samples: &[f32]) -> f64 {
    let mut energy = 0.0;
    let mut frames = 0_u32;
    for frame in samples.chunks_exact(usize::from(CHANNELS)) {
        energy = f64::from(frame[0]).mul_add(f64::from(frame[0]), energy);
        frames += 1;
    }
    if frames == 0 {
        return 0.0;
    }
    (energy / f64::from(frames)).sqrt()
}

/// Whether the registered output is dominated by the indexed tone.
#[must_use]
pub fn tone_is_dominant(samples: &[f32], target: usize) -> bool {
    let mut channel = [0.0; TARGET_WINDOW_FRAMES];
    let mut frames = 0;
    for (sample, frame) in channel
        .iter_mut()
        .zip(samples.chunks_exact(usize::from(CHANNELS)))
    {
        *sample = frame[0];
        frames += 1;
    }
    let magnitudes = consts::RATE_RESPONSE_TONES_HZ
        .map(|tone| goertzel_magnitude(&channel[..frames], tone, SAMPLE_RATE));
    let Some(target_magnitude) = magnitudes.get(target) else {
        return false;
    };
    signal_rms(samples) >= consts::RATE_RESPONSE_MIN_SIGNAL_RMS
        && magnitudes.iter().enumerate().all(|(index, magnitude)| {
            index == target
                || *target_magnitude > magnitude * consts::RATE_RESPONSE_TONE_DOMINANCE_RATIO
        })
}

/// First dominant target window, relative to the command frame.
#[must_use]
pub fn first_target_onset(samples: &[f32], command_frame: usize, target: usize) -> Option<usize> {
    let channels = usize::from(CHANNELS);
    let frames = samples.len() / channels;
    let first_end = command_frame.checked_add(TARGET_WINDOW_FRAMES)?;
    (first_end..=frames).find_map(|end| {
        let start = end - TARGET_WINDOW_FRAMES;
        tone_is_dominant(&samples[start * channels..end * channels], target)
            .then_some(start - command_frame)
    })
}

/// Output frames in `[from, to)` that no span covers.
#[must_use]
pub fn unrendered_frames(spans: &[(u64, u64)], from: u64, to: u64) -> u64 {
    let mut ordered = spans.to_vec();
    ordered.sort_unstable();
    let mut cursor = from;
    let mut missing = 0;
    for (start, end) in ordered {
        if cursor >= to || start >= to {
            break;
        }
        if end <= cursor {
            continue;
        }
        missing += start.saturating_sub(cursor);
        cursor = end.min(to).max(cursor);
    }
    missing + to.saturating_sub(cursor)
}

#[cfg(all(test, feature = "native", not(target_arch = "wasm32")))]
mod tests {
    use kithara_test_utils::kithara;

    use super::{CHANNELS, TARGET_WINDOW_FRAMES, first_target_onset, tone_is_dominant};
    use crate::consts;

    #[kithara::test(native)]
    fn an_unknown_tone_index_is_not_dominant() {
        let samples = vec![1.0; TARGET_WINDOW_FRAMES * usize::from(CHANNELS)];
        for target in [consts::RATE_RESPONSE_TONES_HZ.len(), usize::MAX] {
            assert!(!tone_is_dominant(&samples, target));
            assert_eq!(first_target_onset(&samples, 0, target), None);
        }
    }

    #[kithara::test(native)]
    fn an_overflowing_command_window_has_no_onset() {
        for command in [usize::MAX, usize::MAX - TARGET_WINDOW_FRAMES + 1] {
            assert_eq!(first_target_onset(&[], command, 0), None);
        }
    }

    #[kithara::test(native)]
    fn an_incomplete_command_window_has_no_onset() {
        let samples = vec![0.0; (TARGET_WINDOW_FRAMES - 1) * usize::from(CHANNELS)];
        assert_eq!(first_target_onset(&samples, 0, 0), None);
        assert_eq!(first_target_onset(&[], 0, 0), None);
    }
}
