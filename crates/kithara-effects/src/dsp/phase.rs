use std::num::NonZeroU32;

pub(crate) fn phase_increment(rate: NonZeroU32, lfo_rate: impl Into<f64>) -> f64 {
    lfo_rate.into() / f64::from(rate.get())
}

pub(crate) fn wrap_phase(next: f64) -> f64 {
    if next >= 1.0 {
        next - next.floor()
    } else {
        next
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_test_utils::kithara;

    use super::{phase_increment, wrap_phase};

    #[kithara::test]
    fn phase_increment_scales_lfo_by_sample_rate() {
        let rate = NonZeroU32::new(48_000).expect("sample rate");
        assert_eq!(phase_increment(rate, 0.5), 0.5 / 48_000.0);
    }

    #[kithara::test]
    fn wrap_phase_folds_whole_turns() {
        assert_eq!(wrap_phase(0.25), 0.25);
        assert_eq!(wrap_phase(1.0), 0.0);
        assert_eq!(wrap_phase(1.75), 0.75);
    }
}
