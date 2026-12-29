use super::LevelInbox;
use crate::{Protocol, PublicationState, Rejection, When};

impl<P: Protocol> LevelInbox<'_, P> {
    /// Confirms bounded proposal safety without running it or changing its ledger.
    /// Validators must not allocate or block when this is called on a render executor.
    /// Only an already accepted proposal can exclude later arrivals.
    pub fn prepare_timed<F>(&mut self, start: P::Clock, mut validate: F) -> bool
    where
        F: FnMut(crate::Timed<'_, P>) -> Result<(), P::Refusal>,
    {
        let mut changed = self.reject_aborted_proposals();
        let mut after = None;
        while let Some(mut sent) = self.docket.schedule.take_proposal_after(after) {
            after = Some((sent.when, sent.seq));
            let conflict = self
                .docket
                .schedule
                .iter()
                .chain(&self.docket.arrived)
                .chain(&self.docket.parked)
                .any(|other| {
                    P::conflicts(
                        (sent.seq, sent.when, &sent.batch),
                        (other.seq, other.when, &other.batch),
                    )
                })
                || !self.docket.committed.is_empty();
            let Some(participant) = sent.publication.as_mut() else {
                unreachable!("take_proposal_after returns a participant");
            };
            if participant.state() == PublicationState::Aborted || (conflict && participant.abort())
            {
                changed = true;
                self.reborrow().reject(sent, Rejection::Aborted);
                continue;
            }
            if !self.docket.committed.is_empty() {
                changed = true;
                self.reborrow().reject(sent, Rejection::Stale);
                continue;
            }
            if conflict {
                changed = true;
                while let Some(other) = self.take_conflicting((sent.seq, sent.when, &sent.batch)) {
                    self.reborrow().reject(other, Rejection::Aborted);
                }
            }
            if !participant.is_prepared() {
                changed = true;
                let When::At(at) = sent.when else {
                    unreachable!("proposals always have a fixed frame");
                };
                let rejection = if P::frames_since(at, start).is_none() {
                    Some(Rejection::Late)
                } else if !self.docket.preparation_is_current(
                    &sent.batch.basis,
                    (sent.projection, sent.seq),
                    start,
                ) {
                    Some(Rejection::Stale)
                } else {
                    validate(crate::Timed {
                        at,
                        commands: &sent.batch.commands,
                        published: false,
                    })
                    .err()
                    .map(Rejection::Refused)
                };
                if let Some(rejection) = rejection {
                    self.reborrow().reject(sent, rejection);
                    continue;
                }
                participant.prepare();
            }
            self.docket.schedule.insert(sent);
        }
        changed
    }

    fn reject_aborted_proposals(&mut self) -> bool {
        let mut changed = false;
        while let Some(sent) = self.docket.schedule.take_proposal_if(|sent| {
            sent.publication
                .as_ref()
                .is_some_and(|participant| participant.state() == PublicationState::Aborted)
        }) {
            changed = true;
            self.reborrow().reject(sent, Rejection::Aborted);
        }
        changed
    }

    fn take_conflicting(
        &mut self,
        candidate: (crate::Seq, When<P::Clock>, &crate::Batch<P>),
    ) -> Option<super::super::sender::Sent<P>> {
        let matches = |other: &super::super::sender::Sent<P>| {
            P::conflicts(candidate, (other.seq, other.when, &other.batch))
        };
        self.docket.schedule.take_if(matches).or_else(|| {
            [&mut self.docket.arrived, &mut self.docket.parked]
                .into_iter()
                .find_map(|entries| {
                    entries
                        .iter()
                        .rposition(matches)
                        .map(|index| entries.remove(index))
                })
        })
    }
}
