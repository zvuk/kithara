use kithara_command::Target;

use super::*;
use crate::bridge::{DeckMixSettings, DeckMixSettingsChange};

const WINDOW: usize = 1470;
const EPOCH: SessionEpoch = SessionEpoch::new(0);

#[kithara::test]
fn output_meter_measures_final_stereo_windows_without_changing_samples() {
    let run = |enabled: bool| {
        let config = DeckMixerConfig::builder()
            .eq_bands(0)
            .mix(DeckMixSettings::builder().volume(0.5.into()).build())
            .build();
        let (mut mixer, mut ends) = mixer_with_config(config, 64);
        let mut samples = [-0.5, 0.25].repeat(WINDOW * 6);
        samples[(WINDOW - 1) * 2 + 1] = -0.75;
        send(
            &mut ends,
            When::Next,
            vec![
                DeckPart::Attach {
                    slot: A,
                    item_id: kithara_events::TrackId::allocate(),
                    pcm: pcm_samples(1.0, &samples, false),
                    segment: SegmentId::FIRST,
                },
                DeckPart::Start {
                    slot: A,
                    fade: Fade::Crossfade(CrossfadeSettings {
                        duration: 0.0,
                        ..CrossfadeSettings::default()
                    }),
                },
            ],
        );
        let activation =
            enabled.then(|| send(&mut ends, When::Next, vec![DeckPart::OutputMeter(true)]));
        let mut outputs = Vec::new();
        let mut start = 0;
        for frames in [512, 512, 445, 1] {
            outputs.push(render_stereo(&mut mixer, EPOCH, start, frames));
            start += frames;
            let report = ends.deck.snapshot.read().output_meter;
            if start == WINDOW
                && let Some(activation) = activation
            {
                let report = report.expect("one complete stereo window");
                assert_eq!(report.activation, activation);
                assert_eq!(report.peaks, [0.125, 0.1875]);
            } else {
                assert!(report.is_none(), "meter is disabled or window incomplete");
            }
        }
        send(
            &mut ends,
            When::Next,
            vec![DeckPart::Mix(DeckMixSettingsChange::Muted(true))],
        );
        for window in 0..4 {
            for frames in [512, 512, 446] {
                outputs.push(render_stereo(&mut mixer, EPOCH, start, frames));
                start += frames;
            }
            if window == 0 && enabled {
                let report = ends
                    .deck
                    .snapshot
                    .read()
                    .output_meter
                    .expect("mute transition");
                assert!(report.peaks[0] > 0.0, "mute keeps the existing fader ramp");
                assert_eq!(report.peaks[1], report.peaks[0] * 0.5);
            }
        }
        let report = ends.deck.snapshot.read().output_meter;
        assert_eq!(report.map(|value| value.peaks), enabled.then_some([0.0; 2]));
        outputs
    };

    assert_eq!(run(true), run(false));
}

#[kithara::test]
fn output_meter_starts_fresh_after_reenable_and_output_reset() {
    let (mut mixer, mut ends) = mixer();
    let first = send(&mut ends, When::Next, vec![DeckPart::OutputMeter(true)]);
    for (start, frames) in [(0, 512), (512, 512), (1024, 446)] {
        render_frames(&mut mixer, start, frames);
    }
    let old = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("first window");
    assert_eq!(old.activation, first);

    send(
        &mut ends,
        When::At(frame_at(WINDOW + 2)),
        vec![DeckPart::OutputMeter(false)],
    );
    send(&mut ends, When::Next, vec![DeckPart::OutputMeter(false)]);
    render_frames(&mut mixer, WINDOW, 1);
    assert!(ends.deck.snapshot.read().output_meter.is_none());

    let next = send(&mut ends, When::Next, vec![DeckPart::OutputMeter(true)]);
    for (start, frames) in [(1471, 512), (1983, 512), (2495, 445)] {
        render_frames(&mut mixer, start, frames);
        assert!(ends.deck.snapshot.read().output_meter.is_none());
    }
    render_frames(&mut mixer, 2940, 1);
    let fresh = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("fresh window");
    assert_eq!(fresh.activation, next);
    assert!(fresh.sequence > old.sequence);

    render_frames(&mut mixer, 2941, 512);
    let epoch = SessionEpoch::new(1);
    for (start, frames) in [(0, 512), (512, 512), (1024, 445)] {
        render_frames_in(&mut mixer, epoch, start, frames);
        assert!(ends.deck.snapshot.read().output_meter.is_none());
    }
    render_frames_in(&mut mixer, epoch, 1469, 1);
    let reset = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("reset window");
    assert_eq!(reset.activation, next);
    assert!(reset.sequence > fresh.sequence);
}

#[kithara::test]
fn output_meter_starts_fresh_after_a_host_rate_change() {
    /// Frames in one meter window at the resized host rate.
    const RESIZED: usize = 1600;

    let (mut mixer, mut ends) = mixer();
    let activation = send(&mut ends, When::Next, vec![DeckPart::OutputMeter(true)]);
    for (start, frames) in [(0, 512), (512, 512), (1024, 446)] {
        render_frames(&mut mixer, start, frames);
    }
    let before = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("first window");
    assert_eq!(before.activation, activation);

    render_frames(&mut mixer, WINDOW, 512);
    mixer
        .mixer
        .update_sample_rate(NonZeroU32::new(48_000).expect("static sample rate"));
    render_frames(&mut mixer, WINDOW + 512, 1);
    assert!(
        ends.deck.snapshot.read().output_meter.is_none(),
        "a rate change discards the published report and the partial window"
    );

    let mut start = WINDOW + 513;
    let mut rendered = 1;
    while rendered < RESIZED - 1 {
        let frames = (RESIZED - 1 - rendered).min(512);
        render_frames(&mut mixer, start, frames);
        start += frames;
        rendered += frames;
        assert!(
            ends.deck.snapshot.read().output_meter.is_none(),
            "the window follows the new rate, so frames before it complete nothing"
        );
    }
    render_frames(&mut mixer, start, 1);
    let after = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("one complete window at the new rate");
    assert_eq!(after.activation, activation);
    assert!(after.sequence > before.sequence);
}

#[kithara::test]
fn output_meter_reads_the_effect_tail_after_the_source_ends() {
    use kithara_effects::delay::{
        DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass,
    };

    let config = DeckMixerConfig::builder()
        .eq_bands(0)
        .fx_units(1)
        .mix(DeckMixSettings::builder().volume(0.5.into()).build())
        .build();
    let (mut mixer, mut ends) = mixer_with_config(config, 64);
    let delay = FeedbackDelay::new(
        FeedbackDelayConfig::builder()
            .sample_rate(shape().sample_rate)
            .capacity(NonZeroUsize::new(4096).expect("capacity"))
            .time(DelayTime::checked(2048.0).expect("delay"))
            .feedback(Feedback::MIN)
            .high_pass(FeedbackHighPass::MIN)
            .build(),
        &pools(),
    )
    .expect("delay fits the pool");
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Fx(crate::bridge::DeckFxChange::Install {
                unit: 0,
                effect: Box::new(delay),
            }),
            DeckPart::Fx(crate::bridge::DeckFxChange::Mix {
                unit: 0,
                value: crate::bridge::FxMix::MAX,
            }),
            DeckPart::Fx(crate::bridge::DeckFxChange::Power { unit: 0, on: true }),
            DeckPart::Attach {
                slot: A,
                item_id: kithara_events::TrackId::allocate(),
                pcm: pcm_samples(1.0, &[-0.5, 0.25].repeat(BLOCK), true),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Crossfade(CrossfadeSettings {
                    duration: 0.0,
                    ..CrossfadeSettings::default()
                }),
            },
        ],
    );
    for start in [0, 512, 1024, 1536] {
        render(&mut mixer, start);
    }

    send(&mut ends, When::Next, vec![DeckPart::OutputMeter(true)]);
    for (start, frames) in [(2048, 512), (2560, 512), (3072, 446)] {
        render_frames(&mut mixer, start, frames);
    }
    let snapshot = ends.deck.snapshot.read();
    assert_ne!(snapshot.slots[A.index()].state, SlotState::Playing);
    assert_eq!(
        snapshot.output_meter.expect("tail window").peaks,
        [0.125, 0.0625]
    );
}

#[kithara::test]
fn output_meter_discards_report_and_partial_window_on_invalid_stereo_output() {
    let (mut mixer, mut ends) = mixer();
    send(&mut ends, When::Next, vec![DeckPart::OutputMeter(true)]);
    for (start, frames) in [(0, 512), (512, 512), (1024, 446)] {
        render_frames(&mut mixer, start, frames);
    }
    let first = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("first window");
    render_frames(&mut mixer, WINDOW, 1000);

    let mut mono = vec![0.0_f32; 512];
    let inputs: [&[f32]; 0] = [];
    let mut outputs = [&mut mono[..]];
    let mut buffers = ProcBuffers {
        inputs: &inputs,
        outputs: &mut outputs,
    };
    render_realtime(&mut mixer, EPOCH, WINDOW + 1000, 512, &mut buffers);
    assert!(
        ends.deck.snapshot.read().output_meter.is_none(),
        "a block without stereo coverage invalidates the published window"
    );

    let resumed = WINDOW + 1512;
    for (start, frames) in [(resumed, 512), (resumed + 512, 512), (resumed + 1024, 445)] {
        render_frames(&mut mixer, start, frames);
        assert!(
            ends.deck.snapshot.read().output_meter.is_none(),
            "frames before the invalid block do not complete a window"
        );
    }
    render_frames(&mut mixer, resumed + WINDOW - 1, 1);
    let recovered = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("one complete window after recovery");
    assert_eq!(recovered.activation, first.activation);
    assert!(recovered.sequence > first.sequence);
}

#[kithara::test]
fn output_meter_peaks_skip_non_finite_samples() {
    let config = DeckMixerConfig::builder().eq_bands(0).build();
    let (mut mixer, mut ends) = mixer_with_config(config, 64);
    let mut samples = [0.0_f32, f32::NAN].repeat(WINDOW * 2);
    for (frame, [left, right]) in [
        (3, [f32::INFINITY, f32::INFINITY]),
        (17, [-1.5, f32::NEG_INFINITY]),
        (WINDOW - 2, [f32::NAN, f32::NAN]),
        (WINDOW - 1, [f32::NEG_INFINITY, f32::INFINITY]),
    ] {
        samples[frame * 2] = left;
        samples[frame * 2 + 1] = right;
    }
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                slot: A,
                item_id: kithara_events::TrackId::allocate(),
                pcm: pcm_samples(1.0, &samples, false),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Crossfade(CrossfadeSettings {
                    duration: 0.0,
                    ..CrossfadeSettings::default()
                }),
            },
        ],
    );
    let activation = send(&mut ends, When::Next, vec![DeckPart::OutputMeter(true)]);
    let mut start = 0;
    for frames in [512, 512, 446] {
        render_stereo(&mut mixer, EPOCH, start, frames);
        start += frames;
    }
    let report = ends
        .deck
        .snapshot
        .read()
        .output_meter
        .expect("complete window");
    assert_eq!(report.activation, activation);
    assert_eq!(
        report.peaks,
        [1.5, 0.0],
        "finite peaks above full scale stay linear; no finite nonzero sample reads zero"
    );
}
