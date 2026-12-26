use std::sync::OnceLock;

use kithara_test_macros as kithara;

use crate::{assets, fixtures::samples};

/// Prepared stereo 440 Hz input for progressive analysis tests.
#[kithara::fixture]
pub fn analysis_pcm() -> &'static [f32] {
    static PCM: OnceLock<Vec<f32>> = OnceLock::new();
    PCM.get_or_init(|| samples(&assets::analysis_tone_stereo()))
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_tone() -> Vec<f32> {
    samples(&assets::waveform_tone_tone())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_low() -> Vec<f32> {
    samples(&assets::waveform_tone_low())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_mid() -> Vec<f32> {
    samples(&assets::waveform_tone_mid())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_high() -> Vec<f32> {
    samples(&assets::waveform_tone_high())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_half() -> Vec<f32> {
    samples(&assets::analysis_values_half())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_square() -> Vec<f32> {
    samples(&assets::analysis_values_square())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn analysis_silence() -> Vec<f32> {
    samples(&assets::analysis_values_silence())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_tiny() -> Vec<f32> {
    samples(&assets::analysis_values_tiny())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_opposed() -> Vec<f32> {
    samples(&assets::analysis_values_opposed())
}

/// Prepared input for analysis tests.
#[kithara::fixture]
#[must_use]
pub fn waveform_mix() -> Vec<f32> {
    samples(&assets::waveform_mix_full_spectrum())
}

/// Prepared input for waveform bucket tests.
#[kithara::fixture]
#[must_use]
pub fn bucket_ranges() -> Vec<f32> {
    samples(&assets::bucket_input_ranges())
}

/// Prepared input for waveform bucket tests.
#[kithara::fixture]
#[must_use]
pub fn bucket_components() -> Vec<f32> {
    samples(&assets::bucket_input_components())
}

/// Prepared input for waveform bucket tests.
#[kithara::fixture]
#[must_use]
pub fn bucket_short() -> Vec<f32> {
    samples(&assets::bucket_input_short())
}

/// Prepared input for waveform bucket tests.
#[kithara::fixture]
#[must_use]
pub fn bucket_sine() -> Vec<f32> {
    samples(&assets::bucket_input_sine())
}

/// Prepared two-second peak-envelope carriers, in low, burst, low-mid, high-mid, high order.
#[kithara::fixture]
#[must_use]
pub fn waveform_peak_tones() -> [Vec<f32>; 5] {
    [
        assets::waveform_peak_tone_low(),
        assets::waveform_peak_tone_burst(),
        assets::waveform_peak_tone_low_mid(),
        assets::waveform_peak_tone_high_mid(),
        assets::waveform_peak_tone_high(),
    ]
    .map(|asset| samples(&asset))
}

#[kithara::fixture]
#[must_use]
pub fn waveform_peak_clicks() -> Vec<f32> {
    samples(&assets::analysis_values_peak_clicks())
}

/// Stereo PCM and three pairs of peak and mean square from `FFmpeg`.
pub type LocalPeakCase = (Vec<f32>, [(f64, f64); 3]);

/// Antiphase level change, impulse and near-Nyquist tone, in reference order.
///
/// # Panics
/// Panics if the fixture store lacks a record or the reference size differs.
#[kithara::fixture]
#[must_use]
pub fn local_peak_cases() -> [LocalPeakCase; 3] {
    let bytes = assets::local_peak_reference_default().bytes();
    let (values, rest) = bytes.as_chunks::<{ size_of::<f64>() }>();
    assert!(rest.is_empty());
    assert_eq!(values.len(), 18);
    let inputs = [
        assets::local_peak_pcm_antiphase(),
        assets::local_peak_pcm_impulse(),
        assets::local_peak_pcm_treble(),
    ];
    std::array::from_fn(|case| {
        let blocks = std::array::from_fn(|block| {
            let at = (case * 3 + block) * 2;
            (
                f64::from_le_bytes(values[at]),
                f64::from_le_bytes(values[at + 1]),
            )
        });
        (samples(&inputs[case]), blocks)
    })
}
