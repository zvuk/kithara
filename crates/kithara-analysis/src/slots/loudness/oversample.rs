use std::f64::consts::PI;

use num_traits::ToPrimitive;

pub(super) use crate::consts::{
    LOCAL_CENTER as CENTER, LOCAL_LOOKAHEAD as LOOKAHEAD, LOCAL_TAPS as TAPS,
};

/// Four phases of the same unweighted source reconstruction filter.
#[derive(Clone)]
pub(super) struct Oversampler {
    phases: [[f64; TAPS]; 4],
}

impl Default for Oversampler {
    fn default() -> Self {
        let normalization = bessel(9.0);
        let mut phases = [[0.0; TAPS]; 4];
        phases[0][CENTER] = 1.0;
        for (phase, fraction) in [(1, 0.25), (2, 0.5)] {
            let mut sine = (PI * fraction).sin();
            for (index, tap) in phases[phase].iter_mut().enumerate() {
                let distance = index.to_f64().expect("filter index fits f64")
                    - CENTER.to_f64().expect("filter center fits f64")
                    - fraction;
                let window = 2.0 * distance / TAPS.to_f64().expect("filter length fits f64");
                *tap = sine / (PI * distance)
                    * bessel(9.0 * (1.0 - window * window).max(0.0).sqrt())
                    / normalization;
                sine = -sine;
            }
        }
        phases[3] = std::array::from_fn(|index| phases[1][TAPS - 1 - index]);
        Self { phases }
    }
}

impl Oversampler {
    pub(super) fn sample(&self, phase: usize, sample: impl Fn(usize) -> f64) -> f64 {
        self.phases[phase]
            .iter()
            .enumerate()
            .map(|(index, tap)| sample(index) * tap)
            .sum()
    }
}

fn bessel(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for index in 1..=64 {
        term *= (x / (2.0 * f64::from(index))).powi(2);
        sum += term;
        if term <= sum * f64::EPSILON {
            break;
        }
    }
    sum
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_test_fixtures::analysis_fixtures::local_impulse_reference;
    use kithara_test_utils::kithara;

    use super::{CENTER, Oversampler};

    #[kithara::test]
    fn ffmpeg_impulse_stays_at_media_zero(local_impulse_reference: [f64; 4]) {
        let filter = Oversampler::default();
        for (phase, expected) in local_impulse_reference.into_iter().enumerate() {
            let actual = filter.sample(phase, |index| if index == CENTER { 1.0 } else { 0.0 });
            assert!((actual - expected).abs() <= 1e-12);
        }
    }
}
