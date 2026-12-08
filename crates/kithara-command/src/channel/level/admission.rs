use super::LevelInbox;
use crate::{Protocol, PublicationState, Rejection, When};

impl<P: Protocol> LevelInbox<'_, P> {
    /// Confirms bounded proposal safety without executing it or changing its ledger.
    /// Validators must not allocate or block when this is called on a render executor.
    pub fn prepare_timed<F>(&mut self, start: P::Clock, mut validate: F) -> bool
    where
        F: FnMut(crate::Timed<'_, P>) -> Result<(), P::Refusal>,
    {
        let mut changed = self.reject_aborted_proposals();
        while let Some(mut sent) = self.docket.schedule.take_proposal() {
            let conflict = self
                .docket
                .schedule
                .iter()
                .chain(&self.docket.arrived)
                .chain(&self.docket.parked)
                .any(|other| P::conflicts(&sent.batch, &other.batch))
                || !self.docket.committed.is_empty();
            let Some(participant) = sent.publication.as_mut() else {
                unreachable!("take_proposal returns a participant");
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
                // Only an already accepted proposal can exclude later arrivals.
                while let Some(other) = self.take_conflicting(&sent.batch) {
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
                } else if !self.docket.ledger.is_current(&sent.batch.basis) {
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
            break;
        }
        changed
    }

    fn take_conflicting(
        &mut self,
        candidate: &crate::Batch<P>,
    ) -> Option<super::super::sender::Sent<P>> {
        self.docket
            .schedule
            .take_if(|other| P::conflicts(candidate, &other.batch))
            .or_else(|| {
                self.docket
                    .arrived
                    .iter()
                    .rposition(|other| P::conflicts(candidate, &other.batch))
                    .map(|index| self.docket.arrived.remove(index))
            })
            .or_else(|| {
                self.docket
                    .parked
                    .iter()
                    .rposition(|other| P::conflicts(candidate, &other.batch))
                    .map(|index| self.docket.parked.remove(index))
            })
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
}
