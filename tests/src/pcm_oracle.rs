//! Independently prepared PCM references for immutable named assets.

use anyhow::{Context, Result};
pub use cochlea_features::Audio;

/// Read full independently decoded PCM prepared with an immutable named asset.
///
/// # Errors
/// Returns an error for a missing or invalid prepared reference.
pub fn prepared(asset: &kithara_test_fixtures::asset::Asset) -> Result<Audio> {
    let reference =
        kithara_test_fixtures::reference::audio(asset).context("prepared audio reference")?;
    Ok(Audio {
        samples: reference.samples,
        sample_rate: reference.sample_rate,
        channels: reference.channels,
    })
}

/// Read the exact independently probed presentation of an immutable named asset.
///
/// # Errors
/// Returns an error if its declared presentation is not an exact native frame
/// count, or if the prepared reference is missing or invalid.
pub fn prepared_native(asset: &kithara_test_fixtures::asset::Asset) -> Result<Audio> {
    let reference =
        kithara_test_fixtures::reference::audio(asset).context("prepared native reference")?;
    let frames = reference
        .presentation_frames
        .context("reference has no exact positive declared native presentation")?;
    let samples = usize::try_from(frames.get())?
        .checked_mul(usize::from(reference.channels))
        .context("reference presentation sample count overflows")?;
    let mut audio = Audio {
        samples: reference.samples,
        sample_rate: reference.sample_rate,
        channels: reference.channels,
    };
    audio.samples.truncate(samples);
    Ok(audio)
}
