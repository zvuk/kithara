use std::num::NonZeroU32;

use kithara::{
    host::{
        DeckControl, DeckId, HostOwner, HostRegistration, HostSettingsChange, HostSettingsExec,
        HostSettled, PassClock,
        api::{SessionTransportSnapshot, Tempo},
    },
    platform::{
        time::{Duration, Instant, WallInstant},
        tokio::sync::watch,
    },
    play::{DeckPass, Outbox, PlayError},
};
use kithara_command::Seq;

type Stamp = Option<(u64, Instant, Duration)>;

/// Observes callback starts on the existing offline session owner.
#[non_exhaustive]
pub struct RenderClock<O> {
    inner: O,
    started: watch::Sender<Stamp>,
}

impl<O> RenderClock<O> {
    pub(super) fn new(inner: O, started: watch::Sender<Stamp>) -> Self {
        Self { inner, started }
    }

    fn measure<R>(s: &watch::Sender<Stamp>, pos: u64, run: impl FnOnce() -> R) -> R {
        let (t0, wall) = (Instant::now(), WallInstant::now());
        let res = run();
        s.send_replace(Some((pos, t0, wall.elapsed())));
        res
    }
}

impl<O: HostSettingsExec<()>> HostSettingsExec<()> for RenderClock<O> {
    type At = O::At;
    type Output = O::Output;

    delegate::delegate! {
        to self.inner {
            fn exec_sample_rate(&mut self, value: NonZeroU32, at: Self::At, cx: &mut ()) -> Self::Output;
            fn exec_tempo(&mut self, value: Tempo, at: Self::At, cx: &mut ()) -> Self::Output;
            fn exec_live(&mut self, change: HostSettingsChange, at: Self::At, cx: &mut ()) -> Self::Output;
        }
    }
}

impl<S, O: HostOwner<S>> HostOwner<S> for RenderClock<O> {
    type Command = O::Command;
    type Deck = O::Deck;

    fn release_id(command: &Self::Command) -> Option<DeckId> {
        O::release_id(command)
    }

    fn render_offline(
        &mut self,
        position: u64,
        frames: usize,
        output: &mut [f32],
    ) -> Result<(), PlayError> {
        let Self { inner, started } = self;
        Self::measure(started, position, || {
            inner.render_offline(position, frames, output)
        })
    }

    delegate::delegate! {
        to self.inner {
            fn poll_output(&mut self) -> std::task::Poll<Result<(), PlayError>>;
            fn apply(&mut self, command: Self::Command) -> Result<Option<Seq>, PlayError>;
            fn register(&mut self, id: DeckId, deck: Box<Self::Deck>) -> Result<(), PlayError>;
            fn each_deck(
                &mut self,
                visit: &mut dyn FnMut(DeckId, &mut Self::Deck, &mut Outbox<'_>, DeckPass<'_>),
            );
            fn with_deck(
                &mut self,
                id: DeckId,
                visit: &mut dyn FnMut(&mut Self::Deck, &mut Outbox<'_>, DeckPass<'_>),
            ) -> Result<(), PlayError>;
            fn require_continuous_output(&mut self);
            fn clock(&self) -> Option<PassClock>;
            fn prepare_offline(&mut self) -> Result<(), PlayError>;
            fn transport(&mut self) -> Option<SessionTransportSnapshot>;
            fn host_room(&self) -> usize;
            fn begin_pass(&mut self);
            fn pass(&mut self) -> Vec<HostSettled>;
        }
    }
}

impl<S, O, D, Face: ?Sized> HostRegistration<S, D, Face> for RenderClock<O>
where
    O: HostRegistration<S, D, Face>,
    D: DeckControl,
{
    fn into_deck(deck: D) -> Box<Self::Deck> {
        O::into_deck(deck)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_test_utils::test::wall_sleep;

    use super::*;

    #[kithara_test_utils::kithara::test(native, flash(true))]
    fn callback_duration_advances_on_wall_clock_under_flash() {
        let (tx, rx) = watch::channel(None);
        let t0 = Instant::now();
        RenderClock::<()>::measure(&tx, 64, || wall_sleep(Duration::from_millis(2)));
        let (pos, started, dt) = (*rx.borrow()).expect("recorded");
        assert!(pos == 64 && dt >= Duration::from_millis(1) && started >= t0);
        #[cfg(feature = "flash")]
        assert_eq!(started, t0);
    }
}
