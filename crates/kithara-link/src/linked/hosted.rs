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
    fn settle(&mut self, receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        Player::settle(self, receipt, out);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        Player::tick(self, pass.now, out);
    }

    fn wants_output(&self) -> bool {
        HostedDeck::wants_output(&self.inner)
    }

    delegate::delegate! {
        to self.inner {
            fn worker(&self) -> Option<&PlayWorker<S>>;
            fn resource_prep(&self) -> Option<&kithara_play::ResourcePrep<S>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn take_fx(&mut self) -> Vec<Box<dyn kithara_play::DeckEffect>>;
            fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }
}
