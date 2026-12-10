use num_traits::ToPrimitive;

use super::super::quantize::IntegerCorrection;
use crate::{ExponentialApproach, consts};

/// Transient advances an approach cursor evaluated ahead of its frames, the
/// next one at `advances[next]`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Transients {
    advances: [Option<f64>; consts::TRANSIENT_BLOCK],
    next: usize,
    correction: Option<(u64, IntegerCorrection)>,
}

impl Default for Transients {
    fn default() -> Self {
        Self {
            advances: [None; consts::TRANSIENT_BLOCK],
            next: consts::TRANSIENT_BLOCK,
            correction: None,
        }
    }
}

impl Transients {
    /// Refills only the representable elapsed-time prefix; the rest stays absent.
    #[inline(never)]
    pub(super) fn fill(&mut self, curve: ExponentialApproach, elapsed_base: u64, start: u64) {
        let mut advances = [None; consts::TRANSIENT_BLOCK];
        if let Some(first) = elapsed_base.checked_add(start) {
            let count = (u64::MAX - first)
                .to_usize()
                .unwrap_or(usize::MAX)
                .saturating_add(1)
                .min(consts::TRANSIENT_BLOCK);
            for (offset, advance) in (0_u64..).zip(&mut advances).take(count) {
                *advance = (first + offset)
                    .to_f64()
                    .and_then(|elapsed| curve.transient_advance(elapsed));
            }
        }
        self.advances = advances;
        self.next = 0;
    }

    #[inline(always)]
    pub(super) fn take(
        &mut self,
        curve: ExponentialApproach,
        elapsed_base: u64,
        frame: u64,
    ) -> Option<f64> {
        if self.next >= consts::TRANSIENT_BLOCK {
            self.fill(curve, elapsed_base, frame);
        }
        let advance = self.advances[self.next];
        self.next += 1;
        advance
    }

    #[inline(always)]
    pub(super) fn integer_advance(&mut self, elapsed: u64, transient: f64) -> Option<u128> {
        let key = transient.to_bits();
        if let Some((_, correction)) = self.correction.as_ref().filter(|(bits, _)| *bits == key) {
            correction.apply(u128::from(elapsed))
        } else {
            let correction = IntegerCorrection::new(transient)?;
            let value = correction.apply(u128::from(elapsed));
            if self
                .advances
                .get(self.next)
                .is_some_and(|next| next.is_some_and(|next| next.to_bits() == key))
            {
                self.correction = Some((key, correction));
            }
            value
        }
    }
}
