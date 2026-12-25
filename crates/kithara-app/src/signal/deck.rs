use std::task::Waker;

use kithara::{
    events::TrackId,
    link::{GridAnswer, LinkedPlayer, TempoTrajectory},
    play::{
        Bound, DeckControl, DeckEvent as DE, DeckMixerConfig, DeckPart as DP, DeckPass,
        EngineEvent as EE, FadeDir, HostedDeck, Outbox, PlayError, PlayWorker, Player,
        ResourcePrep, Returned::Pcm, Settled, Slot, SlotId, TempoBounds, TempoProposal,
        TrackReceipt as TR,
    },
    queue::TrackStatus,
    signal::{FrameCount, SessionFrame},
};
use kithara_command::{Outcome::Applied, Seq};

use crate::{
    analysis::DeckSignalEvent as DSE,
    pools::{AppPools, AppQueue, AppQueueControl},
};

type ActiveFade = (Slot, Slot, SessionFrame);
type FadeStep = (Option<(Option<ActiveFade>, bool)>, bool);

pub(crate) struct ObservedDeck {
    inner: AppQueue,
    fading: Option<ActiveFade>,
    changing: Option<TrackId>,
}

impl ObservedDeck {
    pub(crate) const fn new(inner: AppQueue) -> Self {
        Self {
            inner,
            fading: None,
            changing: None,
        }
    }

    fn finish(&mut self, (a, b, _): ActiveFade, done: bool) {
        self.fading = None;
        let id = |s: Slot| SlotId::new(u64::from(s.get()));
        let ok = EE::CrossfadeCompleted {
            from: id(a),
            to: id(b),
        };
        let ev = if done { ok } else { EE::CrossfadeCancelled };
        self.inner.control().bus().publish(ev);
    }

    fn after(&mut self, p: DeckPass<'_>, applied: bool) {
        let ctrl = self.inner.control();
        let cur = ctrl.current();
        let now = cur.as_ref().filter(|t| t.source_changing).map(|t| t.id);
        if let Some(id) = self.changing.filter(|&id| now != Some(id)) {
            let live = cur.is_some_and(|t| {
                (t.id, t.source_failed, t.status) == (id, false, TrackStatus::Consumed)
            });
            let ev =
                [DSE::SourceRestored(id), DSE::SourceCommitted(id)][usize::from(applied && live)];
            ctrl.bus().publish(ev);
        }
        self.changing = now;
        if let Some(c) = self.fading {
            let end = p
                .deck
                .slots
                .get(usize::from(c.0.get()))
                .and_then(|x| x.fade_end);
            if p.deck.at > c.2 && !end.is_some_and(|e| e.is_after(p.deck.at, p.planned_tempo)) {
                self.finish(c, true);
            }
        }
    }
}

fn receipt_change(r: &TR<'_>, cur: Option<ActiveFade>) -> FadeStep {
    let hits = |s: Slot| cur.is_some_and(|c| s == c.0 || s == c.1);
    if let TR::Deck {
        outcome: Applied { at, .. },
        batch,
        ..
    } = r
    {
        let (mut fin, mut fout, mut det) = (None, None, false);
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
                DP::Start { slot, .. } => (fin, det) = (fin.or(Some(slot)), det | hits(slot)),
                DP::Stop { slot, .. }
                | DP::Detach { slot }
                | DP::Replace { slot, .. }
                | DP::Returned(Pcm { slot, .. }) => det |= hits(slot),
                _ => {}
            }
        }
        let pair = fout.zip(fin).filter(|(a, b)| a != b);
        let mv = pair.map(|(a, b)| (Some((a, b, *at)), false));
        return (mv.or_else(|| det.then_some((None, false))), true);
    }
    let out_end = |s: Slot, t: SessionFrame| cur.is_some_and(|c| s == c.0 && t >= c.2);
    let end = matches!(r, TR::Event(DE::Faded { slot, at } | DE::Ended { slot, at } | DE::Failed { slot, at, .. }) if out_end(*slot, *at));
    (end.then_some((None, true)), false)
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
        if let Some(id) = self.changing.take() {
            self.inner.control().bus().publish(DSE::SourceRestored(id));
        }
        res
    }
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::drain(&mut self.inner, pass, out);
        self.after(pass, false);
    }
    fn settle(&mut self, receipt: TR<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        let (change, applied) = receipt_change(&receipt, self.fading);
        HostedDeck::settle(&mut self.inner, receipt, pass, out);
        match (change, self.fading) {
            (Some((Some(next), _)), _) => self.fading = Some(next),
            (Some((None, done)), Some(cur)) => self.finish(cur, done),
            _ => {}
        }
        self.after(pass, applied);
    }
    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::tick(&mut self.inner, pass, out);
        self.after(pass, false);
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
