use std::{
    ops::Range,
    task::{Context, Poll},
};

use futures::task::AtomicWaker;
use kithara_platform::sync::Arc;
use ringbuf::{
    HeapCons, HeapProd,
    traits::{Consumer, Observer},
};

use super::{
    docket::Docket,
    gate::Gate,
    level::{Deferred, Due, LevelInbox},
    sender::{Doorbell, Sent},
    sink::Sink,
};
use crate::{
    ChannelConfig, Participant, Protocol, PublicationState, Receipt, Rejection, Seq, When,
};

pub struct Inbox<P: Protocol> {
    pending: HeapCons<Sent<P>>,
    answers: HeapProd<Receipt<P>>,
    wake: Arc<AtomicWaker>,
    answered: Doorbell,
    gate: Arc<Gate>,
    docket: Docket<P>,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(get)]
pub struct Timed<'inbox, P: Protocol> {
    #[field(get(copy))]
    pub(in crate::channel) commands: &'inbox [P::Command],
    #[field(get(copy))]
    pub(in crate::channel) published: bool,
    #[field(get(copy))]
    pub(in crate::channel) at: P::Clock,
}

pub enum Step<'inbox, P: Protocol> {
    Run(Range<usize>),
    Due(Due<'inbox, P>),
}

impl<P: Protocol> Inbox<P> {
    pub(super) fn new(
        pending: HeapCons<Sent<P>>,
        answers: HeapProd<Receipt<P>>,
        wake: Arc<AtomicWaker>,
        answered: Arc<AtomicWaker>,
        gate: Arc<Gate>,
        config: ChannelConfig,
    ) -> Self {
        Self {
            pending,
            answers,
            wake,
            answered: Doorbell(answered),
            gate,
            docket: Docket::new(config),
        }
    }

    pub fn abort_proposals(&mut self) {
        while let Some(sent) = self.docket.schedule.take_proposal_if(|sent| {
            sent.publication
                .as_ref()
                .is_some_and(|participant| participant.state() != PublicationState::Published)
        }) {
            if sent.publication.as_ref().is_some_and(Participant::abort) {
                self.level().reject(sent, Rejection::Aborted);
            } else {
                self.docket.schedule.insert(sent);
            }
        }
    }

    /// Answers a committed batch at its original moment, without judging its basis again.
    /// Returns false if the inbox no longer holds the committed batch.
    pub fn complete(&mut self, seq: Seq, data: P::Applied) -> bool {
        self.level().complete(seq, data)
    }

    pub fn drain(&mut self) {
        while let Some(sent) = self.pending.try_pop() {
            self.docket.insert(sent);
        }
    }

    /// Expires unpublished proposals before rendering through `frontier` frames
    /// past `start`. Returns whether expiry changed the schedule.
    pub fn expire_proposals(&mut self, start: P::Clock, frontier: u64) -> bool {
        let mut expired = false;
        while let Some(sent) = self.docket.schedule.take_proposal_if(|sent| {
            sent.publication.as_ref().is_some_and(|participant| participant.state() != PublicationState::Published)
                && matches!(sent.when, When::At(at) if P::frames_since(at, start).is_none_or(|lead| lead < frontier))
        }) {
            if sent.publication.as_ref().is_some_and(Participant::abort) {
                expired = true;
                self.level().reject(sent, Rejection::Aborted);
            } else {
                self.docket.schedule.insert(sent);
            }
        }
        expired
    }

    #[must_use]
    pub fn has_proposals(&self) -> bool {
        self.docket
            .schedule
            .iter()
            .any(|sent| sent.publication.is_some())
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        !self.pending.write_is_held()
    }

    fn level(&mut self) -> LevelInbox<'_, P> {
        LevelInbox {
            docket: &mut self.docket,
            sink: Sink::Plain(&mut self.answers),
            answered: &self.answered,
            lifecycle: None,
        }
    }

    pub fn next_deferred(&mut self) -> Option<Deferred<'_, P>> {
        self.level().take_deferred()
    }

    pub fn next_due(&mut self, start: P::Clock, frames: usize) -> Option<Due<'_, P>> {
        self.level().take_due(start, frames, false)
    }

    #[must_use]
    pub fn next_timed(&self) -> Option<Timed<'_, P>> {
        let sent = self.docket.schedule.earliest()?;
        match sent.when {
            When::At(at) => Some(Timed {
                at,
                commands: &sent.batch.commands,
                published: sent
                    .publication
                    .as_ref()
                    .is_none_or(|participant| participant.state() == PublicationState::Published),
            }),
            When::Next | When::Deferred => None,
        }
    }

    pub fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.wake.register(cx.waker());
        let closed = self.is_closed();
        self.drain();
        if closed || self.docket.schedule.peek().is_some() || !self.docket.arrived.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    /// Validates on a non-realtime executor without execution or ledger mutation.
    /// One proposal reserves this entire level until its decision or execution.
    /// A conflicting retained batch aborts an unpublished proposal; after
    /// acceptance newly arriving batches are refused until the proposal runs.
    /// Existing future batches are never removed to make a candidate admissible.
    /// The executor must call this before rendering and keep the validated basis
    /// unchanged, or refuse the proposal before changing it.
    pub fn prepare_timed<F>(&mut self, start: P::Clock, validate: F) -> bool
    where
        F: FnMut(Timed<'_, P>) -> Result<(), P::Refusal>,
    {
        self.drain();
        self.level().prepare_timed(start, validate)
    }

    /// Refuses all proposals before an executor invalidates their prepared basis.
    /// Returns whether publication had already won; refusal is then an execution fault.
    pub fn refuse_proposals(&mut self, refusal: P::Refusal) -> bool
    where
        P::Refusal: Clone,
    {
        self.drain();
        let mut accepted = false;
        while let Some(sent) = self.docket.schedule.take_proposal() {
            if let Some(participant) = &sent.publication {
                accepted |= !participant.abort();
            }
            self.level()
                .reject(sent, Rejection::Refused(refusal.clone()));
        }
        accepted
    }

    /// Drains and refuses every At batch, leaving Next, Deferred and parked batches untouched.
    pub fn refuse_timed(&mut self, refusal: P::Refusal)
    where
        P::Refusal: Clone,
    {
        self.drain();
        self.level().refuse_timed(refusal);
    }

    pub fn resume(&mut self, seq: Seq, start: P::Clock, at: P::Clock) -> Option<Due<'_, P>> {
        self.level().take_parked(seq, start, at)
    }

    pub fn run_block<F: FnMut(Step<'_, P>)>(
        &mut self,
        start: P::Clock,
        frames: usize,
        mut step: F,
    ) {
        self.drain();
        let mut reached = 0;
        while let Some(due) = self.next_due(start, frames) {
            let offset = due.offset();
            if offset > reached {
                step(Step::Run(reached..offset));
                reached = offset;
            }
            step(Step::Due(due));
        }
        if reached < frames {
            step(Step::Run(reached..frames));
        }
    }

    delegate::delegate! {
        to self.docket {
            #[must_use]
            pub fn frames_until_due(&self, start: P::Clock) -> Option<u64>;
            #[must_use]
            pub fn is_parked(&self, seq: Seq) -> bool;
            pub fn committed_mut(&mut self, seq: Seq) -> Option<&mut [P::Command]>;
        }
    }
}

impl<P: Protocol> Drop for Inbox<P> {
    fn drop(&mut self) {
        self.gate.close();
        self.drain();
        self.level().unanswered();
    }
}
