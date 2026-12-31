use kithara_dsp::param::SmoothedParam;
use kithara_signal::FaderValue;

use super::{
    A, BLOCK, DeckMixerConfig, GainDb, Outcome, Rejection, Seq, SmootherConfig, TestEnds,
    TestMixer, ToPrimitive, assert_applied_at, at, eq_layout, frame_at, kithara, mixer_with_config,
    outcome_of, receipts, render_frames, send, shape, start_dc,
};
use crate::bridge::{
    CrossfaderGain, CurveShape, DeckEqChange, DeckMixSettings, DeckMixSettingsChange,
    DeckParameter, DeckPart, DeckProgram, DeckRefusal, LayoutRevision, ParameterKnot,
    ProgramVerdict, Returned, Trim,
};

fn ramp(initial: f32, target: f32) -> SmoothedParam {
    let mut gain = SmoothedParam::new(
        initial,
        crate::consts::GAIN_SPAN,
        SmootherConfig::default(),
        shape().sample_rate,
    );
    gain.set_value(target);
    gain
}

pub(super) fn playing(mix: DeckMixSettings) -> (TestMixer, TestEnds) {
    let config = DeckMixerConfig::builder().eq_bands(0).mix(mix).build();
    let (mut mixer, mut ends) = mixer_with_config(config, 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    (mixer, ends)
}

pub(super) fn program(
    parameter: DeckParameter,
    start: usize,
    end: usize,
    left: f64,
    right: f64,
) -> DeckProgram {
    DeckProgram::new(
        parameter,
        vec![
            ParameterKnot::new(frame_at(start), left, CurveShape::LINEAR).expect("left"),
            ParameterKnot::new(frame_at(end), right, CurveShape::HOLD).expect("right"),
        ],
    )
    .expect("native program")
}

fn schedule(
    ends: &mut TestEnds,
    parameter: DeckParameter,
    start: usize,
    duration: usize,
    from: f64,
    to: f64,
) -> Seq {
    let command = part(ends, program(parameter, start, start + duration, from, to));
    send(ends, at(start), vec![command])
}

pub(super) fn part(ends: &mut TestEnds, program: DeckProgram) -> DeckPart {
    let snapshot = ends.deck.snapshot.read();
    DeckPart::Program {
        epoch: snapshot.epoch.expect("live axis"),
        authority: snapshot
            .parameter(program.parameter())
            .and_then(|field| field.authority()),
        program,
    }
}

#[kithara::test]
fn every_channel_snapshot_reports_the_value_and_owner_of_its_audio_frame() {
    let (mut mixer, mut ends) = playing(DeckMixSettings::default());
    let targets = [
        DeckParameter::Trim,
        DeckParameter::Volume,
        DeckParameter::Crossfader,
        DeckParameter::Filter,
    ];
    let commands = targets
        .into_iter()
        .map(|target| {
            let (left, right) = if target == DeckParameter::Filter {
                (0.0, 0.0)
            } else {
                (1.0, 0.5)
            };
            part(&mut ends, program(target, BLOCK, BLOCK + 16, left, right))
        })
        .collect();
    let seq = send(&mut ends, at(BLOCK), commands);
    for frame in 0..=16_u32 {
        let value = 1.0 - 0.5 * f64::from(frame) / 16.0;
        let native = value.to_f32().expect("native value");
        let pcm = render_frames(
            &mut mixer,
            BLOCK + usize::try_from(frame).expect("frame"),
            1,
        );
        assert_eq!(pcm, [native * ((native * native) * native)]);
        let snapshot = ends.deck.snapshot.read();
        assert_eq!(
            snapshot.at,
            frame_at(BLOCK + usize::try_from(frame).expect("frame") + 1)
        );
        for target in targets {
            let field = snapshot.parameter(target).expect("prepared parameter");
            assert_eq!(
                field.value(),
                Some(if target == DeckParameter::Filter {
                    0.0
                } else {
                    f64::from(native)
                })
            );
            assert_eq!(field.program(), Some(seq));
            assert_eq!(field.authority(), None);
        }
    }
    let returned = receipts(&mut ends);
    assert_applied_at(outcome_of(&returned, seq), BLOCK);
    assert_eq!(
        returned[0]
            .2
            .iter()
            .filter(|part| matches!(part, DeckPart::Returned(Returned::Program(_))))
            .count(),
        targets.len()
    );
}

#[kithara::test]
fn layout_revisions_leave_other_program_scopes_running_and_refuse_stale_batches() {
    let (mut mixer, mut ends) =
        mixer_with_config(DeckMixerConfig::builder().eq_bands(1).build(), 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    let layout = ends.deck.snapshot.read().eq.layout().expect("EQ layout");
    let eq = part(
        &mut ends,
        program(
            DeckParameter::EqBand { layout, band: 0 },
            BLOCK,
            BLOCK + 64,
            0.0,
            -12.0,
        ),
    );
    let eq_seq = send(&mut ends, at(BLOCK), vec![eq]);
    let cross_seq = schedule(&mut ends, DeckParameter::Crossfader, BLOCK, 64, 1.0, 0.5);
    let stale = part(
        &mut ends,
        program(
            DeckParameter::EqBand { layout, band: 0 },
            BLOCK + 20,
            BLOCK + 24,
            -24.0,
            -24.0,
        ),
    );
    let volume = part(
        &mut ends,
        program(DeckParameter::Volume, BLOCK + 20, BLOCK + 24, 0.25, 0.25),
    );
    let rejected = send(&mut ends, at(BLOCK + 20), vec![volume, stale]);
    let replaced = send(
        &mut ends,
        at(BLOCK + 8),
        vec![DeckPart::Eq(DeckEqChange::Layout(eq_layout(&[
            GainDb::DEFAULT,
        ])))],
    );
    render_frames(&mut mixer, BLOCK, 21);
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, eq_seq), BLOCK);
    assert_applied_at(outcome_of(&replies, replaced), BLOCK + 8);
    assert!(matches!(
        outcome_of(&replies, rejected),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::ParameterOutdated {
            parameter: DeckParameter::EqBand { band: 0, .. }
        }))
    ));
    let snapshot = ends.deck.snapshot.read();
    assert_ne!(snapshot.eq.layout(), Some(layout));
    assert_eq!(snapshot.eq.program(0), None);
    let cross = snapshot
        .parameter(DeckParameter::Crossfader)
        .expect("crossfader");
    assert_eq!(cross.program(), Some(cross_seq));
    assert_eq!(cross.value(), Some(1.0 - 0.5 * 20.0 / 64.0));
    let volume = snapshot.parameter(DeckParameter::Volume).expect("volume");
    assert_eq!(volume.value(), Some(1.0));
    assert_eq!(volume.program(), None);
    let new_layout: LayoutRevision = snapshot.eq.layout().expect("new layout");
    let bad = part(
        &mut ends,
        program(
            DeckParameter::EqBand {
                band: 99,
                layout: new_layout,
            },
            BLOCK + 21,
            BLOCK + 25,
            -12.0,
            0.0,
        ),
    );
    let trim = part(
        &mut ends,
        program(DeckParameter::Trim, BLOCK + 21, BLOCK + 25, 0.25, 0.25),
    );
    let unknown = send(&mut ends, at(BLOCK + 21), vec![trim, bad]);
    render_frames(&mut mixer, BLOCK + 21, 1);
    let replies = receipts(&mut ends);
    assert!(matches!(
        outcome_of(&replies, unknown),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::ParameterUnavailable {
            parameter: DeckParameter::EqBand { band: 99, .. }
        }))
    ));
    let snapshot = ends.deck.snapshot.read();
    assert_eq!(
        snapshot
            .parameter(DeckParameter::Trim)
            .expect("trim")
            .value(),
        Some(1.0)
    );
    assert_eq!(
        snapshot
            .parameter(DeckParameter::Crossfader)
            .expect("crossfader")
            .program(),
        Some(cross_seq)
    );
}

#[kithara::test]
#[case::volume(DeckParameter::Volume)]
#[case::crossfader(DeckParameter::Crossfader)]
fn output_factor_ownership_is_continuous_from_manual_to_program_held_and_back(
    #[case] parameter: DeckParameter,
) {
    let half_volume = FaderValue::checked(0.5).expect("half volume");
    let half_cross = CrossfaderGain::checked(0.5).expect("half crossfader");
    let mix = DeckMixSettings::builder()
        .volume(half_volume)
        .crossfader(half_cross)
        .build();
    let (mut mixer, mut ends) = playing(mix);
    let gain = mix.output_gain();
    let seq = schedule(&mut ends, parameter, BLOCK, 8, 0.5, 0.5);
    let before = render_frames(&mut mixer, BLOCK, 10);
    assert!(
        before.iter().all(|value| value.to_bits() == gain.to_bits()),
        "entry and Held apply the factor exactly once"
    );
    assert_eq!(
        ends.deck
            .snapshot
            .read()
            .parameter(parameter)
            .expect("held parameter")
            .program(),
        Some(seq)
    );
    let change = if parameter == DeckParameter::Volume {
        DeckMixSettingsChange::Volume(FaderValue::checked(0.25).expect("manual volume"))
    } else {
        DeckMixSettingsChange::Crossfader(CrossfaderGain::checked(0.25).expect("manual crossfader"))
    };
    let mut target = mix;
    kithara_config::LiveConfig::apply_change(&mut target, change);
    let mut reference = ramp(gain, target.output_gain());
    let first = reference.next_smoothed();
    send(&mut ends, at(BLOCK + 10), vec![DeckPart::Mix(change)]);
    let after = render_frames(&mut mixer, BLOCK + 10, 1);
    assert_eq!(
        after[0].to_bits(),
        first.to_bits(),
        "manual starts from the applied combined gain"
    );
    let program_step = before
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .fold(0.0_f32, f32::max);
    let main_step = (first - gain).abs();
    assert!(
        (after[0] - before[9]).abs() <= program_step.max(main_step),
        "ownership transfer introduces no additional gain step"
    );
    assert_eq!(
        ends.deck
            .snapshot
            .read()
            .parameter(parameter)
            .expect("manual parameter")
            .program(),
        None
    );
}

#[kithara::test]
#[case::ordinary(0.5_f32)]
#[case::tiny(1.0e-20_f32)]
fn output_program_entry_snaps_overlapping_manual_ramps_to_remainder_targets(#[case] first: f32) {
    let (mut mixer, mut ends) = playing(DeckMixSettings::default());
    send(
        &mut ends,
        at(BLOCK),
        vec![
            DeckPart::Mix(DeckMixSettingsChange::Volume(
                FaderValue::checked(first).expect("volume"),
            )),
            DeckPart::Mix(DeckMixSettingsChange::Crossfader(
                CrossfaderGain::checked(0.5).expect("crossfader"),
            )),
        ],
    );
    let manual = render_frames(&mut mixer, BLOCK, 8);
    assert!(
        manual.last().is_some_and(|gain| *gain > 0.25),
        "both manual ramps are still in flight"
    );
    let command = part(
        &mut ends,
        program(
            DeckParameter::Volume,
            BLOCK + 8,
            BLOCK + 24,
            f64::from(first),
            f64::from(first),
        ),
    );
    send(&mut ends, at(BLOCK + 8), vec![command]);
    let entered = render_frames(&mut mixer, BLOCK + 8, 1);
    let expected = 0.5 * (first * first);
    assert_eq!(
        entered[0].to_bits(),
        expected.to_bits(),
        "entry applies the declared factor and the remaining manual target"
    );
    assert!(entered[0].is_finite());
}

#[kithara::test]
fn held_output_factor_stays_outside_later_manual_remainder_ramps() {
    let mix = DeckMixSettings::builder()
        .crossfader(CrossfaderGain::checked(0.8).expect("manual crossfader"))
        .build();
    let (mut mixer, mut ends) = playing(mix);
    let held = f64::from(0.7_f32);
    let seq = schedule(&mut ends, DeckParameter::Volume, BLOCK, 2, held, held);
    render_frames(&mut mixer, BLOCK, 4);
    assert_eq!(
        ends.deck
            .snapshot
            .read()
            .parameter(DeckParameter::Volume)
            .expect("volume")
            .program(),
        Some(seq)
    );
    send(
        &mut ends,
        at(BLOCK + 4),
        vec![DeckPart::Mix(DeckMixSettingsChange::Crossfader(
            CrossfaderGain::checked(0.3).expect("new manual crossfader"),
        ))],
    );
    let mut remainder = ramp(0.8, 0.3);
    let expected = [(); 16].map(|()| remainder.next_smoothed() * (0.7_f32 * 0.7));
    let actual = render_frames(&mut mixer, BLOCK + 4, 16);
    assert_eq!(
        actual.into_iter().map(f32::to_bits).collect::<Vec<_>>(),
        expected.map(f32::to_bits)
    );
}

#[kithara::test]
fn slot_output_automation_renders_curves_inside_the_checked_block() {
    use crate::bridge::SlotGainProgram;
    let (mut mixer, mut ends) = playing(DeckMixSettings::default());
    let level = render_frames(&mut mixer, BLOCK, 8);
    assert!(
        level
            .iter()
            .all(|sample| sample.to_bits() == level[0].to_bits())
    );
    let cubic = CurveShape::cubic(0.2, 0.6).expect("ordered handles");
    let knots = [
        (BLOCK + 16, 1.0, CurveShape::LINEAR),
        (BLOCK + 16 + 37, 0.25, cubic),
        (BLOCK + 16 + 98, 0.75, CurveShape::HOLD),
    ];
    let program = SlotGainProgram::new(
        knots
            .iter()
            .map(|&(frame, value, shape)| {
                ParameterKnot::new(frame_at(frame), value, shape).expect("slot gain knot")
            })
            .collect(),
    )
    .expect("curved slot gain program");
    let observed = ends.deck.snapshot.read().slots[0];
    send(
        &mut ends,
        at(BLOCK + 8),
        vec![DeckPart::GainProgram {
            slot: A,
            binding: observed.binding.expect("bound slot"),
            authority: observed.output.authority(),
            program,
        }],
    );
    let mut actual = render_frames(&mut mixer, BLOCK + 8, 61);
    actual.extend(render_frames(&mut mixer, BLOCK + 8 + 61, 72));
    let gains: Vec<f64> = (BLOCK + 8..BLOCK + 8 + 133)
        .map(|frame| {
            let Some(segment) = knots
                .windows(2)
                .find(|pair| (pair[0].0..pair[1].0).contains(&frame))
            else {
                return if frame < knots[0].0 { 1.0 } else { 0.75 };
            };
            let [(left, from, shape), (right, to, _)] = [segment[0], segment[1]];
            let mut position = [(frame - left).to_f64().expect("offset")
                / (right - left).to_f64().expect("duration")];
            shape.process(&mut position, [from, to]);
            position[0]
        })
        .collect();
    let mut narrowed = vec![0.0_f32; gains.len()];
    kithara_dsp::narrow_f64(&gains, &mut narrowed);
    let expected: Vec<u32> = narrowed
        .iter()
        .map(|gain| (level[0] * gain).to_bits())
        .collect();
    assert_eq!(
        actual
            .iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        expected
    );
}

fn render_bits(mixer: &mut TestMixer, start: usize, blocks: &[usize]) -> Vec<u32> {
    let mut pcm = Vec::new();
    for &frames in blocks {
        pcm.extend(
            render_frames(mixer, start + pcm.len(), frames)
                .into_iter()
                .map(f32::to_bits),
        );
    }
    pcm
}

fn channel_value(parameter: DeckParameter, gain: f32) -> f32 {
    if parameter == DeckParameter::Volume {
        gain.sqrt()
    } else {
        gain
    }
}

fn channel_gain(parameter: DeckParameter, native: f32) -> f32 {
    if parameter == DeckParameter::Volume {
        native * native
    } else {
        native
    }
}

fn channel_mix(parameter: DeckParameter, value: f32) -> DeckPart {
    DeckPart::Mix(match parameter {
        DeckParameter::Volume => {
            DeckMixSettingsChange::Volume(FaderValue::checked(value).expect("manual volume"))
        }
        DeckParameter::Trim => DeckMixSettingsChange::Trim(Trim::checked(value).expect("trim")),
        DeckParameter::Crossfader => {
            DeckMixSettingsChange::Crossfader(CrossfaderGain::checked(value).expect("crossfader"))
        }
        _ => unreachable!("channel test parameter"),
    })
}

#[kithara::test]
#[case::volume(DeckParameter::Volume)]
#[case::trim(DeckParameter::Trim)]
#[case::crossfader(DeckParameter::Crossfader)]
fn manual_channel_takeover_uses_the_cubic_interior_or_exact_knot(#[case] parameter: DeckParameter) {
    for offset in [0, 2, 8] {
        let (mut mixer, mut ends) = playing(DeckMixSettings::default());
        let cubic = CurveShape::cubic(0.0, 1.0).expect("S shape");
        let program = DeckProgram::new(
            parameter,
            vec![
                ParameterKnot::new(frame_at(BLOCK), 0.75, cubic).expect("left"),
                ParameterKnot::new(frame_at(BLOCK + 8), 0.5, cubic).expect("knot"),
                ParameterKnot::new(frame_at(BLOCK + 16), 0.25, CurveShape::HOLD).expect("end"),
            ],
        )
        .expect("knotted channel program");
        let command = part(&mut ends, program);
        let seq = send(&mut ends, at(BLOCK), vec![command]);
        let before = (offset > 0).then(|| render_frames(&mut mixer, BLOCK, offset));
        let takeover = BLOCK + offset;
        let owner = send(&mut ends, at(takeover), vec![channel_mix(parameter, 0.875)]);
        let mut after = render_frames(&mut mixer, takeover, 1);
        let first = ends
            .deck
            .snapshot
            .read()
            .parameter(parameter)
            .expect("channel");
        let applied = channel_value(parameter, after[0]);
        assert_eq!(first.value(), Some(f64::from(applied)));
        assert_ne!(first.value(), Some(0.875));
        after.extend(render_frames(&mut mixer, takeover + 1, 19));
        let native = match offset {
            0 => 0.75,
            2 => 0.710_937_5,
            _ => 0.5,
        };
        let origin = channel_gain(parameter, native);
        let smoother = |initial| ramp(initial, channel_gain(parameter, 0.875));
        let mut reference = smoother(origin);
        if let Some(before) = before {
            assert_ne!(
                after[0],
                smoother(channel_gain(parameter, 0.75)).next_smoothed()
            );
            assert_ne!(after[0], smoother(before[offset - 1]).next_smoothed());
        } else {
            assert_ne!(after[0], smoother(1.0).next_smoothed());
        }
        assert_ne!(after[0], origin);
        for sample in after {
            assert_eq!(sample.to_bits(), reference.next_smoothed().to_bits());
        }
        let replies = receipts(&mut ends);
        assert_applied_at(outcome_of(&replies, seq), BLOCK);
        assert_applied_at(outcome_of(&replies, owner), takeover);
        assert!(replies.iter().any(|(answered, _, parts)| {
            *answered == seq
                && matches!(parts.as_slice(), [DeckPart::Returned(Returned::Program(program))]
                    if program.verdict() == ProgramVerdict::Superseded)
        }));
        let snapshot = ends.deck.snapshot.read();
        let field = snapshot.parameter(parameter).expect("channel");
        assert_eq!((field.program(), field.authority()), (None, Some(owner)));
    }
}

#[kithara::test]
fn an_older_manual_batch_cannot_overwrite_a_newer_takeover() {
    let (mut mixer, mut ends) = mixer_with_config(DeckMixerConfig::default(), 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    let volume = DeckParameter::Volume;
    let trim = DeckParameter::Trim;
    schedule(&mut ends, volume, BLOCK, 64, 1.0, 0.5);
    let stale = send(
        &mut ends,
        at(BLOCK + 20),
        vec![channel_mix(trim, 0.5), channel_mix(volume, 0.25)],
    );
    let owner = send(&mut ends, at(BLOCK + 8), vec![channel_mix(volume, 0.75)]);
    render_frames(&mut mixer, BLOCK, 21);
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, owner), BLOCK + 8);
    assert!(matches!(
        outcome_of(&replies, stale),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::ParameterOutdated {
            parameter: DeckParameter::Volume
        }))
    ));
    let snapshot = ends.deck.snapshot.read();
    let volume = snapshot.parameter(volume).expect("fader");
    assert_eq!((volume.authority(), volume.program()), (Some(owner), None));
    let trim = snapshot.parameter(trim).expect("trim");
    assert_eq!((trim.value(), trim.authority()), (Some(1.0), None));
}

fn check_crossfader(ends: &mut TestEnds, held: Seq, owner: Seq) {
    let snapshot = ends.deck.snapshot.read();
    let volume = snapshot.parameter(DeckParameter::Volume).expect("volume");
    let cross = snapshot
        .parameter(DeckParameter::Crossfader)
        .expect("crossfader");
    assert_eq!(volume.program(), Some(held));
    assert_eq!((cross.program(), cross.authority()), (None, Some(owner)));
}

fn mute_with_held_volume(
    muted: bool,
    level: f64,
    crossfader: f32,
) -> (TestMixer, TestEnds, Seq, usize) {
    let mix = DeckMixSettings::builder()
        .muted(!muted)
        .crossfader(CrossfaderGain::checked(crossfader).expect("crossfader"))
        .build();
    let (mut mixer, mut ends) = playing(mix);
    let held = schedule(&mut ends, DeckParameter::Volume, BLOCK, 2, level, level);
    render_frames(&mut mixer, BLOCK, 4);
    let start = BLOCK + 4;
    send(
        &mut ends,
        at(start),
        vec![DeckPart::Mix(DeckMixSettingsChange::Muted(muted))],
    );
    (mixer, ends, held, start)
}

#[kithara::test]
#[case::mute(true)]
#[case::unmute(false)]
fn same_frame_crossfader_takeover_preserves_mute_with_held_volume(#[case] muted: bool) {
    let (mut mixer, mut ends, held, start) = mute_with_held_volume(muted, 0.5, 0.5);
    let mut mute = ramp(if muted { 1.0 } else { 0.0 }, if muted { 0.0 } else { 1.0 });
    for sample in render_frames(&mut mixer, start, 8) {
        assert_eq!(sample, mute.next_smoothed() * 0.125);
    }
    let at_write = start + 8;
    let parameter = DeckParameter::Crossfader;
    schedule(&mut ends, parameter, at_write, 32, 0.5, 0.0);
    let owner = send(&mut ends, at(at_write), vec![channel_mix(parameter, 1.0)]);
    let mut manual = ramp(0.5, 1.0);
    for sample in render_frames(&mut mixer, at_write, 8) {
        let expected = mute.next_smoothed() * 0.25 * manual.next_smoothed();
        assert_eq!(sample.to_bits(), expected.to_bits());
    }
    check_crossfader(&mut ends, held, owner);
}

#[kithara::test]
#[case::volume_first(true)]
#[case::crossfader_first(false)]
fn releasing_held_volume_preserves_unmute_in_either_order(#[case] volume_first: bool) {
    let (mut mixer, mut ends, _, start) = mute_with_held_volume(false, 1.0, 0.5);
    let before = render_frames(&mut mixer, start, 8);
    let takeover = start + 8;
    let seq = schedule(&mut ends, DeckParameter::Crossfader, takeover, 32, 0.5, 0.5);
    let mut manual = vec![
        channel_mix(DeckParameter::Volume, 1.0),
        channel_mix(DeckParameter::Crossfader, 0.5),
    ];
    if !volume_first {
        manual.reverse();
    }
    let owner = send(&mut ends, at(takeover), manual);
    let after = render_frames(&mut mixer, takeover, 8);
    let mut mute = ramp(0.0, 1.0);
    for sample in before.into_iter().chain(after) {
        assert_eq!(sample.to_bits(), (mute.next_smoothed() * 0.5).to_bits());
    }
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, seq), takeover);
    assert_applied_at(outcome_of(&replies, owner), takeover);
}

#[kithara::test]
#[case::mute(true)]
#[case::unmute(false)]
fn crossfader_takeover_keeps_an_early_settled_mute_gain(#[case] muted: bool) {
    let low = 1.0_f32 / 128.0;
    let (mut mixer, mut ends, held, start) = mute_with_held_volume(muted, 1.0, low);
    let first = render_frames(&mut mixer, start, 1)[0];
    assert!(first > 0.0 && first < low);
    let settled = if muted { 0.0 } else { low };
    assert_eq!(render_frames(&mut mixer, start + 1, 1), [settled]);
    let takeover = start + 2;
    let parameter = DeckParameter::Crossfader;
    schedule(&mut ends, parameter, takeover, 32, f64::from(low), 0.0);
    let owner = send(&mut ends, at(takeover), vec![channel_mix(parameter, 1.0)]);
    let mut manual = ramp(low, 1.0);
    for sample in render_frames(&mut mixer, takeover, BLOCK) {
        let expected = if muted { 0.0 } else { manual.next_smoothed() };
        assert_eq!(sample.to_bits(), expected.to_bits());
    }
    check_crossfader(&mut ends, held, owner);
}

#[kithara::test]
fn unchanged_crossfader_takeover_keeps_the_settled_manual_volume() {
    let low = 1.0_f32 / 128.0;
    let mix = DeckMixSettings::builder()
        .muted(true)
        .crossfader(CrossfaderGain::checked(low).expect("crossfader"))
        .build();
    let (mut mixer, mut ends) = playing(mix);
    send(
        &mut ends,
        at(BLOCK),
        vec![DeckPart::Mix(DeckMixSettingsChange::Muted(false))],
    );
    let first = render_frames(&mut mixer, BLOCK, 1)[0];
    assert!(first > 0.0 && first < low);
    assert_eq!(render_frames(&mut mixer, BLOCK + 1, 1), [low]);
    let takeover = BLOCK + 2;
    let parameter = DeckParameter::Crossfader;
    let value = f64::from(low);
    let seq = schedule(&mut ends, parameter, takeover, 32, value, value);
    let owner = send(&mut ends, at(takeover), vec![channel_mix(parameter, low)]);
    assert_eq!(render_frames(&mut mixer, takeover, 8), [low; 8]);
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, seq), takeover);
    assert_applied_at(outcome_of(&replies, owner), takeover);
}

#[kithara::test]
fn unmuting_behind_a_closed_crossfader_preserves_the_volume_ramp() {
    let mix = DeckMixSettings::builder()
        .muted(true)
        .volume(FaderValue::MIN)
        .crossfader(CrossfaderGain::MIN)
        .build();
    let (mut mixer, mut ends) = playing(mix);
    send(
        &mut ends,
        at(BLOCK),
        vec![
            DeckPart::Mix(DeckMixSettingsChange::Muted(false)),
            channel_mix(DeckParameter::Volume, 1.0),
        ],
    );
    assert_eq!(render_frames(&mut mixer, BLOCK, 1), [0.0]);
    let takeover = BLOCK + 1;
    let parameter = DeckParameter::Crossfader;
    schedule(&mut ends, parameter, takeover, 32, 1.0, 1.0);
    send(&mut ends, at(takeover), vec![channel_mix(parameter, 1.0)]);
    let mut volume = ramp(0.0, 1.0);
    let hidden = volume.next_smoothed();
    let pcm = render_frames(&mut mixer, takeover, 8);
    assert!(hidden < pcm[0] && pcm[0] < 1.0);
    for sample in pcm {
        assert_eq!(sample.to_bits(), volume.next_smoothed().to_bits());
    }
}

#[kithara::test]
#[case::volume(DeckParameter::Volume, DeckParameter::Crossfader)]
#[case::crossfader(DeckParameter::Crossfader, DeckParameter::Volume)]
fn entering_program_preserves_the_other_output_glide(
    #[case] taken: DeckParameter,
    #[case] entering: DeckParameter,
) {
    for (manual_first, block) in [(true, 1), (false, 1), (true, 32), (false, 32)] {
        let mix = DeckMixSettings::builder()
            .volume(FaderValue::checked(0.5).expect("volume"))
            .crossfader(CrossfaderGain::checked(0.5).expect("crossfader"))
            .build();
        let (mut mixer, mut ends) = playing(mix);
        schedule(&mut ends, taken, BLOCK, 16, 1.0, 0.5);
        let start = BLOCK + 8;
        let other = part(&mut ends, program(entering, start, start + 32, 0.25, 0.25));
        let manual = channel_mix(taken, 0.125);
        let (manual_seq, other_seq) = if manual_first {
            let seq = send(&mut ends, at(start), vec![manual]);
            (seq, send(&mut ends, at(start), vec![other]))
        } else {
            let seq = send(&mut ends, at(start), vec![other]);
            (send(&mut ends, at(start), vec![manual]), seq)
        };
        let mut pcm = Vec::new();
        for offset in (0..32).step_by(block) {
            pcm.extend(render_frames(&mut mixer, BLOCK + offset, block));
        }
        let mut reference = ramp(channel_gain(taken, 0.75), channel_gain(taken, 0.125));
        for &sample in &pcm[8..] {
            let expected = reference.next_smoothed() * channel_gain(entering, 0.25);
            assert_eq!(sample.to_bits(), expected.to_bits());
        }
        let snapshot = ends.deck.snapshot.read();
        let selected = snapshot.parameter(taken).expect("manual control");
        assert_eq!(
            (selected.authority(), selected.program()),
            (Some(manual_seq), None)
        );
        let other = snapshot.parameter(entering).expect("other control");
        assert_eq!(other.program(), Some(other_seq));
    }
}

#[kithara::test]
#[case::trim(DeckParameter::Trim, 1.0 / 128.0, 32)]
#[case::volume(DeckParameter::Volume, 1.0 / 16.0, 32)]
#[case::crossfader(DeckParameter::Crossfader, 1.0 / 128.0, 32)]
#[case::held_volume(DeckParameter::Volume, 1.0 / 16.0, 2)]
#[case::held_crossfader(DeckParameter::Crossfader, 1.0 / 128.0, 2)]
fn takeover_settles_on_the_same_sample_in_every_partition(
    #[case] parameter: DeckParameter,
    #[case] initial: f64,
    #[case] duration: usize,
) {
    for block in [1, 2, 8] {
        let (mut mixer, mut ends) = playing(DeckMixSettings::default());
        schedule(&mut ends, parameter, BLOCK, duration, initial, initial);
        let owner = send(&mut ends, at(BLOCK + 8), vec![channel_mix(parameter, 0.0)]);
        render_frames(&mut mixer, BLOCK, 8);
        let mut pcm = Vec::new();
        for offset in (0..8).step_by(block) {
            pcm.extend(render_frames(&mut mixer, BLOCK + 8 + offset, block));
            let sample = *pcm.last().expect("rendered sample");
            let applied = channel_value(parameter, sample);
            let snapshot = ends.deck.snapshot.read();
            let field = snapshot.parameter(parameter).expect("channel");
            assert_eq!(field.value(), Some(f64::from(applied)));
            assert_eq!((field.program(), field.authority()), (None, Some(owner)));
        }
        let gain = channel_gain(parameter, initial.to_f32().expect("native gain"));
        let mut reference = ramp(gain, 0.0);
        assert_eq!(pcm[0], reference.next_smoothed());
        assert!(reference.settle());
        assert_eq!(&pcm[1..], &[0.0; 7]);
    }
}

#[kithara::test]
#[case::volume(DeckParameter::Volume, DeckParameter::Crossfader, 1.0 / 16.0)]
#[case::crossfader(DeckParameter::Crossfader, DeckParameter::Volume, 1.0 / 128.0)]
fn settled_takeover_rejoins_manual_gain_before_the_next_program(
    #[case] taken: DeckParameter,
    #[case] entering: DeckParameter,
    #[case] initial: f64,
) {
    let render = |blocks: &[usize], manual_first: bool| {
        let (mut mixer, mut ends) = playing(DeckMixSettings::default());
        schedule(&mut ends, taken, BLOCK, 32, initial, initial);
        let start = BLOCK + 8;
        send(&mut ends, at(start), vec![channel_mix(taken, 0.0)]);
        let next = start + 2;
        let other = part(&mut ends, program(entering, next, next + 32, 0.5, 0.5));
        let manual = channel_mix(taken, 1.0);
        let writes = if manual_first {
            [manual, other]
        } else {
            [other, manual]
        };
        for write in writes {
            send(&mut ends, at(next), vec![write]);
        }
        render_frames(&mut mixer, BLOCK, 8);
        render_bits(&mut mixer, start, blocks)
    };
    let expected = render(&[1, 1, 1], true);
    assert_eq!(expected[1], 0.0_f32.to_bits());
    assert_eq!(expected[2], channel_gain(entering, 0.5).to_bits());
    for manual_first in [true, false] {
        assert_eq!(render(&[2, 1], manual_first), expected);
        assert_eq!(render(&[3], manual_first), expected);
    }
}

#[kithara::test]
#[case::volume(DeckParameter::Volume, DeckParameter::Crossfader)]
#[case::crossfader(DeckParameter::Crossfader, DeckParameter::Volume)]
fn pending_takeover_preserves_an_existing_manual_ramp(
    #[case] taken: DeckParameter,
    #[case] moving: DeckParameter,
) {
    for (level, next) in [(1.0_f32, 1.0), (0.5, 0.5), (1.0, 0.5), (0.0, 0.5)] {
        let mut reference = ramp(1.0, 0.0);
        let mut mix = DeckMixSettings::builder().build();
        let DeckPart::Mix(change) = channel_mix(taken, level) else {
            unreachable!("channel mix");
        };
        kithara_config::LiveConfig::apply_change(&mut mix, change);
        let (mut mixer, mut ends) = playing(mix);
        let mut writes = vec![channel_mix(moving, 0.0)];
        if next != level {
            writes.insert(0, channel_mix(taken, next));
        }
        send(&mut ends, at(BLOCK), writes);
        let first = render_frames(&mut mixer, BLOCK, 1);
        assert_eq!(
            first,
            [reference.next_smoothed() * channel_gain(taken, level)]
        );
        let start = BLOCK + 1;
        schedule(&mut ends, taken, start, 32, 1.0, 1.0);
        send(&mut ends, at(start), vec![channel_mix(taken, 1.0)]);
        for sample in render_frames(&mut mixer, start, 8) {
            assert_eq!(sample.to_bits(), reference.next_smoothed().to_bits());
        }
    }
}

#[kithara::test]
#[case::volume(DeckParameter::Volume, DeckParameter::Crossfader)]
#[case::crossfader(DeckParameter::Crossfader, DeckParameter::Volume)]
fn pending_takeover_preserves_the_other_manual_ramp_in_both_orders(
    #[case] taken: DeckParameter,
    #[case] moving: DeckParameter,
) {
    let mut reference = ramp(1.0, 0.0);
    let expected = [(); 8].map(|()| reference.next_smoothed().to_bits());
    for taken_first in [true, false] {
        let (mut mixer, mut ends) = playing(DeckMixSettings::default());
        schedule(&mut ends, taken, BLOCK, 32, 1.0, 1.0);
        let mut writes = vec![channel_mix(taken, 1.0), channel_mix(moving, 0.0)];
        if !taken_first {
            writes.reverse();
        }
        send(&mut ends, at(BLOCK), writes);
        let pcm = render_frames(&mut mixer, BLOCK, 8);
        assert_eq!(
            pcm.into_iter().map(f32::to_bits).collect::<Vec<_>>(),
            expected
        );
    }
}

#[kithara::test]
#[case::volume(DeckParameter::Volume, DeckParameter::Crossfader, 1.0 / 16.0, false)]
#[case::crossfader(DeckParameter::Crossfader, DeckParameter::Volume, 1.0 / 128.0, false)]
#[case::volume_retarget(DeckParameter::Volume, DeckParameter::Crossfader, 1.0 / 16.0, true)]
#[case::cross_retarget(DeckParameter::Crossfader, DeckParameter::Volume, 1.0 / 128.0, true)]
fn small_manual_gain_preserves_the_other_ramp_after_takeover(
    #[case] taken: DeckParameter,
    #[case] moving: DeckParameter,
    #[case] target: f32,
    #[case] retarget: bool,
) {
    let amplitude = channel_gain(taken, target);
    let mut glide = ramp(0.0, amplitude);
    let first = glide.next_smoothed();
    assert!(glide.settle());
    let second = if retarget {
        glide.set_value(0.0);
        let value = glide.next_smoothed();
        assert!(glide.settle());
        value
    } else {
        amplitude
    };
    let mut remainder = ramp(1.0, 0.0);
    let expected: [u32; 8] = std::array::from_fn(|frame| {
        let gain = match frame {
            0 => first,
            1 => second,
            _ => glide.target_value(),
        };
        (remainder.next_smoothed() * gain).to_bits()
    });
    for blocks in [&[1; 8][..], &[1, 2, 5], &[2; 4], &[8]] {
        let (mut mixer, mut ends) = playing(DeckMixSettings::default());
        schedule(&mut ends, taken, BLOCK, 32, 0.0, 0.0);
        let start = BLOCK + 8;
        send(
            &mut ends,
            at(start),
            vec![channel_mix(taken, target), channel_mix(moving, 0.0)],
        );
        if retarget {
            send(&mut ends, at(start + 1), vec![channel_mix(taken, 0.0)]);
        }
        render_frames(&mut mixer, BLOCK, 8);
        assert_eq!(render_bits(&mut mixer, start, blocks), expected);
    }
}
