use firewheel::{
    dsp::{buffer::ConstSequentialBuffer, declick::DeclickValues},
    log::{RealtimeLoggerConfig, realtime_logger},
    mask::SilenceMask,
    node::{AudioNodeProcessor, NUM_SCRATCH_BUFFERS, ProcExtra, ProcessStatus},
};
use kithara_signal::FaderValue;
use num_traits::ToPrimitive;

use super::{filter::bits, *};
use crate::{
    bridge::{
        CrossfaderGain, CurveShape, DeckFxChange, DeckMixSettingsChange, DeckParameter, DeckPart,
        DeckProgram, FxTarget, ParameterKnot, RouteKnob,
    },
    rt::test_effects::{Heard, Scaled, TRANSITION as N, heard},
};

/// One deck pass: the main pair and each unit's send pair, with the silence
/// the deck reports for its send channels.
struct Pass {
    main: [Vec<f32>; 2],
    sends: Vec<[Vec<f32>; 2]>,
    silent: SilenceMask,
}

/// A deck with one doubling unit for each of `units`, its crossfader at half.
fn deck_with(units: &[&Heard]) -> (TestMixer, TestEnds) {
    let (mut mixer, mut ends) = mixer_with_shape(
        DeckMixerConfig::default(),
        units
            .iter()
            .map(|heard| Scaled::boxed(2.0, heard))
            .collect(),
        64,
        shape(),
    );
    send(
        &mut ends,
        When::Next,
        vec![DeckPart::Mix(DeckMixSettingsChange::Crossfader(
            CrossfaderGain::checked(0.5).expect("half crossfader"),
        ))],
    );
    render(&mut mixer, 0);
    (mixer, ends)
}

/// Render `frames` from `start` into send channels that hold stale frames.
fn pass(mixer: &mut TestMixer, start: usize, frames: usize) -> Pass {
    let units = mixer.mixer.deck.render.fx_units();
    let mut channels = vec![vec![f32::NAN; frames]; 2 * (units + 1)];
    let inputs: [&[f32]; 0] = [];
    let mut outputs: Vec<&mut [f32]> = channels.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buffers = ProcBuffers {
        inputs: &inputs,
        outputs: &mut outputs,
    };
    mixer.inbox.0.drain();
    render_realtime(mixer, SessionEpoch::new(0), start, frames, &mut buffers);
    let silent = mixer
        .mixer
        .seal_sends(buffers.outputs, SilenceMask::NONE_SILENT);
    let mut channels = channels.into_iter();
    let mut pair = || {
        [
            channels.next().expect("left"),
            channels.next().expect("right"),
        ]
    };
    Pass {
        main: pair(),
        sends: (0..units).map(|_| pair()).collect(),
        silent,
    }
}

/// Render `frames` from `start` in passes of at most `split` frames.
fn split_pass(mixer: &mut TestMixer, start: usize, frames: usize, split: usize) -> Pass {
    let mut whole = Pass {
        main: [Vec::new(), Vec::new()],
        sends: vec![[Vec::new(), Vec::new()]; mixer.mixer.deck.render.fx_units()],
        silent: SilenceMask::NONE_SILENT,
    };
    for offset in (0..frames).step_by(split) {
        let part = pass(mixer, start + offset, split.min(frames - offset));
        for (whole, part) in whole.main.iter_mut().zip(part.main) {
            whole.extend(part);
        }
        for (whole, part) in whole.sends.iter_mut().zip(part.sends) {
            for (whole, part) in whole.iter_mut().zip(part) {
                whole.extend(part);
            }
        }
    }
    whole
}

fn route(unit: usize, value: f32) -> DeckPart {
    DeckPart::Fx(DeckFxChange::Route {
        unit,
        value: RouteKnob::checked(value).expect("a route"),
    })
}

fn f32_of(value: usize) -> f32 {
    value.to_f32().expect("a small count")
}

/// Assert each frame of `send` carries `main` under `level(frame)`.
fn assert_sends(main: &[f32], send: &[f32], level: impl Fn(usize) -> f32) {
    for (frame, (main, send)) in main.iter().zip(send).enumerate() {
        let expected = main * level(frame);
        assert!(
            (send - expected).abs() <= 1e-6,
            "frame {frame}: the send carries {send} against {expected}"
        );
    }
}

#[kithara::test]
fn a_negative_route_sends_the_post_fader_output_and_leaves_the_main_pair_alone() {
    let (mut sending, mut sending_ends) = deck_with(&[&heard()]);
    let (mut closed, mut closed_ends) = deck_with(&[&heard()]);
    for (mixer, ends, value) in [
        (&mut sending, &mut sending_ends, -0.65),
        (&mut closed, &mut closed_ends, 0.0),
    ] {
        send(ends, When::Next, dc_start(&[A]));
        render(mixer, BLOCK);
        send(ends, at(2 * BLOCK), vec![route(0, value)]);
    }
    for block in 2..5 {
        let sent = pass(&mut sending, block * BLOCK, BLOCK);
        let quiet = pass(&mut closed, block * BLOCK, BLOCK);
        assert_eq!(
            sent.main.each_ref().map(|channel| bits(channel)),
            quiet.main.each_ref().map(|channel| bits(channel)),
            "block {block}: the main pair is the same at -0.65 and at 0.0"
        );
        assert!(
            sent.main[0].iter().all(|sample| *sample != 0.0),
            "block {block}: the deck sounds"
        );
        assert_eq!(sent.silent, SilenceMask::NONE_SILENT);
        assert_eq!(quiet.silent, SilenceMask(0b1100));
        assert!(
            quiet.sends[0].iter().flatten().all(|sample| *sample == 0.0),
            "block {block}: a closed send pair is cleared"
        );
        if block > 2 {
            for (main, send) in sent.main.iter().zip(&sent.sends[0]) {
                assert_eq!(
                    bits(send),
                    bits(&main.iter().map(|sample| sample * 0.65).collect::<Vec<_>>()),
                    "block {block}: the settled send is the post-fader output times 0.65"
                );
            }
        }
    }
}

#[kithara::test]
fn a_closed_fader_closes_the_send_input() {
    let (mut mixer, mut ends) = deck_with(&[&heard()]);
    send(&mut ends, When::Next, dc_start(&[A]));
    render(&mut mixer, BLOCK);
    send(
        &mut ends,
        at(2 * BLOCK),
        vec![
            route(0, -0.8),
            DeckPart::Mix(DeckMixSettingsChange::Volume(FaderValue::from(0.0))),
        ],
    );
    let mut last = pass(&mut mixer, 2 * BLOCK, BLOCK);
    assert!(
        last.sends[0][0].iter().any(|sample| *sample != 0.0),
        "the send opens while the fader closes"
    );
    for block in 3..64 {
        last = pass(&mut mixer, block * BLOCK, BLOCK);
        if last.main[0].iter().all(|sample| *sample == 0.0) {
            break;
        }
    }
    assert!(
        last.main.iter().flatten().all(|sample| *sample == 0.0),
        "the fader closes the main pair"
    );
    assert!(
        last.sends[0].iter().flatten().all(|sample| *sample == 0.0),
        "with the fader closed the deck sends nothing"
    );
}

/// The reference manual send level of each of `frames`: linear from the
/// level last carried, reaching each target `N` frames after it is set.
fn manual_levels(targets: &[(usize, f32)], frames: usize) -> Vec<f32> {
    let (mut from, mut to, mut step) = (0.0, 0.0, N);
    (0..frames)
        .map(|frame| {
            if let Some(&(_, target)) = targets.iter().find(|(at, _)| *at == frame) {
                from = ramp(from, to, step);
                to = target;
                step = 0;
            }
            step += 1;
            ramp(from, to, step)
        })
        .collect()
}

fn ramp(from: f32, to: f32, step: usize) -> f32 {
    if step >= N {
        to
    } else {
        from + (to - from) * (f32_of(step) / f32_of(N))
    }
}

#[kithara::test]
#[case(BLOCK)]
#[case(64)]
#[case(37)]
fn a_manual_send_level_moves_linearly_and_reverses_from_where_it_is(#[case] split: usize) {
    const TARGET: usize = 2 * BLOCK;
    const REVERSE: usize = TARGET + 100;
    let (mut mixer, mut ends) = deck_with(&[&heard()]);
    send(&mut ends, When::Next, dc_start(&[A]));
    render(&mut mixer, BLOCK);
    send(&mut ends, at(TARGET), vec![route(0, -0.8)]);
    send(&mut ends, at(REVERSE), vec![route(0, -0.3)]);
    let rendered = split_pass(&mut mixer, TARGET, 2 * BLOCK, split);
    let levels = manual_levels(&[(0, 0.8), (REVERSE - TARGET, 0.3)], 2 * BLOCK);
    assert!(
        levels[REVERSE - TARGET - 1] > 0.3,
        "the reversal starts above its target"
    );
    for (main, send) in rendered.main.iter().zip(&rendered.sends[0]) {
        assert_sends(main, send, |frame| levels[frame]);
    }
    let settled = REVERSE - TARGET + N - 1;
    assert_eq!(
        rendered.sends[0][0][settled],
        rendered.main[0][settled] * 0.3,
        "the level reaches 0.3 exactly N frames after the reversal"
    );
}

#[kithara::test]
fn a_send_level_is_the_same_in_any_block_partition() {
    let render = |split: usize| {
        let (mut mixer, mut ends) = deck_with(&[&heard()]);
        send(&mut ends, When::Next, dc_start(&[A]));
        render(&mut mixer, BLOCK);
        send(&mut ends, at(2 * BLOCK + 3), vec![route(0, -0.8)]);
        send(&mut ends, at(2 * BLOCK + 150), vec![route(0, 0.4)]);
        split_pass(&mut mixer, 2 * BLOCK, 2 * BLOCK, split)
    };
    let whole = render(BLOCK);
    assert!(
        whole.sends[0][0].iter().any(|sample| *sample != 0.0),
        "the deck sends"
    );
    for split in [1, 37, 64, 221] {
        let parted = render(split);
        assert_eq!(
            whole.sends[0].each_ref().map(|channel| bits(channel)),
            parted.sends[0].each_ref().map(|channel| bits(channel)),
            "passes of {split} frames"
        );
    }
}

const ROUTE: DeckParameter = DeckParameter::Fx {
    unit: 0,
    target: FxTarget::Route,
};

#[kithara::test]
#[case(BLOCK)]
#[case(37)]
fn a_programmed_route_sends_its_negated_value_each_frame(#[case] split: usize) {
    const START: usize = 2 * BLOCK;
    const SPAN: usize = 300;
    let (mut mixer, mut ends) = deck_with(&[&heard()]);
    send(&mut ends, When::Next, dc_start(&[A]));
    render(&mut mixer, BLOCK);
    let snapshot = ends.deck.snapshot.read().clone();
    let knot = |at: usize, value: f64, shape| {
        ParameterKnot::new(frame_at(at), value, shape).expect("a route knot")
    };
    send(
        &mut ends,
        at(START),
        vec![DeckPart::Program {
            epoch: snapshot.epoch.expect("live axis"),
            authority: snapshot
                .parameter(ROUTE)
                .and_then(|field| field.authority()),
            program: DeckProgram::new(
                ROUTE,
                vec![
                    knot(START, -0.6, CurveShape::LINEAR),
                    knot(START + SPAN, 0.0, CurveShape::HOLD),
                ],
            )
            .expect("a send program"),
        }],
    );
    let rendered = split_pass(&mut mixer, START, BLOCK, split);
    for (main, send) in rendered.main.iter().zip(&rendered.sends[0]) {
        for (frame, (main, send)) in main.iter().zip(send).enumerate() {
            let value = -0.6 + 0.6 * f32_of(frame.min(SPAN)) / f32_of(SPAN);
            let expected = main * (-value).max(0.0);
            assert!(
                (send - expected).abs() <= 1e-5,
                "frame {frame}: the programmed send carries {send} against {expected}"
            );
        }
    }
}

#[kithara::test]
#[case(-0.5, 0.5)]
#[case(0.5, -0.5)]
fn a_side_change_moves_both_sides_from_the_target_frame(#[case] from: f32, #[case] to: f32) {
    const TARGET: usize = 3 * BLOCK;
    let heard = heard();
    let (mut mixer, mut ends) = deck_with(&[&heard]);
    send(&mut ends, When::Next, dc_start(&[A]));
    render(&mut mixer, BLOCK);
    send(&mut ends, at(2 * BLOCK), vec![route(0, from)]);
    render(&mut mixer, 2 * BLOCK);
    let before = heard.lock().len();
    send(&mut ends, at(TARGET), vec![route(0, to)]);
    let rendered = pass(&mut mixer, TARGET, BLOCK);
    let send_from = (-from).max(0.0);
    let send_to = (-to).max(0.0);
    for (main, send) in rendered.main.iter().zip(&rendered.sends[0]) {
        assert_sends(main, send, |frame| ramp(send_from, send_to, frame + 1));
    }
    let gate = |frame: usize| {
        let open = ramp(0.0, 1.0, frame + 1);
        if to > 0.0 { open } else { 1.0 - open }
    };
    let heard = heard.lock().clone();
    let input = if to > 0.0 {
        heard[before + N]
    } else {
        heard[before - 1]
    };
    for frame in 0..N {
        let actual = heard[before + frame];
        assert!(
            (actual - input * gate(frame)).abs() <= 1e-5,
            "frame {frame}: the INSERT hears {actual} against {}",
            input * gate(frame)
        );
    }
}

#[kithara::test]
fn an_idle_deck_carries_its_send_transition_across_silent_blocks() {
    let (mut mixer, mut ends) = deck_with(&[&heard()]);
    send(&mut ends, at(BLOCK), vec![route(0, -0.8)]);
    for block in 1..3 {
        let idle = pass(&mut mixer, block * BLOCK, BLOCK);
        assert_eq!(idle.silent, SilenceMask(0b1100), "block {block}");
    }
    send(&mut ends, at(3 * BLOCK), dc_start(&[A]));
    let sounding = pass(&mut mixer, 3 * BLOCK, BLOCK);
    for (main, send) in sounding.main.iter().zip(&sounding.sends[0]) {
        assert_eq!(
            bits(send),
            bits(&main.iter().map(|sample| sample * 0.8).collect::<Vec<_>>()),
            "the send settled while the deck was silent"
        );
    }
}

#[kithara::test]
fn each_unit_sends_on_its_own_pair() {
    let (mut mixer, mut ends) = deck_with(&[&heard(), &heard()]);
    send(&mut ends, When::Next, dc_start(&[A]));
    render(&mut mixer, BLOCK);
    send(&mut ends, at(2 * BLOCK), vec![route(1, -0.5)]);
    pass(&mut mixer, 2 * BLOCK, BLOCK);
    let rendered = pass(&mut mixer, 3 * BLOCK, BLOCK);
    assert_eq!(rendered.silent, SilenceMask(0b1100));
    assert!(
        rendered.sends[0]
            .iter()
            .flatten()
            .all(|sample| *sample == 0.0),
        "unit 0 sends nothing"
    );
    for (main, send) in rendered.main.iter().zip(&rendered.sends[1]) {
        assert_eq!(
            bits(send),
            bits(&main.iter().map(|sample| sample * 0.5).collect::<Vec<_>>())
        );
    }
}

#[kithara::test]
fn a_short_send_output_is_rejected_without_writing_past_it() {
    let (mut mixer, mut ends) = deck_with(&[&heard()]);
    send(&mut ends, When::Next, dc_start(&[A]));
    render(&mut mixer, BLOCK);
    send(&mut ends, at(2 * BLOCK), vec![route(0, -0.65)]);
    let mut sending = false;
    for block in 2..5 {
        let sent = pass(&mut mixer, block * BLOCK, BLOCK);
        sending = sent.main[0].iter().any(|sample| *sample != 0.0)
            && sent.sends[0].iter().flatten().any(|sample| *sample != 0.0);
    }
    assert!(sending, "the deck is sending when the short buffer arrives");

    let start = 5 * BLOCK;
    let frames = 64;
    mixer.inbox.0.drain();
    let TestMixer {
        mixer: mut deck,
        inbox,
    } = mixer;
    let mut info = proc_info();
    info.frames = frames;
    info.clock_samples = InstantSamples(i64::try_from(start).expect("start frame"));
    let (logger, _logger) = realtime_logger(RealtimeLoggerConfig::default());
    let mut store = ProcStore::with_capacity(4);
    super::super::super::install_render_context(&mut store, 65).expect("context slot");
    super::super::super::publish_render_context(
        &mut store,
        OutputContext::new(
            frame_at(start)..frame_at(start + frames),
            info.sample_rate,
            SessionEpoch::new(0),
            None,
        )
        .expect("output range"),
        &[],
    )
    .expect("published context");
    assert!(store.insert(inbox).is_ok(), "session inbox fits the store");
    let mut extra = ProcExtra {
        logger,
        store,
        scratch_buffers: ConstSequentialBuffer::<f32, NUM_SCRATCH_BUFFERS>::new(frames),
        declick_values: DeclickValues::new(NonZeroU32::new(16).expect("declick")),
    };
    let mut main_left = vec![0.0; frames];
    let mut main_right = vec![0.0; frames];
    let mut send_left = vec![0.0; frames];
    let mut send_right = vec![1.0; 8];
    let inputs: [&[f32]; 0] = [];
    let mut outputs = [
        main_left.as_mut_slice(),
        main_right.as_mut_slice(),
        send_left.as_mut_slice(),
        send_right.as_mut_slice(),
    ];
    let buffers = ProcBuffers {
        inputs: &inputs,
        outputs: &mut outputs,
    };
    let status = AudioNodeProcessor::process(&mut deck, &info, buffers, &mut extra);
    assert!(
        matches!(status, ProcessStatus::ClearAllOutputs),
        "a short send channel is rejected, got {status:?}"
    );
    assert_eq!(send_right.len(), 8);
}
