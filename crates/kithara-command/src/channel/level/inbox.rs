use futures::task::AtomicWaker;

use super::{
    super::{docket::Docket, scoped::Lifecycle, sender::Sent, sink::Sink},
    Deferred, Due,
};
use crate::{
    Outcome, Participant, Protocol, PublicationState, Receipt, Rejection, Seq, Target, When,
};

type Scheduled<'batch, Clock, Command> = (When<Clock>, bool, &'batch [Command]);

pub struct LevelInbox<'inbox, P: Protocol> {
    pub(in crate::channel) docket: &'inbox mut Docket<P>,
    pub(in crate::channel) sink: Sink<'inbox, P>,
    pub(in crate::channel) answered: &'inbox AtomicWaker,
    pub(in crate::channel) lifecycle: Option<&'inbox mut Lifecycle>,
}

impl<'inbox, P: Protocol> LevelInbox<'inbox, P> {
    /// Aborts every scheduled batch without a publication whose commands
    /// `matches` accepts. Each answers with [`Rejection::Aborted`].
    pub fn abort_scheduled<F>(&mut self, mut matches: F)
    where
        F: FnMut(&[P::Command]) -> bool,
    {
        while let Some(sent) = self.docket.schedule.take_if(|sent| {
            sent.publication.is_none()
                && matches!(sent.when, When::At(_))
                && matches(&sent.batch.commands)
        }) {
            self.reject(sent, Rejection::Aborted);
        }
    }

    /// Aborts undecided proposals scheduled before `bound` and returns their count.
    pub fn abort_undecided(&mut self, bound: P::Clock) -> usize {
        let mut aborted = 0;
        for sent in self.docket.schedule.iter_mut() {
            if !matches!(sent.when, When::At(at) if at < bound) {
                continue;
            }
            let undecided = sent.publication.as_ref().is_some_and(|participant| {
                !matches!(
                    participant.state(),
                    PublicationState::Aborted | PublicationState::Published
                ) && participant.abort()
            });
            if undecided {
                aborted += 1;
            }
        }
        aborted
    }

    /// Answers a committed batch at its original moment, without judging its basis again.
    /// Returns false if this level no longer holds the committed batch.
    pub fn complete(&mut self, seq: Seq, data: P::Applied) -> bool {
        let Some(index) = self
            .docket
            .committed
            .iter()
            .position(|(_, sent)| sent.seq == seq)
        else {
            return false;
        };
        let (at, sent) = self.docket.committed.swap_remove(index);
        self.reply(Receipt {
            publication: sent.publication,
            seq: sent.seq,
            batch: sent.batch,
            outcome: Outcome::Applied { at, data },
        });
        true
    }

    fn due(self, sent: Sent<P>, at: P::Clock, offset: usize) -> Due<'inbox, P> {
        Due {
            publication: sent.publication,
            inbox: self,
            at,
            offset,
            projection: sent.projection,
            seq: sent.seq,
            basis: sent.batch.basis,
            commands: sent.batch.commands,
            outcome: Some(Outcome::Rejected(Rejection::Unanswered)),
        }
    }

    #[must_use]
    pub fn is_closing(&self) -> bool {
        self.lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.closing)
    }

    pub fn next_deferred(&mut self) -> Option<Deferred<'_, P>> {
        self.reborrow().take_deferred()
    }

    pub fn next_due(&mut self, start: P::Clock, frames: usize) -> Option<Due<'_, P>> {
        self.reborrow().take_due(start, frames, false)
    }

    /// Takes immediate work without consuming timed commands.
    pub fn next_immediate(&mut self, at: P::Clock) -> Option<Due<'_, P>> {
        self.reborrow().take_due(at, 1, true)
    }

    pub fn parked_batches(&self) -> impl Iterator<Item = &[P::Command]> {
        self.docket
            .parked
            .iter()
            .map(|sent| sent.batch.commands.as_slice())
    }

    /// Borrows all retained commands without judging, scheduling or answering them.
    /// Includes scheduled, deferred, parked and committed batches, in no execution order.
    pub fn pending_commands(&self) -> impl Iterator<Item = &P::Command> {
        self.docket
            .schedule
            .iter()
            .chain(&self.docket.arrived)
            .chain(&self.docket.parked)
            .chain(self.docket.committed.iter().map(|(_, sent)| sent))
            .flat_map(|sent| &sent.batch.commands)
    }

    pub(super) fn reborrow(&mut self) -> LevelInbox<'_, P> {
        LevelInbox {
            docket: self.docket,
            sink: self.sink.reborrow(),
            answered: self.answered,
            lifecycle: self.lifecycle.as_deref_mut(),
        }
    }

    pub(in crate::channel) fn refuse_timed(&mut self, refusal: P::Refusal)
    where
        P::Refusal: Clone,
    {
        while let Some(sent) = self.docket.schedule.take_timed() {
            self.reject(sent, Rejection::Refused(refusal.clone()));
        }
    }

    pub(in crate::channel) fn reject(&mut self, sent: Sent<P>, rejection: Rejection<P::Refusal>) {
        if let Some(participant) = &sent.publication {
            participant.abort();
        }
        self.reply(Receipt {
            publication: sent.publication,
            seq: sent.seq,
            batch: sent.batch,
            outcome: Outcome::Rejected(rejection),
        });
    }

    pub(super) fn reject_outdated(&mut self) {
        while let Some(sent) = self.docket.take_outdated() {
            self.reject(sent, Rejection::Stale);
        }
    }

    pub(super) fn reply(&mut self, receipt: Receipt<P>) {
        self.sink.reply(receipt, self.answered);
    }

    pub fn resume(&mut self, seq: Seq, start: P::Clock, at: P::Clock) -> Option<Due<'_, P>> {
        self.reborrow().take_parked(seq, start, at)
    }

    /// # Panics
    /// Debug builds assert that only a closing scope is retired.
    pub fn retire(mut self) {
        debug_assert!(self.is_closing(), "only a closing scope can retire");
        if !self.is_closing() {
            return;
        }
        self.unanswered();
        self.docket.ledger.reset();
        if let Some(lifecycle) = self.lifecycle {
            lifecycle.generation = lifecycle.generation.wrapping_add(1);
            lifecycle.closing = false;
        }
        self.sink.closed(self.answered);
    }

    /// Borrows each batch in execution order. Yields its time, whether publication
    /// permits it to run, and its commands.
    pub fn scheduled(&self) -> impl Iterator<Item = Scheduled<'_, P::Clock, P::Command>> {
        self.docket.schedule.execution_order().map(|sent| {
            (
                sent.when,
                sent.publication
                    .as_ref()
                    .is_none_or(|participant| participant.state() == PublicationState::Published),
                sent.batch.commands.as_slice(),
            )
        })
    }

    pub(in crate::channel) fn take_deferred(self) -> Option<Deferred<'inbox, P>> {
        if self.docket.arrived.is_empty() {
            return None;
        }
        let sent = self.docket.arrived.remove(0);
        Some(Deferred {
            inbox: self,
            seq: sent.seq,
            projection: sent.projection,
            basis: sent.batch.basis,
            commands: sent.batch.commands,
            outcome: Some(Outcome::Rejected(Rejection::Unanswered)),
        })
    }

    fn later_replacement(&self, earlier: &Sent<P>) -> Option<(Seq, When<P::Clock>)> {
        self.docket
            .schedule
            .iter()
            .chain(self.docket.parked.iter())
            .chain(self.docket.arrived.iter())
            .filter(|later| replaces_batch(later, earlier))
            .max_by_key(|later| later.seq)
            .map(|later| (later.seq, later.projection))
    }

    fn retarget(
        &mut self,
        earlier_seq: Seq,
        earlier_basis: &[(P::Target, Option<Seq>)],
        later_seq: Seq,
        later_when: When<P::Clock>,
    ) {
        for sent in self.docket.schedule.iter_mut() {
            retarget_batch(sent, earlier_seq, earlier_basis, later_seq, later_when);
        }
        for sent in &mut self.docket.parked {
            retarget_batch(sent, earlier_seq, earlier_basis, later_seq, later_when);
        }
        for sent in &mut self.docket.arrived {
            retarget_batch(sent, earlier_seq, earlier_basis, later_seq, later_when);
        }
    }

    fn retire_replaced(&mut self, later: &Sent<P>) {
        while let Some(earlier) = self.take_replaced(later) {
            self.retarget(
                earlier.seq,
                &earlier.batch.basis,
                later.seq,
                later.projection,
            );
            self.reject(earlier, Rejection::Stale);
        }
    }

    fn admit(&mut self, sent: Sent<P>) -> Option<Sent<P>> {
        self.retire_replaced(&sent);
        if let Some((later_seq, later_when)) = self.later_replacement(&sent) {
            self.retarget(sent.seq, &sent.batch.basis, later_seq, later_when);
            self.reject(sent, Rejection::Stale);
            None
        } else {
            Some(sent)
        }
    }

    fn take_replaced(&mut self, later: &Sent<P>) -> Option<Sent<P>> {
        if let Some(earlier) = self
            .docket
            .schedule
            .take_if(|earlier| replaces_batch(later, earlier))
        {
            return Some(earlier);
        }
        for held in [&mut self.docket.parked, &mut self.docket.arrived] {
            if let Some(index) = held
                .iter()
                .position(|earlier| replaces_batch(later, earlier))
            {
                return Some(held.remove(index));
            }
        }
        None
    }

    pub(in crate::channel) fn take_due(
        mut self,
        start: P::Clock,
        frames: usize,
        immediate: bool,
    ) -> Option<Due<'inbox, P>> {
        if frames == 0 {
            return None;
        }
        loop {
            if immediate && self.docket.schedule.peek()? != When::Next {
                return None;
            }
            let (at, offset) = match self.docket.schedule.peek()? {
                When::Next => (start, Some(Ok(0))),
                When::At(at) => (at, P::frames_since(at, start).map(usize::try_from)),
                When::Deferred => return None,
            };
            let offset = match offset {
                Some(Ok(offset)) if offset < frames => Some(offset),
                Some(_) => return None,
                None => None,
            };
            let sent = self.docket.schedule.pop()?;
            let rejection = match offset {
                Some(_) if sent.publication.as_ref().is_some_and(Participant::abort) => {
                    Rejection::Aborted
                }
                Some(offset) if self.docket.ledger.is_current(&sent.batch.basis) => {
                    let Some(sent) = self.admit(sent) else {
                        continue;
                    };
                    return Some(self.due(sent, at, offset));
                }
                Some(_) => Rejection::Stale,
                None => Rejection::Late,
            };
            self.reject(sent, rejection);
        }
    }

    pub(in crate::channel) fn take_parked(
        mut self,
        seq: Seq,
        start: P::Clock,
        at: P::Clock,
    ) -> Option<Due<'inbox, P>> {
        let index = self.docket.parked.iter().position(|sent| sent.seq == seq)?;
        let offset = P::frames_since(at, start).and_then(|frames| usize::try_from(frames).ok());
        debug_assert!(
            offset.is_some(),
            "the firing moment must be inside the block"
        );
        let offset = offset?;
        let sent = self.docket.parked.swap_remove(index);
        if !self.docket.ledger.is_current(&sent.batch.basis) {
            self.reject(sent, Rejection::Stale);
            return None;
        }
        let sent = self.admit(sent)?;
        Some(self.due(sent, at, offset))
    }

    pub(in crate::channel) fn unanswered(&mut self) {
        while let Some(sent) = self
            .docket
            .committed
            .pop()
            .map(|(_, sent)| sent)
            .or_else(|| self.docket.arrived.pop())
            .or_else(|| self.docket.parked.pop())
            .or_else(|| self.docket.schedule.pop())
        {
            self.reject(sent, Rejection::Unanswered);
        }
    }

    delegate::delegate! {
        to self.docket {
            #[must_use]
            pub fn frames_until_due(&self, start: P::Clock) -> Option<u64>;
            #[must_use]
            pub fn has_deferred(&self) -> bool;
            #[must_use]
            pub fn has_committed(&self) -> bool;
            #[must_use]
            pub fn is_parked(&self, seq: Seq) -> bool;
            #[must_use]
            pub fn committed(&self, seq: Seq) -> Option<&[P::Command]>;
            pub fn committed_mut(&mut self, seq: Seq) -> Option<&mut [P::Command]>;
        }
    }
}

fn replaces_batch<P: Protocol>(later: &Sent<P>, earlier: &Sent<P>) -> bool {
    P::replaces(
        (later.seq, later.when, &later.batch),
        (earlier.seq, earlier.when, &earlier.batch),
    )
}

fn retarget_batch<P: Protocol>(
    sent: &mut Sent<P>,
    earlier_seq: Seq,
    earlier_basis: &[(P::Target, Option<Seq>)],
    later_seq: Seq,
    later_when: When<P::Clock>,
) {
    if sent.seq == later_seq {
        return;
    }
    for (target, expected) in &mut sent.batch.basis {
        if *expected != Some(earlier_seq) {
            continue;
        }
        *expected = if (sent.projection, sent.seq) < (later_when, later_seq) {
            earlier_basis
                .iter()
                .find(|(named, _)| named.index() == target.index())
                .and_then(|(_, basis)| *basis)
        } else {
            Some(later_seq)
        };
    }
}
