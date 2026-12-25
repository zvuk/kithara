use std::task::Waker;

use kithara::{
    events::EventBus,
    link::{GridAnswer, LinkedPlayer, TempoTrajectory},
    play::{
        Bound, DeckControl, DeckEvent as DE, DeckMixerConfig, DeckPart as DP, DeckPass,
        EngineEvent as EE, FadeDir, HostedDeck, Outbox, PlayError, PlayWorker, Player,
        ResourcePrep, Returned, Settled, Slot, SlotId, TempoBounds, TempoProposal,
        TrackReceipt as TR,
    },
    signal::{FrameCount, SessionFrame},
};
use kithara_command::{Outcome, Seq};

use crate::pools::{AppPools, AppQueue, AppQueueControl};

type ActiveFade = (Slot, Slot, SessionFrame);

pub(crate) struct ObservedDeck {
    inner: AppQueue,
    bus: EventBus,
    fading: Option<ActiveFade>,
}

impl ObservedDeck {
    pub(crate) fn new(inner: AppQueue) -> Self {
        let (bus, fading) = (inner.control().bus().clone(), None);
        Self { inner, bus, fading }
    }

    fn finish(&mut self, (a, b, _): ActiveFade, done: bool) {
        self.fading = None;
        let id = |s: Slot| SlotId::new(u64::from(s.get()));
        let (from, to) = (id(a), id(b));
        let ev = if done {
            EE::CrossfadeCompleted { from, to }
        } else {
            EE::CrossfadeCancelled
        };
        self.bus.publish(ev);
    }

    fn check_pass(&mut self, p: DeckPass<'_>) {
        let Some(c) = self.fading else { return };
        let slot = p.deck.slots.get(usize::from(c.0.get()));
        let f = slot.and_then(|s| s.fade_end);
        if p.deck.at > c.2 && !f.is_some_and(|e| e.is_after(p.deck.at, p.planned_tempo)) {
            self.finish(c, true);
        }
    }
}

fn receipt_change(r: &TR<'_>, cur: Option<ActiveFade>) -> Option<(Option<ActiveFade>, bool)> {
    match r {
        TR::Deck {
            outcome: Outcome::Applied { at, .. },
            batch,
            ..
        } => {
            let (mut fin, mut fout, mut det) = (None, None, false);
            let hits = |s: Slot| cur.is_some_and(|c| s == c.0 || s == c.1);
            for p in &batch.commands {
                match *p {
                    DP::Fade {
                        slot,
                        ref envelope,
                        dir,
                    } => match (envelope.settings().duration.is_zero(), dir) {
                        (true, _) => det |= hits(slot),
                        (false, FadeDir::In) => fin = Some(slot),
                        (false, FadeDir::Out) => fout = Some(slot),
                    },
                    DP::Start { slot, .. } => {
                        fin = fin.or(Some(slot));
                        det |= hits(slot);
                    }
                    DP::Stop { slot, .. }
                    | DP::Detach { slot }
                    | DP::Replace { slot, .. }
                    | DP::Returned(Returned::Pcm { slot, .. }) => det |= hits(slot),
                    _ => {}
                }
            }
            match (fout, fin) {
                (Some(a), Some(b)) if a != b => Some((Some((a, b, *at)), false)),
                _ => det.then_some((None, false)),
            }
        }
        TR::Event(
            DE::Faded { slot, at } | DE::Ended { slot, at } | DE::Failed { slot, at, .. },
        ) if cur.is_some_and(|c| *slot == c.0 && *at >= c.2) => Some((None, true)),
        _ => None,
    }
}

impl DeckControl for ObservedDeck {
    type Control = AppQueueControl;
    fn control(&self) -> Self::Control {
        self.inner.control()
    }
}

impl Player for ObservedDeck {
    type Command = <AppQueue as Player>::Command;
    type Snapshot = <AppQueue as Player>::Snapshot;
    fn settle(&mut self, r: TR<'_>, out: &mut Outbox<'_>) -> Settled {
        Player::settle(&mut self.inner, r, out)
    }
    fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>) {
        Player::tick(&mut self.inner, now, out);
    }
    delegate::delegate! {
        to self.inner {
            fn apply(&mut self, cmd: Self::Command, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError>;
            fn entry(&self, bound: Bound) -> Option<SessionFrame>;
            fn snapshot(&self) -> Self::Snapshot;
        }
    }
}

impl LinkedPlayer for ObservedDeck {
    delegate::delegate! {
        to self.inner {
            fn grid(&mut self, answer: GridAnswer, out: &mut Outbox<'_>);
            fn lane_room(&self) -> usize;
            fn lead(&self, delivery: FrameCount) -> Option<FrameCount>;
            fn realign(&mut self, trajectory: &TempoTrajectory, at: SessionFrame, out: &mut Outbox<'_>);
            fn retime(&mut self, trajectory: &TempoTrajectory, frames: &[SessionFrame], out: &mut Outbox<'_>);
            fn scope_parts(&self) -> usize;
            fn sync(&mut self, on: bool, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError>;
            fn synced(&self) -> bool;
        }
    }
}

impl HostedDeck<AppPools> for ObservedDeck {
    fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        let res = HostedDeck::close(&mut self.inner, out);
        if let Some(cur) = self.fading {
            self.finish(cur, false);
        }
        res
    }
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::drain(&mut self.inner, pass, out);
        self.check_pass(pass);
    }
    fn settle(&mut self, receipt: TR<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        let change = receipt_change(&receipt, self.fading);
        HostedDeck::settle(&mut self.inner, receipt, pass, out);
        match (change, self.fading) {
            (Some((Some(next), _)), _) => self.fading = Some(next),
            (Some((None, done)), Some(cur)) => self.finish(cur, done),
            _ => {}
        }
        self.check_pass(pass);
    }
    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::tick(&mut self.inner, pass, out);
        self.check_pass(pass);
    }
    delegate::delegate! {
        to self.inner {
            fn accept_tempo(&mut self, trajectory: &TempoTrajectory);
            fn hold(&mut self, waker: Waker);
            fn mixer_config(&self) -> DeckMixerConfig;
            fn prepare_tempo(&mut self, proposal: &mut TempoProposal<'_>, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn release(&mut self);
            fn resource_prep(&self) -> Option<&ResourcePrep<AppPools>>;
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> TempoBounds;
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<AppPools>>;
        }
    }
}
