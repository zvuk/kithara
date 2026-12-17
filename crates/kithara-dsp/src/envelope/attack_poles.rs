/// Poles below this magnitude snap to zero, so a long decay never reaches subnormals.
const FLUSH: f64 = 1e-12;

/// Two cascaded attack poles over a reduction request: the first pole follows the
/// request with the attack coefficient while the request exceeds it and with the
/// release coefficient otherwise; the second pole follows the first with the attack
/// coefficient and drops to it instantly. The request is gain reduction in dB (f64).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AttackPoles {
    first: f64,
    applied: f64,
    attack_step: f64,
    release_step: f64,
}

impl AttackPoles {
    /// Start at zero reduction with the caller's per-sample coefficients.
    #[must_use]
    pub fn new(attack_step: f64, release_step: f64) -> Self {
        Self {
            attack_step,
            release_step,
            first: 0.0,
            applied: 0.0,
        }
    }

    /// Reduction the next request applies from.
    #[must_use]
    pub fn applied(&self) -> f64 {
        self.applied
    }

    /// Whether construction, reset or a long decay left no residual history.
    #[must_use]
    pub fn is_reset(&self) -> bool {
        self.first == 0.0 && self.applied == 0.0
    }

    /// Replace requests with ordered applied reductions; return their count. No sanitization or
    /// domain clamp.
    ///
    /// The two poles run as two passes so the second reads the first pole's output from the
    /// slice. One pass that reads the first pole's state instead is the hand-rolled smoother
    /// shape that `smoothing_primitive_sites` denies.
    ///
    /// A pole below the flush level snaps to zero, so a long decay never reaches subnormals.
    pub fn process(&mut self, requests: &mut [f64]) -> usize {
        for request in requests.iter_mut() {
            let step = if *request > self.first {
                self.attack_step
            } else {
                self.release_step
            };
            self.first += step * (*request - self.first);
            if self.first.abs() < FLUSH {
                self.first = 0.0;
            }
            *request = self.first;
        }
        for first in requests.iter_mut() {
            if *first < self.applied {
                self.applied = *first;
            } else {
                self.applied += self.attack_step * (*first - self.applied);
            }
            if self.applied.abs() < FLUSH {
                self.applied = 0.0;
            }
            *first = self.applied;
        }
        requests.len()
    }

    /// Retune the coefficients, preserving the poles.
    pub fn retune(&mut self, attack_step: f64, release_step: f64) {
        self.attack_step = attack_step;
        self.release_step = release_step;
    }

    /// Forget the reduction, preserving the coefficients.
    pub fn reset(&mut self) {
        self.first = 0.0;
        self.applied = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    /// Per-request form of the two poles. `process` runs the same arithmetic in two
    /// slice passes; this walks one request at a time.
    fn scalar_law(
        attack_step: f64,
        release_step: f64,
        first: &mut f64,
        applied: &mut f64,
        requests: &mut [f64],
    ) {
        for request in requests.iter_mut() {
            let step = if *request > *first {
                attack_step
            } else {
                release_step
            };
            *first += step * (*request - *first);
            if *first < *applied {
                *applied = *first;
            } else {
                *applied += attack_step * (*first - *applied);
            }
            *request = *applied;
        }
    }

    #[kithara::test]
    fn applied_reduction_matches_the_scalar_law_at_every_partition() {
        for (attack_step, release_step) in [
            (0.0, 0.0),
            (0.25, 0.9),
            (1.0, 0.0),
            (0.999_583_4, 0.1),
            (0.5, 1.0),
        ] {
            let mut envelope = AttackPoles::new(attack_step, release_step);
            let mut first = 0.0;
            let mut applied = 0.0;
            for count in [0, 1, 7, 255, 256, 257, 600] {
                let mut requests: Vec<f64> = (0..count)
                    .map(|index| *[0.0, 1.5, 4.0, 6.0, 2.0, 0.25].get(index % 6).unwrap())
                    .collect();
                let mut expected = requests.clone();
                scalar_law(
                    attack_step,
                    release_step,
                    &mut first,
                    &mut applied,
                    &mut expected,
                );
                assert_eq!(envelope.process(&mut requests), count);
                assert_eq!(
                    requests
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>(),
                    expected
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>()
                );
                assert_eq!(envelope.first.to_bits(), first.to_bits());
                assert_eq!(envelope.applied().to_bits(), applied.to_bits());
            }
        }
    }

    #[kithara::test]
    fn first_pole_selects_its_coefficient_and_the_second_snaps_while_falling() {
        let attack_step = 0.25;
        let release_step = 0.75;
        let mut poles = AttackPoles::new(attack_step, release_step);

        let mut request = [4.0];
        assert_eq!(poles.process(&mut request), 1);
        let attacked_first = attack_step * 4.0;
        let released_first = release_step * 4.0;
        assert_eq!(poles.first.to_bits(), attacked_first.to_bits());
        assert_ne!(poles.first.to_bits(), released_first.to_bits());
        assert_eq!(
            poles.applied().to_bits(),
            (attack_step * attacked_first).to_bits()
        );
        assert_ne!(poles.applied().to_bits(), poles.first.to_bits());

        let first_before = poles.first;
        let applied_before = poles.applied();
        let mut request = [4.0];
        assert_eq!(poles.process(&mut request), 1);
        let attacked_first = first_before + attack_step * (4.0 - first_before);
        let released_first = first_before + release_step * (4.0 - first_before);
        assert_eq!(poles.first.to_bits(), attacked_first.to_bits());
        assert_ne!(poles.first.to_bits(), released_first.to_bits());
        let followed = applied_before + attack_step * (attacked_first - applied_before);
        assert!(attacked_first > applied_before);
        assert_eq!(poles.applied().to_bits(), followed.to_bits());
        assert_ne!(poles.applied().to_bits(), attacked_first.to_bits());

        let first_before = poles.first;
        let applied_before = poles.applied();
        let mut request = [0.0];
        assert_eq!(poles.process(&mut request), 1);
        let attacked_first = first_before + attack_step * (0.0 - first_before);
        let released_first = first_before + release_step * (0.0 - first_before);
        assert!(released_first < applied_before);
        assert_eq!(poles.first.to_bits(), released_first.to_bits());
        assert_ne!(poles.first.to_bits(), attacked_first.to_bits());
        assert_eq!(poles.applied().to_bits(), released_first.to_bits());
        let smoothed = applied_before + attack_step * (released_first - applied_before);
        assert_ne!(poles.applied().to_bits(), smoothed.to_bits());
    }

    #[kithara::test]
    fn reset_zeroes_both_poles_and_retune_replaces_only_the_coefficients() {
        let mut poles = AttackPoles::new(0.25, 0.75);
        let mut requests = [4.0, 4.0];
        assert_eq!(poles.process(&mut requests), 2);
        let first = poles.first;
        let applied = poles.applied();
        assert_ne!(first.to_bits(), 0.0_f64.to_bits());
        assert_ne!(applied.to_bits(), 0.0_f64.to_bits());

        poles.retune(0.5, 0.125);
        assert_eq!(poles.first.to_bits(), first.to_bits());
        assert_eq!(poles.applied().to_bits(), applied.to_bits());
        assert_eq!(poles.attack_step.to_bits(), 0.5_f64.to_bits());
        assert_eq!(poles.release_step.to_bits(), 0.125_f64.to_bits());

        poles.reset();
        assert_eq!(poles.first.to_bits(), 0.0_f64.to_bits());
        assert_eq!(poles.applied().to_bits(), 0.0_f64.to_bits());
        assert_eq!(poles.attack_step.to_bits(), 0.5_f64.to_bits());
        assert_eq!(poles.release_step.to_bits(), 0.125_f64.to_bits());
    }

    #[kithara::test]
    fn a_long_release_flushes_both_poles_to_zero_without_subnormals() {
        let release_step = -(-0.004_f64).exp_m1();
        let mut poles = AttackPoles::new(release_step, release_step);
        poles.process(&mut [6.0; 2000]);
        assert_ne!(poles.applied().to_bits(), 0.0_f64.to_bits());
        assert!(!poles.is_reset());
        let mut retired = false;
        for _ in 0..20_000 {
            poles.process(&mut [0.0]);
            assert!(!poles.first.is_subnormal() && !poles.applied.is_subnormal());
            retired |= poles.first.to_bits() == 0.0_f64.to_bits()
                && poles.applied.to_bits() == 0.0_f64.to_bits();
        }
        assert!(
            retired,
            "a long release must retire both poles to exact zero"
        );
        assert!(poles.is_reset());
    }
}
