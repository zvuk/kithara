use kithara_platform::sync::Arc;

use crate::{Batch, Outcome, Protocol, Receipt, Seq, Target, When, publication::Decision};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct Book<P: Protocol> {
    #[field(get = available, vis = "pub(super)")]
    credits: usize,
    targets: usize,
    applied: Vec<Option<Seq>>,
    pending: Vec<Pending<P>>,
}

struct Pending<P: Protocol> {
    decision: Option<Arc<Decision>>,
    when: When<P::Clock>,
    seq: Seq,
    basis: Vec<(usize, Option<Seq>)>,
}

impl<P: Protocol> Book<P> {
    pub(super) fn new(credits: usize, targets: usize) -> Self {
        Self {
            credits,
            targets,
            applied: vec![None; targets],
            pending: Vec::with_capacity(credits),
        }
    }

    pub(super) fn admits(&self, batch: &Batch<P>) -> bool {
        batch
            .basis
            .iter()
            .all(|&(target, _)| target.index() < self.targets)
    }

    pub(super) fn basis(&self, target: P::Target, when: When<P::Clock>) -> Option<Seq> {
        self.basis_without(target, when, None)
    }

    /// The projected shift of `target` at `when` as if `skipped` were not pending.
    /// A batch that names `skipped` is judged against the basis `skipped` claimed
    /// for that same target.
    pub(super) fn basis_skipping(
        &self,
        target: P::Target,
        when: When<P::Clock>,
        skipped: Seq,
    ) -> Option<Seq> {
        if self.pending.iter().any(|pending| pending.seq == skipped) {
            self.basis_without(target, when, Some(skipped))
        } else {
            self.basis(target, when)
        }
    }

    fn basis_without(
        &self,
        target: P::Target,
        when: When<P::Clock>,
        skipped: Option<Seq>,
    ) -> Option<Seq> {
        if target.index() >= self.targets {
            return None;
        }
        self.projected_without(when, skipped).fold(
            self.applied[target.index()],
            |basis, pending| {
                if pending
                    .basis
                    .iter()
                    .any(|&(index, _)| index == target.index())
                {
                    Some(pending.seq)
                } else {
                    basis
                }
            },
        )
    }

    pub(super) fn cancel(&mut self, seq: Seq) {
        self.credits += 1;
        self.pending.retain(|pending| pending.seq != seq);
    }

    pub(super) fn current_pending(&self) -> impl Iterator<Item = Seq> + '_ {
        self.projected_without(When::Deferred, None)
            .map(|pending| pending.seq)
    }

    /// Pending batches that still project at `when`.
    ///
    /// `skipped` is left out. A later batch that named it is judged against the
    /// basis that batch claimed for each target, which is the basis the
    /// replacement inherits.
    fn projected_without(
        &self,
        when: When<P::Clock>,
        skipped: Option<Seq>,
    ) -> impl Iterator<Item = &Pending<P>> {
        let claimed = skipped.and_then(|skipped| {
            self.pending
                .iter()
                .find(|pending| pending.seq == skipped)
                .map(|pending| pending.basis.clone())
        });
        let mut ledger = self.applied.clone();
        self.pending
            .iter()
            .take_while(move |pending| pending.when <= when)
            .filter(move |pending| {
                if skipped == Some(pending.seq)
                    || pending
                        .decision
                        .as_ref()
                        .is_some_and(|decision| !decision.is_published())
                {
                    return false;
                }
                let current = pending.basis.iter().all(|&(index, expected)| {
                    let expected = match (skipped, expected) {
                        (Some(skipped), Some(named)) if named == skipped => {
                            claimed.as_ref().and_then(|claimed| {
                                claimed
                                    .iter()
                                    .find(|(claimed_index, _)| *claimed_index == index)
                                    .and_then(|(_, basis)| *basis)
                            })
                        }
                        _ => expected,
                    };
                    ledger[index] == expected
                });
                if current {
                    for &(index, _) in &pending.basis {
                        ledger[index] = Some(pending.seq);
                    }
                }
                current
            })
    }

    pub(super) fn reset(&mut self, targets: usize) {
        self.targets = targets;
        self.applied.fill(None);
        self.pending.clear();
    }

    pub(super) fn settle(&mut self, receipt: &Receipt<P>) {
        self.cancel(receipt.seq());
        if matches!(receipt.outcome(), Outcome::Applied { .. }) {
            for &(target, _) in &receipt.batch().basis {
                self.applied[target.index()] =
                    self.applied[target.index()].max(Some(receipt.seq()));
            }
        }
    }

    pub(super) fn spend(
        &mut self,
        when: When<P::Clock>,
        seq: Seq,
        basis: &[(P::Target, Option<Seq>)],
        decision: Option<Arc<Decision>>,
    ) {
        self.credits -= 1;
        if basis.is_empty() {
            return;
        }
        let index = self
            .pending
            .partition_point(|pending| (pending.when, pending.seq) < (when, seq));
        self.pending.insert(
            index,
            Pending {
                decision,
                when,
                seq,
                basis: basis
                    .iter()
                    .map(|&(target, basis)| (target.index(), basis))
                    .collect(),
            },
        );
    }
}
