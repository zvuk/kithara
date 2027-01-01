use std::mem;

use super::{super::sender::Sent, LevelInbox};
use crate::{Batch, Outcome, Protocol, Receipt, Rejection, Seq, When};

/// A batch due inside the block whose basis matches the level's ledger.
/// ```compile_fail
/// # use kithara_command::{Inbox, Protocol};
/// fn take_two<P: Protocol>(inbox: &mut Inbox<P>, at: P::Clock) {
///     let first = inbox.next_due(at, 64);
///     let second = inbox.next_due(at, 64);
///     drop((first, second));
/// }
/// ```
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, get_mut)]
#[must_use = "answer through Due::apply, Due::refuse, Due::defer or Due::commit"]
pub struct Due<'inbox, P: Protocol> {
    pub(in crate::channel) inbox: LevelInbox<'inbox, P>,
    #[field(get(copy))]
    pub(in crate::channel) at: P::Clock,
    pub(in crate::channel) publication: Option<crate::Participant>,
    pub(in crate::channel) outcome: Option<Outcome<P>>,
    pub(in crate::channel) projection: When<P::Clock>,
    #[field(get(copy))]
    pub(in crate::channel) seq: Seq,
    #[field(get)]
    pub(in crate::channel) basis: Vec<(P::Target, Option<Seq>)>,
    #[field(get, get_mut(deref = false))]
    pub(in crate::channel) commands: Vec<P::Command>,
    #[field(get)]
    pub(in crate::channel) offset: usize,
}

impl<P: Protocol> Due<'_, P> {
    /// Records every basis target and eagerly answers outdated batches of this level.
    /// ```compile_fail
    /// # use kithara_command::{Due, Protocol};
    /// fn move_basis<P: Protocol>(due: &mut Due<'_, P>) {
    ///     due.basis_mut()[0].1 = None;
    /// }
    /// ```
    pub fn apply(mut self, data: P::Applied) {
        self.inbox.docket.ledger.record(&self.basis, self.seq);
        self.outcome = Some(Outcome::Applied { data, at: self.at });
    }

    /// Records the batch and eagerly answers outdated batches. Keeps this batch
    /// and its credit until the executor finishes or returns leftovers.
    pub fn commit(mut self) -> Seq {
        self.inbox.docket.ledger.record(&self.basis, self.seq);
        debug_assert!(
            self.inbox.docket.committed.len() < self.inbox.docket.committed.capacity(),
            "credits bound committed batches"
        );
        self.outcome = None;
        self.inbox.docket.committed.push((
            self.at,
            Sent {
                publication: self.publication.take(),
                seq: self.seq,
                when: When::At(self.at),
                projection: self.projection,
                batch: Batch {
                    basis: mem::take(&mut self.basis),
                    commands: mem::take(&mut self.commands),
                },
            },
        ));
        self.inbox.reject_outdated();
        self.seq
    }

    /// Parks the judged batch, retaining its credit until it is resumed or retired.
    pub fn defer(mut self) -> Seq {
        self.outcome = None;
        self.inbox.docket.park(Sent {
            publication: self.publication.take(),
            seq: self.seq,
            when: When::Deferred,
            projection: self.projection,
            batch: Batch {
                basis: mem::take(&mut self.basis),
                commands: mem::take(&mut self.commands),
            },
        });
        self.seq
    }

    /// Answers the whole batch with the executor's refusal.
    pub fn refuse(mut self, refusal: P::Refusal) {
        self.outcome = Some(Outcome::Rejected(Rejection::Refused(refusal)));
    }

    delegate::delegate! {
        to self.inbox {
            /// Edits an earlier committed batch while this due batch owns the level.
            pub fn committed_mut(&mut self, seq: Seq) -> Option<&mut [P::Command]>;
            /// Answers an earlier committed batch at its original moment.
            pub fn complete(&mut self, seq: Seq, data: P::Applied) -> bool;
        }
    }
}

impl<P: Protocol> Drop for Due<'_, P> {
    fn drop(&mut self) {
        let Some(outcome) = self.outcome.take() else {
            return;
        };
        let applied = matches!(outcome, Outcome::Applied { .. });
        self.inbox.reply(Receipt {
            outcome,
            publication: self.publication.take(),
            seq: self.seq,
            batch: Batch {
                basis: mem::take(&mut self.basis),
                commands: mem::take(&mut self.commands),
            },
        });
        if applied {
            self.inbox.reject_outdated();
        }
    }
}
