use std::num::NonZeroU32;

use kithara_dsp::{
    envelope::AttackPoles,
    filter::{FilterError, OnePoleLowPass},
};
use num_traits::ToPrimitive;

use crate::consts;

#[derive(Debug)]
enum Makeup {
    Native(OnePoleLowPass<1>),
    Wide(f64),
}

impl Makeup {
    fn reset(&mut self) {
        match self {
            Self::Native(filter) => filter.reset(),
            Self::Wide(value) => *value = 0.0,
        }
    }

    fn step(&mut self, applied: f64, step: f64) -> Result<f64, FilterError> {
        match self {
            Self::Native(filter) => {
                filter.retune(feedback(step))?;
                let mut average = [applied
                    .to_f32()
                    .expect("invariant: reduction is bounded to 0..=6 dB")];
                filter.process(&mut [&mut average[..]], 0..1)?;
                Ok(f64::from(average[0]))
            }
            Self::Wide(value) => Ok(one_pole_step(value, &[applied], step)),
        }
    }
}

fn one_pole_step(state: &mut f64, samples: &[f64], step: f64) -> f64 {
    for &sample in samples {
        *state += step * (sample - *state);
    }
    *state
}

/// Cascaded attack poles and a timed first-pole release, with reduction-averaged make-up.
#[derive(Debug)]
pub(super) struct Dynamics {
    rate: NonZeroU32,
    release_seconds: f64,
    reduction: AttackPoles,
    makeup: Makeup,
    elapsed: f64,
    initial: f64,
    steady: f64,
}

impl Dynamics {
    pub(super) fn try_new(rate: NonZeroU32) -> Result<Self, FilterError> {
        let mut state = Self {
            rate,
            release_seconds: consts::GLUE_RELEASE_SECONDS,
            reduction: AttackPoles::new(0.0, 0.0),
            makeup: Makeup::Native(OnePoleLowPass::new(0.0)?),
            elapsed: 0.0,
            initial: 0.0,
            steady: 0.0,
        };
        state.retune(rate)?;
        Ok(state)
    }

    pub(super) fn with_wide_makeup(mut self) -> Self {
        self.makeup = Makeup::Wide(0.0);
        self
    }

    /// `None` marks settled neutral gain, allowing the owner to reset and copy input bits.
    pub(super) fn gain(&mut self, peak: f64, amount: f64) -> Result<Option<f32>, FilterError> {
        self.working_gain(peak, amount).map(|gain| {
            gain.map(|value| {
                value
                    .to_f32()
                    .expect("invariant: gain for -6..=6 dB fits f32")
            })
        })
    }

    pub(super) fn working_gain(
        &mut self,
        peak: f64,
        amount: f64,
    ) -> Result<Option<f64>, FilterError> {
        let requested = reduction_db(peak, amount);
        let mut request = [requested];
        self.reduction.process(&mut request);
        let applied = self.reduction.applied();
        let makeup = self.makeup_db(applied)?;
        if amount == 0.0 && applied < consts::GLUE_SETTLED_DB && makeup < consts::GLUE_SETTLED_DB {
            return Ok(None);
        }
        Ok(Some(db_gain(makeup - applied)))
    }

    fn makeup_db(&mut self, applied: f64) -> Result<f64, FilterError> {
        let hz = f64::from(self.rate.get());
        let elapsed = (self.elapsed + applied / (consts::GLUE_MAX_REDUCTION_DB * hz)).min(1.0);
        let step = if elapsed == 0.0 {
            self.initial
        } else if elapsed >= 1.0 {
            self.steady
        } else {
            (hz * elapsed).recip().clamp(self.steady, self.initial)
        };
        let average = self.makeup.step(applied, step)?;
        self.elapsed = elapsed;
        if average < consts::GLUE_FLUSH_DB {
            self.makeup.reset();
            if self.reduction.is_reset() {
                self.elapsed = 0.0;
            }
            return Ok(0.0);
        }
        Ok(average.min(consts::GLUE_MAX_REDUCTION_DB))
    }

    pub(super) fn reset(&mut self) {
        self.reduction.reset();
        self.makeup.reset();
        self.elapsed = 0.0;
    }

    pub(super) fn retune(&mut self, rate: NonZeroU32) -> Result<(), FilterError> {
        let frame = f64::from(rate.get()).recip();
        let steady = -(-frame / consts::GLUE_MAKEUP_SECONDS).exp_m1();
        if let Makeup::Native(filter) = &mut self.makeup {
            filter.retune(feedback(steady))?;
        }
        self.steady = steady;
        self.initial = -(-frame / consts::GLUE_ATTACK_SECONDS).exp_m1();
        self.rate = rate;
        self.retune_poles();
        Ok(())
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

    pub(super) fn set_half_beat(&mut self, seconds: f64) {
        if (0.03..=30.0).contains(&seconds) && seconds != self.release_seconds {
            self.release_seconds = seconds;
            self.retune_poles();
        }
    }

    /// True when silent input leaves no gain history. Both poles and the
    /// make-up average must be exact zero.
    pub(super) fn tail_exhausted(&self) -> bool {
        self.reduction.is_reset() && self.elapsed == 0.0
    }
}

fn feedback(step: f64) -> f32 {
    (1.0 - step)
        .to_f32()
        .expect("invariant: finite feedback fits f32")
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

fn db_gain(db: f64) -> f64 {
    (db * std::f64::consts::LN_10 / f64::from(consts::DB_DIVISOR)).exp()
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
        let mut state = Dynamics::try_new(NonZeroU32::new(hz).unwrap()).unwrap();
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
        let rate = consts::MILLISECOND_RATE;
        let mut state = Dynamics::try_new(rate).unwrap();
        let mut average = 0.0;
        let mut elapsed = 0.0_f64;
        let hz = 1000.0;
        for peak in std::iter::repeat_n(1.0, 2000).chain(std::iter::repeat_n(0.0, 7000)) {
            let gain = state.gain(peak, 1.0).unwrap().expect("active Amount");
            let applied = state.reduction.applied();
            elapsed = (elapsed + applied / (6.0 * hz)).min(1.0);
            let step = if elapsed >= 1.0 {
                -(-1.0 / hz).exp_m1()
            } else {
                (hz * elapsed).recip().min(-(-1.0 / (0.03 * hz)).exp_m1())
            };
            average += step * (applied - average);
            let expected = average;
            let actual_makeup = 20.0 * f64::from(gain).log10() + applied;
            assert!((actual_makeup - expected).abs() < 0.001);
        }
        assert!(average < 0.01, "silence must decay make-up to rest");
    }

    #[kithara::test]
    fn final_gain_does_not_scale_reduction_by_amount_again() {
        let mut state = Dynamics::try_new(consts::TEST_RATE).unwrap();
        let mut average = 0.0;
        let mut elapsed = 0.0_f64;
        let hz = 48_000.0;
        for _ in 0..480 {
            let gain = state.gain(1.0, 0.25).unwrap().expect("active Amount");
            let applied = state.reduction.applied();
            elapsed = (elapsed + applied / (6.0 * hz)).min(1.0);
            let step = if elapsed >= 1.0 {
                -(-1.0 / hz).exp_m1()
            } else {
                (hz * elapsed).recip().min(-(-1.0 / (0.03 * hz)).exp_m1())
            };
            average += step * (applied - average);
            let expected = average;
            let actual_db = 20.0 * f64::from(gain).log10();
            assert!((actual_db - (expected - applied)).abs() < 0.0001);
        }
    }

    #[kithara::test]
    fn active_amount_silence_flushes_poles_and_makeup_without_subnormals() {
        let mut state = Dynamics::try_new(consts::MILLISECOND_RATE).unwrap();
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

    fn recover(state: &mut Dynamics, hz: u32, bpm: u32, millis: u32, blocks: &[u32]) -> f64 {
        let seconds = 30.0 / f64::from(bpm);
        let initial = state.reduction.applied();
        let frames = hz * millis / 1000;
        let mut elapsed = 0;
        for block in blocks.iter().cycle() {
            state.set_half_beat(seconds);
            let end = frames.min(elapsed + block);
            for _ in elapsed..end {
                let _ = state.gain(0.1, 1.0).expect("below threshold");
            }
            elapsed = end;
            let expected = initial * 10.0_f64.powf(-f64::from(elapsed) / (f64::from(hz) * seconds));
            assert!((state.reduction.applied() - expected).abs() < 1e-9);
            if elapsed == frames {
                break;
            }
        }
        state.reduction.applied()
    }

    #[kithara::test]
    #[case(44_100)]
    #[case(48_000)]
    #[case(96_000)]
    fn master_release_tracks_elapsed_beats_across_blocks(#[case] hz: u32) {
        let rate = NonZeroU32::new(hz).expect("fixture rate");
        for blocks in [&[64][..], &[37, 64, 13, 50, 1, 63]] {
            for (bpm, millis, expected) in [
                (100, 300, 0.60),
                (120, 250, 0.60),
                (125, 240, 0.60),
                (150, 200, 0.60),
                (100, 150, 1.90),
            ] {
                let mut state = Dynamics::try_new(rate).expect("fixture dynamics");
                for _ in 0..hz / 2 {
                    let _ = state.gain(1.0, 1.0).expect("full reduction");
                }
                assert!((state.reduction.applied() - 6.0).abs() < 0.05);
                let residual = recover(&mut state, hz, bpm, millis, blocks);
                assert!((residual - expected).abs() <= 0.05);
                if millis == 150 {
                    let after = recover(&mut state, hz, 150, 200, blocks);
                    assert!((after - 0.19).abs() <= 0.05);
                }
            }
        }
    }

    #[kithara::test]
    fn release_survives_invalid_durations_and_rate_changes() {
        let mut state = Dynamics::try_new(consts::TEST_RATE).unwrap();
        for _ in 0..24_000 {
            let _ = state.gain(1.0, 1.0).unwrap();
        }
        state.set_half_beat(0.30);
        for duration in [f64::NAN, f64::INFINITY, -1.0, 0.0, 0.029, 30.001] {
            state.set_half_beat(duration);
            assert_eq!(state.release_seconds, 0.30);
        }
        for _ in 0..7200 {
            let _ = state.gain(0.1, 1.0).unwrap();
        }
        assert!((state.reduction.applied() - 1.90).abs() <= 0.05);
        let elapsed = state.elapsed;
        state.retune(NonZeroU32::new(96_000).unwrap()).unwrap();
        assert_eq!(elapsed, state.elapsed);
        assert!((recover(&mut state, 96_000, 150, 200, &[37, 64]) - 0.19).abs() <= 0.05);
        for duration in [0.03, 30.0] {
            state.set_half_beat(duration);
            assert_eq!(state.release_seconds, duration);
        }
    }
}
