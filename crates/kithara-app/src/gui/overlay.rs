use kithara::{host::DeckId, platform::sync::Arc};

use crate::engine::{Command, DeckCmd, DeckSnapshot, EngineSnapshot, MixCmd};

#[derive(Default)]
pub(crate) struct Overlay {
    pending: Vec<(u64, Edit)>,
}

#[derive(Clone)]
enum Edit {
    Mix(MixCmd),
    Deck(DeckId, DeckCmd),
}

impl Overlay {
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
            Command::Deck { .. } | Command::LoadOntoDeck { .. } | Command::App(_) => return,
        };
        self.pending.push((seq, edit));
    }

    pub(crate) fn retire(&mut self, applied_seq: u64) {
        self.pending.retain(|(seq, _)| *seq > applied_seq);
    }
}

impl Edit {
    fn lay_over(&self, drawn: &mut EngineSnapshot) {
        match self {
            Self::Mix(cmd) => lay_mix(*cmd, drawn),
            Self::Deck(id, cmd) => lay_deck(*id, cmd, drawn),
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
        MixCmd::MasterVolume(volume) => drawn.mix.group_master = volume,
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
    use std::convert::Infallible;

    use ::kithara::ui::render::ControlAction;
    use kithara_test_utils::{kithara, off_thread::OffThread};

    use crate::gui::rig::Rig;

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
