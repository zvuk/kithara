use kithara::{
    host::{DeckId, FxSlotChange, HostSettingsChange},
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
    Fx(Vec<FxSlotChange>),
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
                cmd: cmd @ (DeckCmd::SetEqGain { .. } | DeckCmd::SetTempo(_) | DeckCmd::ToggleSync),
            } => Edit::Deck(*deck, cmd.clone()),
            Command::App(AppCmd::Configure(change)) => Edit::Host(*change),
            Command::App(AppCmd::Fx(changes)) => Edit::Fx(changes.clone()),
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
            Self::Fx(changes) => {
                for cell in drawn.fx.resolve(changes).into_iter().flatten() {
                    drawn.fx.apply(cell, None);
                }
            }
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
        DeckCmd::ToggleSync => deck.sync_echo = Some(!deck.sync_requested()),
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
        MixCmd::Route {
            deck,
            unit,
            amount,
            zero_position,
        } => {
            if let Some(deck) = deck_mut(drawn, deck)
                && let Some(route @ Some(_)) = deck.routes.get_mut(unit)
            {
                *route = Some(amount);
                deck.zero_positions[unit] = zero_position;
            }
        }
        MixCmd::Filter(id, knob) => {
            if let Some(deck) = deck_mut(drawn, id) {
                deck.filter = knob;
            }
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
        effects::{Ceiling, MasterFx},
        host::{
            FxParamChange, FxRackSnapshot, FxSlotAddress, FxSlotChange, FxSlotEdit,
            FxSlotParamSnapshot, HostSettingsChange, HostSettingsControl,
        },
        platform::{sync::Arc, tokio::sync::mpsc},
        ui::render::ControlAction,
    };
    use kithara_config::LiveConfig;
    use kithara_test_utils::{kithara, off_thread::OffThread};

    use super::Overlay;
    use crate::{
        engine::{AppCmd, Command, EngineSnapshot, mock},
        gui::{rig::Rig, test_fixture::studio_rack},
    };

    fn ceiling(value: f32) -> HostSettingsChange {
        HostSettingsChange::LimiterCeiling(Ceiling::try_from(value).expect("a ceiling in range"))
    }

    fn edit(rig: &mut Rig, change: HostSettingsChange) {
        rig.ui.send(Command::App(AppCmd::Configure(change)));
        rig.ui.refresh();
    }

    fn ceilings(rig: &Rig) -> [f32; 2] {
        [&rig.ui.snapshot, &*rig.snapshots.load()]
            .map(|snapshot| snapshot.host_settings.limiter_ceiling().into())
    }

    fn tick(rig: &mut Rig) {
        rig.engine.tick();
        rig.engine.publish();
        rig.frame();
    }

    fn settle(rig: &mut Rig) {
        crate::mock::render_rig(rig, 4 * u64::from(Rig::DEVICE_BLOCK_FRAMES.get()));
        tick(rig);
    }

    #[kithara::test(native, tokio)]
    async fn absent_rack_cells_and_parameters_do_not_submit_edits() {
        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("empty rack");
        rig.call(|rig| {
            settle(rig);
            assert!(rig.flag("mixer.unavailable@deck=a,slot=0"));
            assert!(rig.flag("rack.absent@slot=0,param=0"));
            assert_eq!(rig.text("rack.caption@slot=0,param=0"), None);
            rig.send("mixer/fx0/a", ControlAction::SetScalar(0.75));
            rig.send("mixer/dock0/p0/knob", ControlAction::SetScalar(0.75));
            assert!(rig.apply().is_empty());
            assert_eq!(rig.ui.snapshot.decks[0].routes[0], None);
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn delay_time_follows_a_new_output_rate() {
        use std::num::NonZeroU32;
        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::mastering()))
            .await
            .expect("offline production rack");
        rig.call(|rig| {
            settle(rig);
            rig.send("mixer/tab1", ControlAction::Activate);
            let delay = FxSlotChange::new(FxSlotAddress::Rack(1), 0, 12000.0);
            rig.ui.send(Command::App(AppCmd::Fx(vec![delay])));
            rig.apply();
            for (rate, expected) in [(48000, "250ms"), (96000, "125ms")] {
                mock::host(rig)
                    .set_sample_rate(NonZeroU32::new(rate).unwrap())
                    .expect("supported output rate");
                settle(rig);
                assert_eq!(rig.snapshots.load().output_rate, rate);
                assert_eq!(
                    rig.text("rack.caption@slot=1,param=0").as_deref(),
                    Some(expected)
                );
            }
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn each_dock_knob_changes_just_its_published_parameter() {
        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::mastering()))
            .await
            .expect("offline production rack");
        rig.call(|rig| {
            settle(rig);
            for (slot, count) in [3, 3, 4, 4].into_iter().enumerate() {
                rig.send(&format!("mixer/tab{slot}"), ControlAction::Activate);
                let address = FxSlotAddress::Rack(slot);
                for index in 0..count {
                    let before = rig.snapshots.load_full();
                    let param = before.fx.parameter(address, index).unwrap();
                    let limits = param.descriptor().range();
                    let (dial, value) = if param.value() == *limits.start() {
                        (1.0, *limits.end())
                    } else {
                        (0.0, *limits.start())
                    };
                    let key = format!("rack.control@slot={slot},param={index}");
                    rig.send(
                        &format!("mixer/dock{slot}/p{index}/knob"),
                        ControlAction::SetScalar(dial),
                    );
                    assert_eq!(rig.scalar(&key), dial);
                    assert_eq!(rig.apply().len(), 1);
                    settle(rig);
                    let after = rig.snapshots.load();
                    assert_eq!(after.fx.value(address, index), Some(value), "{key}");
                    assert_eq!(rig.scalar(&key), dial);
                    assert_eq!(
                        before.fx.slot(FxSlotAddress::Rack(4)),
                        after.fx.slot(FxSlotAddress::Rack(4))
                    );
                    assert_eq!(before.fx.master(), after.fx.master());
                    for (left, right) in before.decks.iter().zip(&after.decks) {
                        assert_eq!(left.routes, right.routes);
                        assert_eq!(left.filter, right.filter);
                    }
                }
            }
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn rack_controls_address_their_deck_and_slot() {
        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::mastering()))
            .await
            .expect("offline production rack");
        rig.call(|rig| {
            settle(rig);
            assert!(rig.flag("rack.selected@slot=0"));
            rig.send("mixer/tab2", ControlAction::Activate);
            assert!(rig.flag("rack.selected@slot=2"));
            rig.send("mixer/fx1/label", ControlAction::Activate);
            assert!(rig.flag("rack.selected@slot=1"));
            let cell = "mixer/fx2/b";
            rig.send(cell, ControlAction::Activate);
            assert!(rig.flag("rack.selected@slot=2"));
            assert!(rig.apply().is_empty());
            rig.send("mixer/dock2/p3/knob", ControlAction::SetScalar(0.375));
            rig.send("mixer/a/filter", ControlAction::SetScalar(-0.45));
            let read = "mixer.route@deck=b,slot=2";
            for position in [-0.55, -0.07, 0.07, 0.0, 1.0] {
                rig.send(cell, ControlAction::SetScalar(position));
                for _ in 0..2 {
                    assert!((rig.scalar(read) - position).abs() < 1e-6);
                    assert_eq!(rig.flag("mixer.active@deck=b"), position.abs() > 0.1);
                    assert!(!rig.flag("mixer.active@deck=a"));
                    rig.apply();
                    settle(rig);
                }
            }
            assert_eq!(rig.scalar("mixer.filter@deck=a"), -0.45);
            assert_eq!(rig.scalar("mixer.filter@deck=b"), 0.0);
            assert_eq!(rig.scalar("rack.control@slot=2,param=3"), 0.375);
            for width in [1156.0, 1155.0, 390.0, 1156.0] {
                rig.ui
                    .ui
                    .cache
                    .window
                    .set_size(iced::Size::new(width, 493.0));
                rig.frame();
                assert_eq!(rig.scalar(read), 1.0);
            }
            for _ in 0..2 {
                rig.ui.ui.cache.modules.toggle("mix");
                rig.frame();
                assert_eq!(rig.scalar(read), 1.0);
            }
            rig.send("mixer/tab0", ControlAction::Activate);
            rig.send("mixer/dock2/p3/knob", ControlAction::SetScalar(0.75));
            assert!(rig.apply().is_empty());
            rig.send("mixer/tab2", ControlAction::Activate);
            assert_eq!(rig.scalar("rack.control@slot=2,param=3"), 0.375);
            drop(mem::replace(&mut rig.commands, mpsc::unbounded_channel().1));
            rig.send(cell, ControlAction::SetScalar(-1.0));
            rig.frame();
            assert_eq!(rig.scalar(read), 1.0);
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn rack_edits_wait_for_their_own_publication() {
        use ::kithara::play::{FilterKnob, RouteKnob};

        use crate::engine::MixCmd;
        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::mastering()))
            .await
            .expect("offline production rack");
        rig.call(|rig| {
            settle(rig);
            let initial = rig.snapshots.load_full();
            let [a, b] = [rig.deck("a"), rig.deck("b")];
            let route = |id, unit, value| {
                Command::Mix(MixCmd::Route {
                    deck: id,
                    unit,
                    amount: RouteKnob::checked(value).expect("route"),
                    zero_position: 0.0,
                })
            };
            let filter = FilterKnob::checked(-0.45).expect("low pass");
            let rack = FxSlotAddress::Rack;
            let phase =
                |value| Command::App(AppCmd::Fx(vec![FxSlotChange::new(rack(2), 3, value)]));
            let amount = |view: &EngineSnapshot, deck: usize, unit: usize| {
                view.decks[deck].routes[unit].map(f32::from)
            };
            assert_eq!(amount(&initial, 0, 0), Some(0.0));
            for command in [
                route(a, 0, -0.5),
                route(b, 1, 0.75),
                Command::Mix(MixCmd::Filter(a, filter)),
                phase(0.375),
                phase(2.0),
            ] {
                rig.ui.send(command);
            }
            rig.apply();
            tick(rig);
            assert_eq!(rig.snapshots.load().unsettled, [1, 2, 3, 4]);
            assert_eq!(amount(&rig.ui.snapshot, 0, 0), Some(-0.5));
            assert_eq!(amount(&rig.snapshots.load(), 0, 0), Some(0.0));
            assert_eq!(rig.ui.snapshot.fx.value(rack(2), 3), Some(0.375));
            rig.ui.send(route(a, 0, 0.0));
            rig.apply();
            tick(rig);
            assert!(rig.snapshots.load().unsettled.contains(&6));
            assert_eq!(amount(&rig.ui.snapshot, 0, 0), Some(0.0));
            settle(rig);
            let end = rig.snapshots.load_full();
            assert!(end.unsettled.is_empty());
            assert_eq!(amount(&end, 0, 0), Some(0.0));
            assert_eq!(amount(&end, 1, 1), Some(0.75));
            assert_eq!(end.decks[0].filter, filter);
            assert_eq!(end.decks[1].filter, FilterKnob::DEFAULT);
            assert_eq!(end.fx.value(rack(2), 3), Some(0.375));
            assert_eq!(initial.fx.slot(rack(4)), end.fx.slot(rack(4)));
            assert_eq!(initial.fx.master(), end.fx.master());

            rig.ui.send(route(a, 0, -0.5));
            rig.apply();
            tick(rig);
            rig.ui.send(route(a, 0, 0.0));
            settle(rig);
            assert_eq!(amount(&rig.snapshots.load(), 0, 0), Some(-0.5));
            assert_eq!(amount(&rig.ui.snapshot, 0, 0), Some(0.0));
            rig.apply();
            tick(rig);
            assert_eq!(amount(&rig.ui.snapshot, 0, 0), Some(0.0));
            settle(rig);
            assert!(rig.snapshots.load().unsettled.is_empty());
        })
        .await;
        rig.close().await;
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

    fn select(index: usize, choice: Option<MasterFx>) -> FxSlotChange {
        FxSlotChange {
            slot: FxSlotAddress::Master(index),
            edit: FxSlotEdit::Select(choice),
        }
    }

    fn switch(index: usize, on: bool) -> FxSlotChange {
        FxSlotChange {
            slot: FxSlotAddress::Master(index),
            edit: FxSlotEdit::Switch(on),
        }
    }

    fn standing(rack: &FxRackSnapshot) -> [(Option<MasterFx>, Vec<f64>); 2] {
        [0, 1].map(|index| {
            let slot = rack.slot(FxSlotAddress::Master(index)).expect("a slot");
            (
                slot.choice(),
                slot.params().map(FxSlotParamSnapshot::value).collect(),
            )
        })
    }

    #[kithara::test]
    #[case::the_mixed_batch_waits(&[1, 2, 3], (Some(MasterFx::Drive), &[0.75, 1.0]), (Some(MasterFx::Glue), &[1.0 / 3.0, 0.0]))]
    #[case::the_mixed_batch_is_refused(&[2, 3], (Some(MasterFx::Sub), &[120.0, 0.0]), (Some(MasterFx::Glue), &[1.0 / 3.0, 1.0]))]
    #[case::the_last_batch_waits(&[3], (Some(MasterFx::Sub), &[120.0, 0.0]), (Some(MasterFx::Glue), &[1.0 / 3.0, 0.0]))]
    #[case::all_are_refused(&[], (Some(MasterFx::Sub), &[120.0, 0.0]), (Some(MasterFx::Tone), &[1.0, 1.0, 1.0, 0.0]))]
    fn a_refused_slot_batch_leaves_whole_and_alone(
        #[case] unsettled: &[u64],
        #[case] first: (Option<MasterFx>, &[f64]),
        #[case] second: (Option<MasterFx>, &[f64]),
    ) {
        let turn = FxSlotEdit::Control(
            MasterFx::Drive,
            FxParamChange {
                index: 0,
                value: 0.75,
            },
        );
        let turned = FxSlotChange {
            slot: FxSlotAddress::Master(0),
            edit: turn,
        };
        let mut overlay = Overlay::default();
        for (seq, batch) in (1..).zip([
            vec![
                select(0, Some(MasterFx::Drive)),
                turned,
                switch(0, true),
                select(1, None),
            ],
            vec![switch(1, true)],
            vec![select(1, Some(MasterFx::Glue))],
        ]) {
            overlay.record(seq, &Command::App(AppCmd::Fx(batch)));
        }
        let mut published = EngineSnapshot::unpublished();
        published.fx = studio_rack();
        published.applied_seq = 3;
        published.unsettled = unsettled.to_vec();

        overlay.retire(&published);

        let drawn = standing(&overlay.over(&Arc::new(published)).fx);
        assert_eq!(
            drawn,
            [first, second].map(|(fx, params)| (fx, params.to_vec()))
        );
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

    #[kithara::test(native, tokio)]
    async fn single_deck_snapshot_prevents_earlier_pending_edit_from_overwriting_newer_confirmation()
     {
        use ::kithara::play::{FilterKnob, RouteKnob};

        use crate::engine::MixCmd;

        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::mastering()))
            .await
            .expect("offline production rack");
        rig.call(|rig| {
            settle(rig);
            let [a, b] = [rig.deck("a"), rig.deck("b")];
            let route = |value| {
                Command::Mix(MixCmd::Route {
                    deck: a,
                    unit: 0,
                    amount: RouteKnob::checked(value).expect("route"),
                    zero_position: 0.0,
                })
            };
            let first_filter = FilterKnob::checked(-0.45).expect("low pass");
            let second_filter = FilterKnob::checked(0.65).expect("high pass");

            for command in [
                route(-0.5),
                route(0.75),
                Command::Mix(MixCmd::Filter(a, first_filter)),
                Command::Mix(MixCmd::Filter(a, second_filter)),
            ] {
                rig.ui.send(command);
            }
            assert_eq!(rig.apply(), [1, 2, 3, 4]);

            let pending_a = rig.queues[0].snapshot();
            let view_b = rig.queues[1].snapshot();
            crate::mock::render_rig(rig, 4 * u64::from(Rig::DEVICE_BLOCK_FRAMES.get()));
            assert_eq!(
                rig.queues[0].fx_route(0).and_then(|r| r.value()),
                Some(0.75)
            );
            assert_eq!(rig.queues[0].mix_settings().filter(), second_filter);

            let atomic_pending = Arc::new(rig.engine.snapshot_from(&[(a, pending_a), (b, view_b)]));
            assert_eq!(atomic_pending.unsettled, [1, 2, 3, 4]);
            assert_eq!(atomic_pending.decks[0].routes[0].map(f32::from), Some(0.0));
            assert_eq!(atomic_pending.decks[0].filter, FilterKnob::DEFAULT);
            rig.snapshots.store(atomic_pending);
            rig.frame();
            assert_eq!(
                rig.ui.snapshot.decks[0].routes[0].map(f32::from),
                Some(0.75)
            );
            assert_eq!(rig.ui.snapshot.decks[0].filter, second_filter);

            tick(rig);
            let settled = rig.snapshots.load();
            assert!(settled.unsettled.is_empty());
            assert_eq!(settled.decks[0].routes[0].map(f32::from), Some(0.75));
            assert_eq!(settled.decks[0].filter, second_filter);
            assert_eq!(
                rig.ui.snapshot.decks[0].routes[0].map(f32::from),
                Some(0.75)
            );
            assert_eq!(rig.ui.snapshot.decks[0].filter, second_filter);
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn refused_zero_and_reset_edits_keep_the_confirmed_side_selection() {
        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::mastering()))
            .await
            .expect("offline production rack");
        rig.call(|rig| {
            settle(rig);
            let [a, b] = [rig.deck("a"), rig.deck("b")];
            let cell = "mixer/fx0/a";
            let read = "mixer.route@deck=a,slot=0";

            rig.send(cell, ControlAction::SetScalar(-0.07));
            assert_eq!(rig.apply().len(), 1);
            settle(rig);
            assert!((rig.scalar(read) - (-0.07)).abs() < 1e-6);
            let confirmed_send = rig.queues[0].snapshot();

            rig.send(cell, ControlAction::SetScalar(0.07));
            assert_eq!(rig.apply().len(), 1);
            tick(rig);
            assert!((rig.scalar(read) - 0.07).abs() < 1e-6);
            assert_eq!(rig.snapshots.load().unsettled.len(), 1);

            let refused_opposite = Arc::new(
                rig.engine
                    .snapshot_from(&[(a, confirmed_send), (b, rig.queues[1].snapshot())]),
            );
            assert!(refused_opposite.unsettled.is_empty());
            rig.snapshots.store(refused_opposite);
            rig.frame();
            assert!((rig.scalar(read) - (-0.07)).abs() < 1e-6);

            settle(rig);
            rig.send(cell, ControlAction::SetScalar(-0.07));
            assert_eq!(rig.apply().len(), 1);
            settle(rig);
            assert!((rig.scalar(read) - (-0.07)).abs() < 1e-6);
            let confirmed_send = rig.queues[0].snapshot();

            rig.send(cell, ControlAction::SetScalar(0.0));
            assert_eq!(rig.apply().len(), 1);
            tick(rig);
            assert!(rig.scalar(read).abs() < 1e-6);
            assert_eq!(rig.snapshots.load().unsettled.len(), 1);

            let refused_reset = Arc::new(
                rig.engine
                    .snapshot_from(&[(a, confirmed_send), (b, rig.queues[1].snapshot())]),
            );
            assert!(refused_reset.unsettled.is_empty());
            rig.snapshots.store(refused_reset);
            rig.frame();
            assert!((rig.scalar(read) - (-0.07)).abs() < 1e-6);

            settle(rig);
            assert!(rig.scalar(read).abs() < 1e-6);
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn deck_filters_preserve_signed_below_floor_and_bypass_positions_independently() {
        let rig = OffThread::spawn("rack", || Ok::<_, Infallible>(Rig::mastering()))
            .await
            .expect("offline production rack");
        rig.call(|rig| {
            settle(rig);
            for (filter_a, filter_b) in [
                (-0.45, 0.0),
                (-0.07, 0.07),
                (0.0, -0.07),
                (0.07, 0.45),
                (0.45, 0.0),
            ] {
                rig.send("mixer/a/filter", ControlAction::SetScalar(filter_a));
                rig.send("mixer/b/filter", ControlAction::SetScalar(filter_b));
                assert!((rig.scalar("mixer.filter@deck=a") - filter_a).abs() < 1e-6);
                assert!((rig.scalar("mixer.filter@deck=b") - filter_b).abs() < 1e-6);
                rig.apply();
                settle(rig);
                assert!((rig.scalar("mixer.filter@deck=a") - filter_a).abs() < 1e-6);
                assert!((rig.scalar("mixer.filter@deck=b") - filter_b).abs() < 1e-6);
                let published = rig.snapshots.load();
                assert!((f64::from(published.decks[0].filter) - filter_a).abs() < 1e-6);
                assert!((f64::from(published.decks[1].filter) - filter_b).abs() < 1e-6);
                assert!(!rig.flag("mixer.active@deck=a"));
                assert!(!rig.flag("mixer.active@deck=b"));
            }
        })
        .await;
        rig.close().await;
    }
}
