use std::task::Waker;

use kithara_play::{
    DeckControl, DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, Player, Track, TrackReceipt,
};
use kithara_render::rt::DeckMixerConfig;

use super::Linked;

impl<P: DeckControl> DeckControl for Linked<P> {
    type Control = P::Control;

    fn control(&self) -> Self::Control {
        self.inner.control()
    }
}

impl<S, P> HostedDeck<S> for Linked<P>
where
    P: Track + HostedDeck<S>,
{
    fn accept_tempo(&mut self, trajectory: &crate::TempoTrajectory) {
        Track::accept_tempo(self, trajectory);
    }

    fn prepare_tempo(
        &mut self,
        proposal: &mut kithara_play::TempoProposal<'_>,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        Track::prepare_tempo(self, proposal, out)
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        Player::settle(self, receipt, out);
    }

    fn tempo_bounds(&self, pass: DeckPass<'_>) -> kithara_play::TempoBounds {
        Track::tempo_bounds(self, pass)
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        Player::tick(self, pass.now, out);
    }

    fn wants_output(&self) -> bool {
        HostedDeck::wants_output(&self.inner)
    }

    fn source_binding(&mut self) -> Option<&mut kithara_play::SourceBinding> {
        self.inner.source_binding()
    }

    delegate::delegate! {
        to self.inner {
            fn worker(&self) -> Option<&PlayWorker<S>>;
            fn resource_prep(&self) -> Option<&kithara_play::ResourcePrep<S>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
            fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);
        }
    }
}
