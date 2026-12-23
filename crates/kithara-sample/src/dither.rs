use crate::round_pcm16_scaled;

/// Caller-owned TPDF state for an intentional reduction from f32 to signed PCM16.
/// Each written sample consumes two consecutive `SplitMix64` draws, including non-finite inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TpdfDither {
    state: u64,
}

impl TpdfDither {
    /// Use `seed` as the initial generator state.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    #[inline]
    fn noise(&mut self) -> f64 {
        let first = self.uniform();
        first - self.uniform()
    }

    /// Add TPDF in output LSB, round ties away from zero, then saturate.
    /// `NaN` maps to zero. Infinities map to their respective rail.
    #[must_use]
    #[inline]
    pub fn quantize(&mut self, value: f32) -> i16 {
        let noise = self.noise();
        let scaled = f64::from(value) * 32768.0;
        round_pcm16_scaled(if value.is_finite() {
            scaled + noise
        } else {
            scaled
        })
    }

    /// Return the current generator state for continuation or parity checks.
    #[must_use]
    pub const fn state(&self) -> u64 {
        self.state
    }

    #[inline]
    fn uniform(&mut self) -> f64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        f64::from(u32::try_from(value >> 40).expect("invariant: high 24 bits fit u32"))
            * (1.0 / 16_777_216.0)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::TpdfDither;

    #[kithara::test]
    fn seed_zero_noise_moments_and_quantized_error() {
        let mut noise = TpdfDither::new(0);
        let mut quantizer = noise.clone();
        let mut sum = 0.0;
        let mut squares = 0.0;
        let mut products = 0.0;
        let mut previous = 0.0;
        let mut error = 0.0;
        let mut prefix = Vec::new();
        let count = 1 << 18;
        for index in 0..count {
            let draw = noise.noise();
            assert!(draw.abs() < 1.0);
            sum += draw;
            squares += draw * draw;
            if index % 2 == 0 {
                previous = draw;
            } else {
                products += previous * draw;
            }
            let code = quantizer.quantize(0.25 / 32768.0);
            if index < 8 {
                prefix.push(code);
            }
            let delta = f64::from(code) - 0.25;
            assert!(delta.abs() <= 1.5);
            error += delta;
        }
        assert_eq!(prefix, [1, -1, 0, 0, 0, 0, 0, 0]);
        assert!((sum / f64::from(count)).abs() < 0.005);
        assert!((squares / f64::from(count) - 1.0 / 6.0).abs() < 0.005);
        assert!((products / f64::from(count / 2)).abs() < 0.005);
        assert!((error / f64::from(count)).abs() < 0.005);
        assert_eq!(quantizer.state(), noise.state());
    }
}
