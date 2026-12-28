use kithara::{
    host::{DeckId, HostSettingsChange},
    platform::sync::Arc,
};
use kithara_config::LiveConfig;

use crate::engine::{AppCmd, Command, DeckCmd, DeckSnapshot, EngineSnapshot, MixCmd};

#[derive(Default)]
pub(crate) struct Overlay {
    pending: Vec<(u64, Edit)>,
}

#[derive(Clone)]
enum Edit {
    Mix(MixCmd),
    Deck(DeckId, DeckCmd),
    Host(HostSettingsChange),
}

impl Overlay {
    pub(crate) fn forget(&mut self, seq: u64) {
        self.pending.retain(|(pending, _)| *pending != seq);
    }

    pub(crate) fn over(&self, snapshot: &Arc<EngineSnapshot>) -> Arc<EngineSnapshot> {
        if self.pending.is_empty() {
            return Arc::clone(snapshot);
        }
        let mut drawn = EngineSnapshot::clone(snapshot);
        for (_, edit) in &self.pending {
            edit.lay_over(&mut drawn);
        }
        Arc::new(drawn)
    }

    pub(crate) fn record(&mut self, seq: u64, command: &Command) {
        let edit = match command {
            Command::Mix(cmd) => Edit::Mix(*cmd),
            Command::Deck {
                deck,
                cmd: cmd @ (DeckCmd::SetEqGain { .. } | DeckCmd::SetTempo(_)),
            } => Edit::Deck(*deck, cmd.clone()),
            Command::App(AppCmd::Configure(change)) => Edit::Host(*change),
            Command::Deck { .. } | Command::LoadOntoDeck { .. } | Command::App(_) => return,
        };
        self.pending.push((seq, edit));
    }

    /// Drops the edits `published` already shows or has refused.
    pub(crate) fn retire(&mut self, published: &EngineSnapshot) {
        self.pending
            .retain(|(seq, _)| *seq > published.applied_seq || published.unsettled.contains(seq));
    }
}

impl Edit {
    fn lay_over(&self, drawn: &mut EngineSnapshot) {
        match self {
            Self::Mix(cmd) => lay_mix(*cmd, drawn),
            Self::Deck(id, cmd) => lay_deck(*id, cmd, drawn),
            Self::Host(change) => drawn.host_settings.apply_change(*change),
        }
    }
}

fn lay_deck(id: DeckId, cmd: &DeckCmd, drawn: &mut EngineSnapshot) {
    let eq_mode = drawn.eq_mode;
    let Some(deck) = deck_mut(drawn, id) else {
        return;
    };
    match *cmd {
        DeckCmd::SetEqGain { layout, band, gain } if layout == eq_mode => {
            if let Some(slot) = deck.eq_bands.get_mut(band) {
                *slot = gain;
            }
        }
        DeckCmd::SetTempo(tempo) => deck.tempo = tempo,
        _ => {}
    }
}

fn deck_mut(drawn: &mut EngineSnapshot, id: DeckId) -> Option<&mut DeckSnapshot> {
    drawn.decks.iter_mut().find(|deck| deck.id == id)
}

fn lay_mix(cmd: MixCmd, drawn: &mut EngineSnapshot) {
    match cmd {
        MixCmd::Crossfader(position) => drawn.mix.position = position,
        MixCmd::CrossfadeDuration(length) => drawn.mix.crossfade_length = length,
        MixCmd::MasterVolume(volume) => {
            let change = HostSettingsChange::MasterVolume(volume);
            drawn.host_settings.apply_change(change);
        }
        MixCmd::Gain(id, gain) => {
            if let Some(deck) = deck_mut(drawn, id) {
                deck.strip.gain = gain;
            }
        }
        MixCmd::Fader(id, fader) => {
            if let Some(deck) = deck_mut(drawn, id) {
                deck.strip.fader = fader;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, mem};

    use ::kithara::{
        effects::Ceiling,
        host::{HostSettingsChange, HostSettingsControl},
        platform::{sync::Arc, tokio::sync::mpsc},
        ui::render::ControlAction,
    };
    use kithara_config::LiveConfig;
    use kithara_test_utils::{kithara, off_thread::OffThread};

    use super::Overlay;
    use crate::{
        engine::{AppCmd, Command, EngineSnapshot, mock},
        gui::rig::Rig,
    };

    fn ceiling(value: f32) -> HostSettingsChange {
        HostSettingsChange::LimiterCeiling(Ceiling::try_from(value).expect("a ceiling in range"))
    }

    fn edit(rig: &mut Rig, change: HostSettingsChange) {
        rig.ui.send(Command::App(AppCmd::Configure(change)));
        rig.ui.refresh();
    }

    /// The ceiling the window draws and the one the engine published.
    fn ceilings(rig: &Rig) -> [f32; 2] {
        [&rig.ui.snapshot, &*rig.snapshots.load()]
            .map(|snapshot| snapshot.host_settings.limiter_ceiling().into())
    }

    /// One engine tick; no block renders.
    fn tick(rig: &mut Rig) {
        rig.engine.tick();
        rig.engine.publish();
        rig.frame();
    }

    /// Renders enough blocks for the session to answer every edit in flight.
    fn settle(rig: &mut Rig) {
        crate::mock::render_rig(rig, 4 * u64::from(Rig::DEVICE_BLOCK_FRAMES.get()));
        tick(rig);
    }

    #[kithara::test(native, tokio)]
    async fn an_edit_on_an_idle_session_stays_drawn_until_a_block_confirms_it() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");
        rig.call(|rig| {
            let confirmed = f32::from(Ceiling::DEFAULT);
            assert_eq!(ceilings(rig), [confirmed; 2]);

            edit(rig, ceiling(0.5));
            assert_eq!(ceilings(rig), [0.5, confirmed]);

            assert_eq!(rig.apply().len(), 1);
            for _ in 0..3 {
                tick(rig);
                assert_eq!(rig.applied_seq(), 1);
                assert_eq!(ceilings(rig), [0.5, confirmed], "no block has answered");
            }

            settle(rig);
            assert_eq!(ceilings(rig), [0.5; 2]);
            assert!(rig.snapshots.load().unsettled.is_empty());
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn a_drag_draws_its_last_position_over_the_answers_to_the_earlier_ones() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");
        rig.call(|rig| {
            for value in [0.5, 0.7, 0.5, 0.7, 0.3] {
                edit(rig, ceiling(value));
                assert_eq!(ceilings(rig)[0], value);
                rig.apply();
                crate::mock::render_rig(rig, Rig::DEVICE_BLOCK_FRAMES.get().into());
                tick(rig);
                assert_eq!(ceilings(rig)[0], value);
            }
            settle(rig);
            assert_eq!(ceilings(rig), [0.3; 2]);
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn an_edit_the_session_or_the_engine_never_took_shows_the_confirmed_value() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");
        rig.call(|rig| {
            let confirmed = f32::from(Ceiling::DEFAULT);
            while mock::host(rig).set_limiter_enabled(true).is_ok() {}
            edit(rig, ceiling(0.5));
            assert_eq!(ceilings(rig), [0.5, confirmed]);
            assert_eq!(rig.apply().len(), 1, "the full session refuses the edit");
            tick(rig);
            assert_eq!(ceilings(rig), [confirmed; 2]);

            drop(mem::replace(&mut rig.commands, mpsc::unbounded_channel().1));
            edit(rig, ceiling(0.5));
            assert_eq!(ceilings(rig), [confirmed; 2]);
        })
        .await;
        rig.close().await;
    }

    /// Edit 1 switches the limiter off, 2 and 3 move the ceiling to 0.6 and 0.7.
    /// The engine publishes the limiter on with the ceiling at 0.4.
    #[kithara::test]
    #[case::none_dispatched(0, &[], false, 0.7)]
    #[case::undispatched_edit_over_an_older_answer(2, &[], true, 0.7)]
    #[case::unsettled_edit_over_an_older_answer(3, &[3], true, 0.7)]
    #[case::future_edit_beside_two_settled_ones(3, &[1], false, 0.4)]
    #[case::all_settled(3, &[], true, 0.4)]
    fn an_edit_retires_on_its_own_answer(
        #[case] applied_seq: u64,
        #[case] unsettled: &[u64],
        #[case] enabled: bool,
        #[case] drawn: f32,
    ) {
        let mut overlay = Overlay::default();
        for (seq, change) in (1..).zip([
            HostSettingsChange::LimiterEnabled(false),
            ceiling(0.6),
            ceiling(0.7),
        ]) {
            overlay.record(seq, &Command::App(AppCmd::Configure(change)));
        }
        let mut published = EngineSnapshot::unpublished();
        published.host_settings.apply_change(ceiling(0.4));
        published.applied_seq = applied_seq;
        published.unsettled = unsettled.to_vec();

        overlay.retire(&published);

        let settings = overlay.over(&Arc::new(published)).host_settings;
        assert_eq!(settings.limiter_enabled(), enabled);
        assert_eq!(f32::from(settings.limiter_ceiling()), drawn);
    }

    #[kithara::test(native, tokio)]
    async fn crossfade_controls_keep_the_authored_unit_through_the_engine_echo() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig");
        rig.call(|rig| {
            assert_eq!(rig.scalar("mix.crossfade_duration_unit_index"), 1.0);
            let before = rig.applied_seq();
            rig.send(
                "bar/settings/detail/settings-transport/crossfade-unit",
                ControlAction::SelectIndex(0),
            );
            rig.send(
                "bar/settings/detail/settings-transport/crossfade-value",
                ControlAction::SetScalar(2.0),
            );
            assert_eq!(rig.applied_seq(), before);
            assert_eq!(rig.scalar("mix.crossfade_duration_unit_index"), 0.0);
            assert_eq!(rig.scalar("mix.crossfade_duration_value"), 2.0);
            for _ in 0..3 {
                rig.frame();
                assert_eq!(rig.applied_seq(), before);
                assert_eq!(rig.scalar("mix.crossfade_duration_unit_index"), 0.0);
                assert_eq!(rig.scalar("mix.crossfade_duration_value"), 2.0);
                assert_eq!(rig.text("mix.crossfade_duration_text").as_deref(), Some("2"));
            }
            assert_eq!(rig.pump().len(), 2);
            rig.frame();
            for queue in &rig.queues {
                assert!(matches!(queue.crossfade_settings().duration, ::kithara::play::CrossfadeLength::Bars(bars) if bars.get() == 2));
            }
            rig.send(
                "bar/settings/detail/settings-transport/crossfade-unit",
                ControlAction::SelectIndex(0),
            );
            assert!(
                rig.pump().is_empty(),
                "re-selecting the active unit emits no crossfade command"
            );
            for value in [0.0, -1.0, f64::NAN, 1.5, 65_536.0] {
                rig.send(
                    "bar/settings/detail/settings-transport/crossfade-value",
                    ControlAction::SetScalar(value),
                );
            }
            assert!(rig.pump().is_empty());
            assert_eq!(rig.scalar("mix.crossfade_duration_value"), 2.0);
            for _ in 0..3 {
                rig.frame();
                assert_eq!(rig.scalar("mix.crossfade_duration_unit_index"), 0.0);
            }
            assert!(rig.pump().is_empty(), "ticks never convert authored bars to seconds");
            rig.send(
                "bar/settings/detail/settings-transport/crossfade-unit",
                ControlAction::SelectIndex(1),
            );
            assert_eq!(rig.pump().len(), 1);
            rig.frame();
            assert_eq!(rig.scalar("mix.crossfade_duration_unit_index"), 1.0);
            assert_eq!(rig.scalar("mix.crossfade_duration_value"), 2.0);
            for queue in &rig.queues {
                assert!(matches!(
                    queue.crossfade_settings().duration,
                    ::kithara::play::CrossfadeLength::Seconds(seconds) if seconds == 2.0
                ));
            }
            rig.send(
                "bar/settings/detail/settings-transport/crossfade-unit",
                ControlAction::SelectIndex(1),
            );
            assert!(
                rig.pump().is_empty(),
                "re-selecting seconds emits no crossfade command"
            );
            rig.send(
                "bar/settings/detail/settings-transport/crossfade-unit",
                ControlAction::SelectIndex(2),
            );
            assert!(
                rig.pump().is_empty(),
                "an out-of-range unit index emits no crossfade command"
            );
            assert_eq!(rig.scalar("mix.crossfade_duration_value"), 2.0);
        }).await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn a_moved_fader_draws_its_position_before_and_after_the_echo() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");
        rig.call(|rig| {
            assert!((rig.scalar("mix.crossfader") - 0.5).abs() < f64::EPSILON);
            let before = rig.applied_seq();

            rig.send("mixer/xfade", ControlAction::SetScalar(1.0));

            assert!(
                (rig.scalar("mix.crossfader") - 1.0).abs() < f64::EPSILON,
                "the fader draws the position it was moved to at once"
            );
            assert_eq!(rig.applied_seq(), before, "the engine has not applied it");
            assert!((rig.snapshots.load().mix.position - 0.5).abs() < f32::EPSILON);

            rig.frame();
            assert!(
                (rig.scalar("mix.crossfader") - 1.0).abs() < f64::EPSILON,
                "a frame that reloads an older snapshot keeps the pending position"
            );

            let applied = rig.pump();
            assert_eq!(applied.len(), 1, "one move, one command");
            rig.frame();

            assert_eq!(rig.applied_seq(), applied[0]);
            assert!((rig.snapshots.load().mix.position - 1.0).abs() < f32::EPSILON);
            assert!(
                (rig.scalar("mix.crossfader") - 1.0).abs() < f64::EPSILON,
                "the echoed snapshot keeps the position"
            );
        })
        .await;
        rig.close().await;
    }
}
