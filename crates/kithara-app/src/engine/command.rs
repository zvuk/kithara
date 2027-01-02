use kithara::{
    assets::OfflinePinKey,
    effects::GainDb,
    host::{DeckId, FxSlotChange, HostSettingsChange, OutputDeviceSelection},
    play::{CrossfadeLength, FilterKnob, PitchStep, Position, RouteKnob},
    queue::TrackId,
    signal::SegmentId,
};
use kithara_app_library::{Playable, ResolvedStream};
use url::Url;

use crate::deck::{EqMode, TempoPercent};

#[derive(Debug)]
pub(crate) struct Envelope {
    pub(crate) command: Command,
    pub(crate) seq: u64,
}

#[derive(Debug)]
pub(crate) enum Command {
    Deck {
        deck: DeckId,
        cmd: DeckCmd,
    },
    Mix(MixCmd),
    LoadOntoDeck {
        deck: DeckId,
        track: Box<Playable>,
        resolved: Option<ResolvedStream>,
    },
    App(AppCmd),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DeckCmd {
    TogglePlay,
    #[cfg(not(target_arch = "wasm32"))]
    Play,
    Pause,
    #[cfg(not(target_arch = "wasm32"))]
    Stop,
    Next,
    Prev,
    SeekTrack {
        item: TrackId,
        signal_origin: u64,
        segment: SegmentId,
        to: Position,
    },
    #[cfg(not(target_arch = "wasm32"))]
    SeekBy(f64),
    #[cfg(not(target_arch = "wasm32"))]
    SeekSeconds {
        queue_rev: u64,
        track_index: usize,
        seconds: f64,
    },
    SetEqGain {
        layout: EqMode,
        band: usize,
        gain: GainDb,
    },
    RemoveTrack(TrackId),
    SetTempo(TempoPercent),
    SetQuality {
        track: TrackId,
        variant: Option<usize>,
        resolved: Option<ResolvedStream>,
    },
    ToggleSync,
    Pitch(PitchStep),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MixCmd {
    Crossfader(f32),
    CrossfadeDuration(CrossfadeLength),
    /// Channel gain in decibels, the deck's trim before its EQ.
    Gain(DeckId, f32),
    /// Channel fader, `0.0..=1.0`, the deck's volume after its FX units.
    Fader(DeckId, f32),
    Filter(DeckId, FilterKnob),
    Route {
        deck: DeckId,
        unit: usize,
        amount: RouteKnob,
        zero_position: f32,
    },
    MasterVolume(f32),
}

#[derive(Debug, Clone)]
pub enum AppCmd {
    SetOutputDevice(OutputDeviceSelection),
    RefreshOutputDevices,
    SetEqMode(EqMode),
    ResetEqMode(EqMode),
    Configure(HostSettingsChange),
    /// Edits of session FX slots the Host takes whole or not at all.
    Fx(Vec<FxSlotChange>),
    StepTempo(f32),
    BroadcastToggle,
    SetBroadcastBindMode(crate::broadcast::BroadcastBindMode),
    StartRecording,
    StopRecording,
    CutRecording,
    SetRecordingGain(f32),
    ClearRecordingClip,
    PinOffline {
        source: Url,
        variant: Option<String>,
    },
    UnpinOffline {
        key: OfflinePinKey,
    },
    Shutdown,
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use ::kithara::{effects::GainDb, ui::render::ControlAction};
    use kithara_test_utils::{kithara, off_thread::OffThread};

    use crate::gui::rig::Rig;

    mod consts {
        pub(super) const KNOB: f64 = 1e-4;
    }

    #[kithara::test(native)]
    fn audio_output_command_reaches_host_and_is_published_without_mirroring_fields() {
        use ::kithara::host::{OutputDeviceId, OutputDeviceSelection};

        use super::{AppCmd, Command, Envelope};

        let mut rig = Rig::offline();
        let requested = OutputDeviceSelection::Named(OutputDeviceId::from("usb:42".to_owned()));
        rig.engine.apply(Envelope {
            command: Command::App(AppCmd::SetOutputDevice(requested.clone())),
            seq: 1,
        });
        rig.engine.publish();
        assert_eq!(rig.snapshots.load().output_device.requested, requested);
    }

    #[kithara::test(native, tokio)]
    async fn a_gain_for_a_replaced_band_layout_is_rejected_and_echoed() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");
        rig.call(|rig| {
            let mid = f32::from(GainDb::at_knob(0.75));
            rig.send("mixer/a/three-band/mid-3", ControlAction::SetScalar(0.75));
            rig.pump();
            crate::mock::render_rig(rig, 128);
            rig.frame();
            assert!((rig.scalar("deck.eq.mid@deck=a") - 0.75).abs() < consts::KNOB);
            assert_eq!(rig.queues[0].eq_gain(1), Some(mid));

            rig.message(crate::gui::message::Message::SetEqMode(
                crate::deck::EqMode::FourBand,
            ));
            rig.send("mixer/a/three-band/high-3", ControlAction::SetScalar(0.0));
            let applied = rig.pump();
            crate::mock::render_rig(rig, 128);
            assert_eq!(
                applied.len(),
                2,
                "the UI still draws three bands, so the gain names the three-band layout"
            );
            rig.frame();

            assert_eq!(
                rig.applied_seq(),
                applied[1],
                "a rejected command is echoed like any other"
            );
            let queue = &rig.queues[0];
            assert_eq!(queue.eq_band_count(), 4);
            assert_eq!(
                queue.eq_gain(2),
                Some(mid),
                "high-mid keeps the gain the mid band folded into it"
            );
            assert_eq!(queue.eq_gain(3), Some(0.0), "the high band is untouched");
            assert!((rig.scalar("deck.eq.bands@deck=a") - 4.0).abs() < f64::EPSILON);
            assert!((rig.scalar("deck.eq.high_mid@deck=a") - 0.75).abs() < consts::KNOB);
            assert!((rig.scalar("deck.eq.high@deck=a") - 0.5).abs() < consts::KNOB);
        })
        .await;
        rig.close().await;
    }
}
