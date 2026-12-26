use std::num::NonZeroU32;

use kithara_dsp::{
    envelope::AttackPoles,
    filter::{FilterError, OnePoleLowPass},
};
use num_traits::ToPrimitive;

use crate::consts;

/// Cascaded attack poles and a timed first-pole release, with reduction-averaged make-up.
#[derive(Debug)]
pub(super) struct Dynamics {
    rate: NonZeroU32,
    release_seconds: f64,
    reduction: AttackPoles,
    makeup: OnePoleLowPass<2>,
    makeup_weight: f64,
}

impl Dynamics {
    pub(super) fn new(rate: NonZeroU32) -> Result<Self, FilterError> {
        let mut state = Self {
            rate,
            release_seconds: consts::GLUE_RELEASE_SECONDS,
            reduction: AttackPoles::new(0.0, 0.0),
            makeup: OnePoleLowPass::new(makeup_coefficient(rate))?,
            makeup_weight: 0.0,
        };
        state.retune(rate)?;
        Ok(state)
    }

    pub(super) fn retune(&mut self, rate: NonZeroU32) -> Result<(), FilterError> {
        self.makeup.retune(makeup_coefficient(rate))?;
        self.rate = rate;
        self.retune_poles();
        Ok(())
    }

    pub(super) fn set_half_beat(&mut self, seconds: f64) {
        if seconds.is_finite() && seconds > 0.0 && seconds != self.release_seconds {
            self.release_seconds = seconds;
            self.retune_poles();
        }
    }

    fn retune_poles(&mut self) {
        let seconds_per_frame = f64::from(self.rate.get()).recip();
        let attack_step = -(-consts::GLUE_ATTACK_POLE_FACTOR * seconds_per_frame
            / consts::GLUE_ATTACK_SECONDS)
            .exp_m1();
        let release_step =
            -(-std::f64::consts::LN_10 * seconds_per_frame / self.release_seconds).exp_m1();
        self.reduction.retune(attack_step, release_step);
    }

    pub(super) fn reset(&mut self) {
        self.reduction.reset();
        self.makeup.reset();
        self.makeup_weight = 0.0;
    }

    /// True when silent input leaves no gain history. Both poles and the
    /// make-up average must be exact zero.
    pub(super) fn tail_exhausted(&self) -> bool {
        self.reduction.is_reset() && self.makeup_weight == 0.0
    }

    /// Weight the start by the strongest request in the current tail.
    /// A fourth-power curve gives little weight to the foot of the knee.
    /// From a 1 dB request through recovery, every frame has full weight.
    fn makeup_db(&mut self, applied: f64, requested: f64) -> Result<f64, FilterError> {
        // Five milliseconds of zero reduction keep the first attack audible.
        const PRIOR: f64 = 0.005 / consts::GLUE_MAKEUP_SECONDS;
        if self.makeup_weight < 1.0 {
            self.makeup_weight = self.makeup_weight.max(requested.min(1.0).powi(4));
        }
        if self.makeup_weight == 0.0 {
            return Ok(0.0);
        }
        let mut average = [(applied * self.makeup_weight)
            .to_f32()
            .expect("invariant: weighted reduction is bounded to 0..=6 dB")];
        let mut weight = [self
            .makeup_weight
            .to_f32()
            .expect("invariant: weight is in 0..=1")];
        self.makeup
            .process(&mut [&mut average[..], &mut weight[..]], 0..1)?;
        let average = f64::from(average[0]).min(consts::GLUE_MAX_REDUCTION_DB);
        if average < consts::GLUE_FLUSH_DB {
            self.makeup.reset();
            self.makeup_weight = 0.0;
            return Ok(0.0);
        }
        let filled = f64::from(weight[0]);
        Ok((average / (filled + PRIOR * (1.0 - filled))).min(consts::GLUE_MAX_REDUCTION_DB))
    }

    /// `None` marks settled neutral gain, allowing the owner to reset and copy input bits.
    pub(super) fn gain(&mut self, peak: f64, amount: f64) -> Result<Option<f32>, FilterError> {
        let requested = reduction_db(peak, amount);
        let mut request = [requested];
        self.reduction.process(&mut request);
        let applied = self.reduction.applied();
        let makeup = self.makeup_db(applied, requested)?;
        if amount == 0.0 && applied < consts::GLUE_SETTLED_DB && makeup < consts::GLUE_SETTLED_DB {
            return Ok(None);
        }
        Ok(Some(db_gain(makeup - applied)))
    }
}

fn makeup_coefficient(rate: NonZeroU32) -> f32 {
    (-1.0 / (f64::from(rate.get()) * consts::GLUE_MAKEUP_SECONDS))
        .exp()
        .to_f32()
        .expect("an exponential of a finite negative value fits f32")
}

/// Quadratic soft knee joining unity slope to the selected compression ratio.
fn reduction_db(peak: f64, amount: f64) -> f64 {
    if peak == 0.0 || amount == 0.0 {
        return 0.0;
    }
    let threshold = -12.0 * amount;
    let slope = 1.0 - (1.0 + 3.0 * amount).recip();
    let over = 20.0 * peak.log10() - threshold;
    let width = consts::GLUE_KNEE_DB * amount;
    let knee = if over <= -width * 0.5 {
        0.0
    } else if over < width * 0.5 {
        (over + width * 0.5).powi(2) / (2.0 * width)
    } else {
        over
    };
    (slope * knee).clamp(0.0, consts::GLUE_MAX_REDUCTION_DB)
}

fn db_gain(db: f64) -> f32 {
    (db * std::f64::consts::LN_10 / 20.0)
        .exp()
        .to_f32()
        .expect("gain for -6..=6 dB fits f32")
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn amount_controls_only_threshold_ratio_and_quadratic_knee() {
        for amount in [0.25_f64, 1.0 / 3.0, 0.5, 0.75, 1.0] {
            let threshold = -12.0 * amount;
            let width = 6.0 * amount;
            let slope = 1.0 - (1.0 + 3.0 * amount).recip();
            for (over, expected) in [
                (-width, 0.0),
                (0.0, slope * width / 8.0),
                (width, (slope * width).min(6.0)),
            ] {
                let peak = 10.0_f64.powf((threshold + over) / 20.0);
                assert!((reduction_db(peak, amount) - expected).abs() < 1e-12);
            }
        }
        assert_eq!(reduction_db(1.0, 0.0), 0.0);
        assert_eq!(reduction_db(1.0, 1.0), 6.0);
    }

    #[kithara::test]
    #[case(44_100)]
    #[case(48_000)]
    #[case(96_000)]
    fn attack_release_and_cap_follow_the_specified_poles(#[case] hz: u32) {
        let mut state = Dynamics::new(NonZeroU32::new(hz).unwrap()).unwrap();
        for _ in 0..hz * 3 / 100 {
            let _ = state.gain(1.0, 1.0).unwrap();
        }
        assert!((state.reduction.applied() / 6.0 - (1.0 - (-1.0_f64).exp())).abs() < 0.002);
        for _ in 0..hz / 2 {
            let _ = state.gain(1.0, 1.0).unwrap();
            assert!(state.reduction.applied() <= 6.0);
        }
        let settled = state.reduction.applied();
        for _ in 0..hz / 4 {
            let _ = state.gain(0.0, 1.0).unwrap();
        }
        assert!((state.reduction.applied() / settled - 0.1).abs() < 0.001);
    }

    #[kithara::test]
    fn makeup_averages_applied_reduction_and_decays_through_silence() {
        let rate = NonZeroU32::new(1000).unwrap();
        let mut state = Dynamics::new(rate).unwrap();
        let mut average = 0.0;
        let mut weight = 0.005;
        let step = -(-0.001_f64).exp_m1();
        for peak in std::iter::repeat_n(1.0, 2000).chain(std::iter::repeat_n(0.0, 7000)) {
            let gain = state.gain(peak, 1.0).unwrap().expect("active Amount");
            let applied = state.reduction.applied();
            average += step * (applied - average);
            weight += step * (1.0 - weight);
            let expected = average / weight;
            let actual_makeup = 20.0 * f64::from(gain).log10() + applied;
            assert!((actual_makeup - expected).abs() < 0.001);
        }
        assert!(average < 0.01, "silence must decay make-up to rest");
    }

    #[kithara::test]
    fn final_gain_does_not_scale_reduction_by_amount_again() {
        let mut state = Dynamics::new(NonZeroU32::new(48_000).unwrap()).unwrap();
        let mut average = 0.0;
        let mut weight = 0.005;
        let step = -(-1.0 / 48_000.0_f64).exp_m1();
        for _ in 0..480 {
            let gain = state.gain(1.0, 0.25).unwrap().expect("active Amount");
            let applied = state.reduction.applied();
            average += step * (applied - average);
            weight += step * (1.0 - weight);
            let expected = average / weight;
            let actual_db = 20.0 * f64::from(gain).log10();
            assert!((actual_db - (expected - applied)).abs() < 0.0001);
        }
    }

    #[kithara::test]
    fn active_amount_silence_flushes_poles_and_makeup_without_subnormals() {
        let mut state = Dynamics::new(NonZeroU32::new(1000).unwrap()).unwrap();
        for _ in 0..2000 {
            let _ = state.gain(1.0, 1.0).unwrap();
        }
        assert!(!state.tail_exhausted());
        for _ in 0..60_000 {
            let gain = state.gain(0.0, 1.0).unwrap().expect("active Amount");
            let applied = state.reduction.applied();
            let makeup = 20.0 * f64::from(gain).log10() + applied;
            assert!(!applied.is_subnormal() && !makeup.is_subnormal());
        }
        assert_eq!(state.reduction.applied().to_bits(), 0.0_f64.to_bits());
        let gain = state.gain(0.0, 1.0).unwrap().expect("active Amount");
        assert_eq!(gain.to_bits(), 1.0_f32.to_bits());
        assert!(state.tail_exhausted());
    }
}

#[cfg(test)]
mod tempo_tests;
