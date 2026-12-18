/// Make a decoded sample safe downstream.
///
/// Non-finite values, subnormals, and `-0.0` become `+0.0`.
#[must_use]
#[inline]
pub fn sanitize_sample(sample: f32) -> f32 {
    kithara_sample::sanitize::<f32>(sample)
}
