use crate::protocol::{Seq, Target};

/// Last applied batch that shifted each target's time.
pub(super) struct Ledger {
    last: Vec<Option<Seq>>,
}

impl Ledger {
    pub(super) fn new(targets: usize) -> Self {
        Self {
            last: vec![None; targets],
        }
    }

    pub(super) fn copy_from(&mut self, applied: &Self) {
        self.last.copy_from_slice(&applied.last);
    }

    /// Whether every target of `basis` was last shifted by the batch it names.
    pub(super) fn is_current<T: Target>(&self, basis: &[(T, Option<Seq>)]) -> bool {
        basis
            .iter()
            .all(|&(target, expected)| self.last.get(target.index()) == Some(&expected))
    }

    pub(super) fn outdates<T: Target>(&self, basis: &[(T, Option<Seq>)]) -> bool {
        basis.iter().any(|&(target, basis)| {
            self.last
                .get(target.index())
                .copied()
                .flatten()
                .is_some_and(|current| basis < Some(current))
        })
    }

    /// Records `seq` as the last batch to shift each target of `basis`.
    pub(super) fn record<T: Target>(&mut self, basis: &[(T, Option<Seq>)], seq: Seq) {
        let shifted = self
            .last
            .iter_mut()
            .enumerate()
            .filter(|&(index, _)| basis.iter().any(|&(target, _)| target.index() == index));
        for (_, last) in shifted {
            *last = Some(seq);
        }
    }

    pub(super) fn reset(&mut self) {
        self.last.fill(None);
    }
}
