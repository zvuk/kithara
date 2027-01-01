use super::{ledger::Ledger, schedule::Schedule, sender::Sent};
use crate::{ChannelConfig, Protocol, PublicationState, Seq, When};

pub(super) struct Docket<P: Protocol> {
    pub(super) schedule: Schedule<P>,
    pub(super) ledger: Ledger,
    /// Scratch projection, copied from the applied ledger before each admission check.
    preparation: Ledger,
    projection: Vec<usize>,
    pub(super) parked: Vec<Sent<P>>,
    pub(super) committed: Vec<(P::Clock, Sent<P>)>,
    pub(super) arrived: Vec<Sent<P>>,
}

impl<P: Protocol> Docket<P> {
    pub(super) fn new(config: ChannelConfig) -> Self {
        let capacity = config.capacity.get();
        Self {
            schedule: Schedule::new(capacity),
            ledger: Ledger::new(config.targets),
            preparation: Ledger::new(config.targets),
            projection: Vec::with_capacity(capacity),
            parked: Vec::with_capacity(capacity),
            committed: Vec::with_capacity(capacity),
            arrived: Vec::with_capacity(capacity),
        }
    }

    pub(super) fn committed(&self, seq: Seq) -> Option<&[P::Command]> {
        self.committed
            .iter()
            .find_map(|(_, sent)| (sent.seq == seq).then_some(sent.batch.commands.as_slice()))
    }

    pub(super) fn committed_mut(&mut self, seq: Seq) -> Option<&mut [P::Command]> {
        self.committed
            .iter_mut()
            .find_map(|(_, sent)| (sent.seq == seq).then_some(sent.batch.commands.as_mut_slice()))
    }

    pub(super) fn frames_until_due(&self, start: P::Clock) -> Option<u64> {
        match self.schedule.peek()? {
            When::Next => Some(0),
            When::At(at) => Some(P::frames_since(at, start).unwrap_or(0)),
            When::Deferred => None,
        }
    }

    pub(super) fn has_committed(&self) -> bool {
        !self.committed.is_empty()
    }

    pub(super) fn has_deferred(&self) -> bool {
        !self.arrived.is_empty()
    }

    pub(super) fn insert(&mut self, sent: Sent<P>) {
        if matches!(sent.when, When::Deferred) {
            debug_assert!(
                self.arrived.len() < self.arrived.capacity(),
                "credits bound arrivals"
            );
            self.arrived.push(sent);
        } else {
            self.schedule.insert(sent);
        }
    }

    pub(super) fn is_parked(&self, seq: Seq) -> bool {
        self.parked.iter().any(|sent| sent.seq == seq)
    }

    pub(super) fn park(&mut self, sent: Sent<P>) {
        debug_assert!(
            self.parked.len() < self.parked.capacity(),
            "credits bound parked batches"
        );
        self.parked.push(sent);
    }

    pub(super) fn preparation_is_current(
        &mut self,
        basis: &[(P::Target, Option<Seq>)],
        key: (When<P::Clock>, Seq),
        start: P::Clock,
    ) -> bool {
        self.preparation.copy_from(&self.ledger);
        let scheduled = self.schedule.as_slice();
        let parked = &self.parked;
        let retained = |index: usize| {
            if index < scheduled.len() {
                &scheduled[index]
            } else {
                &parked[index - scheduled.len()]
            }
        };
        self.projection.clear();
        self.projection
            .extend((0..scheduled.len() + parked.len()).filter(|&index| {
                let sent = retained(index);
                (sent.projection, sent.seq) < key
                    && sent
                        .publication
                        .as_ref()
                        .is_none_or(|p| p.state() == PublicationState::Published)
                    && !matches!(sent.when, When::At(at) if P::frames_since(at, start).is_none())
            }));
        self.projection.sort_unstable_by_key(|&index| {
            let sent = retained(index);
            (sent.projection, sent.seq)
        });
        for &index in &self.projection {
            let sent = retained(index);
            if self.preparation.is_current(&sent.batch.basis) {
                self.preparation.record(&sent.batch.basis, sent.seq);
            }
        }
        self.preparation.is_current(basis)
    }

    pub(super) fn take_outdated(&mut self) -> Option<Sent<P>> {
        if let Some(sent) = self.schedule.take_outdated(&self.ledger) {
            return Some(sent);
        }
        for items in [&mut self.arrived, &mut self.parked] {
            if let Some(index) = items
                .iter()
                .position(|sent| self.ledger.outdates(&sent.batch.basis))
            {
                return Some(items.remove(index));
            }
        }
        None
    }
}
