use std::num::NonZeroUsize;

#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    feature = "resample-glide",
    feature = "resample-rubato",
))]
use num_traits::cast::ToPrimitive;

use crate::{RatioGlide, ResamplerCapabilities, ResamplerError, ResamplerMode};

pub enum ResamplerProcessTag {}

pub type ResamplerProcess = kithara_signal::FramePair<ResamplerProcessTag>;

/// Ceil a scaled frame count to `usize`, saturating at `usize::MAX`.
///
/// Non-finite or non-positive values become `0`.
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    feature = "resample-glide",
    feature = "resample-rubato",
))]
pub(crate) fn ceil_to_frames(scaled: f64) -> usize {
    let frames = scaled.ceil();
    if !frames.is_finite() || frames <= 0.0 {
        return 0;
    }
    frames.to_usize().unwrap_or(usize::MAX)
}

/// Standalone planar audio resampler.
pub trait Resampler<T = f32>: Send + 'static {
    fn capabilities(&self) -> ResamplerCapabilities;

    fn channels(&self) -> NonZeroUsize;

    /// Return optional real-time controls advertised by this backend.
    fn control_mut(&mut self) -> Option<&mut dyn ResamplerControl<T>> {
        None
    }

    /// Drain backend-owned tail frames into caller-owned planar output buffers.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerError`] if the backend cannot flush its tail into the
    /// given buffers.
    fn drain_into_buffer(&mut self, output: &mut [&mut [T]]) -> Result<usize, ResamplerError> {
        let _ = output;
        Ok(0)
    }

    /// Process the final caller-supplied input block before draining backend tail.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerError`] under the same conditions as
    /// [`Self::process_into_buffer`].
    fn flush_into_buffer(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
    ) -> Result<ResamplerProcess, ResamplerError> {
        self.process_into_buffer(input, output)
    }

    fn input_frames_max(&self) -> usize;

    fn input_frames_next(&self) -> usize;

    fn mode(&self) -> ResamplerMode;

    fn output_delay(&self) -> usize {
        0
    }

    fn output_frames_for_input(&self, input_frames: usize) -> usize;

    fn output_frames_max(&self) -> usize;

    fn output_frames_next(&self) -> usize;

    /// Process one planar input block into a call-scoped planar output view.
    /// Rebuild the mutable channel view before each call.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerError`] when the buffers do not match the backend
    /// contract or processing fails.
    fn process_into_buffer(
        &mut self,
        input: &[&[T]],
        output: &mut [&mut [T]],
    ) -> Result<ResamplerProcess, ResamplerError>;

    fn reset(&mut self);
}

/// Optional real-time controls for variable-ratio resamplers.
pub trait ResamplerControl<T = f32>: Resampler<T> {
    /// Glide from the current ratio to the target over a fixed output-frame
    /// duration.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerError`] when the backend does not support glide or
    /// the target ratio is outside its configured range.
    fn glide_ratio(&mut self, glide: RatioGlide) -> Result<(), ResamplerError>;

    /// Set the source cursor ratio used for subsequent output frames.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerError`] when the backend does not support the ratio
    /// or the ratio is outside its configured range.
    fn set_ratio(&mut self, ratio: f64) -> Result<(), ResamplerError>;
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::ceil_to_frames;

    #[kithara::test(native)]
    fn ceil_to_frames_ceils_finite_positives() {
        assert_eq!(ceil_to_frames(1.1), 2);
        assert_eq!(ceil_to_frames(2.0), 2);
    }

    #[kithara::test(native)]
    fn ceil_to_frames_rejects_non_positive_and_non_finite() {
        assert_eq!(ceil_to_frames(0.0), 0);
        assert_eq!(ceil_to_frames(-1.0), 0);
        assert_eq!(ceil_to_frames(f64::NAN), 0);
        assert_eq!(ceil_to_frames(f64::INFINITY), 0);
    }

    #[kithara::test(native)]
    fn ceil_to_frames_saturates_at_usize_max() {
        assert_eq!(ceil_to_frames(f64::MAX), usize::MAX);
    }
}
