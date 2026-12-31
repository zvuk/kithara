use kithara_command::Target;
use kithara_dsp::param::SmoothedParam64;

use super::{
    A, BLOCK, DeckMixerConfig, DeckPart, DeckRefusal, Fade, Outcome, Rejection, Returned,
    SessionEpoch, SmootherConfig, TestEnds, ToPrimitive, assert_applied_at, at, frame_at, kithara,
    mixer_with_config, outcome_of, pcm_start, receipts, render_frames, render_frames_in, send,
    shape, start_dc,
};
use crate::bridge::{
    CurveShape, DeckMixSettingsChange, DeckParameter, DeckProgram, ParameterKnot, ProgramVerdict,
    SlotGainProgram,
};

fn slot_part(ends: &mut TestEnds, program: SlotGainProgram) -> DeckPart {
    let observed = ends.deck.snapshot.read().slots[A.index()];
    DeckPart::GainProgram {
        slot: A,
        binding: observed.binding.expect("attached slot"),
        authority: observed.output.authority(),
        program,
    }
}

#[kithara::test]
#[case::manual_single(true, 1)]
#[case::manual_whole(true, 32)]
#[case::replacement_single(false, 1)]
#[case::replacement_whole(false, 32)]
fn slot_takeover_revokes_knots_and_preserves_manual_authority(
    #[case] manual_first: bool,
    #[case] block: usize,
) {
    let (mut mixer, mut ends) =
        mixer_with_config(DeckMixerConfig::builder().eq_bands(0).build(), 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    let cubic = CurveShape::cubic(0.25, 0.75).expect("ordered handles");
    let program = SlotGainProgram::new(vec![
        ParameterKnot::new(frame_at(BLOCK), 1.0, cubic).expect("start"),
        ParameterKnot::new(frame_at(BLOCK + 16), 0.0, CurveShape::HOLD).expect("end"),
    ])
    .expect("slot program");
    let first = slot_part(&mut ends, program);
    let old = send(&mut ends, at(BLOCK), vec![first]);
    let write = SlotGainProgram::manual(frame_at(BLOCK + 8), 0.75).expect("manual gain");
    let manual = slot_part(&mut ends, write);
    let replacement = SlotGainProgram::new(vec![
        ParameterKnot::new(frame_at(BLOCK + 8), 0.125, CurveShape::HOLD).expect("replacement"),
    ])
    .expect("one knot");
    let replacement = slot_part(&mut ends, replacement);
    let when = at(BLOCK + 8);
    let (owner, replaced) = if manual_first {
        let owner = send(&mut ends, when, vec![manual]);
        (owner, send(&mut ends, when, vec![replacement]))
    } else {
        let replaced = send(&mut ends, when, vec![replacement]);
        (send(&mut ends, when, vec![manual]), replaced)
    };
    let stale = SlotGainProgram::new(vec![
        ParameterKnot::new(frame_at(BLOCK + 20), 0.0, CurveShape::HOLD).expect("old mute"),
    ])
    .expect("stale program");
    let command = slot_part(&mut ends, stale);
    let stale_seq = send(&mut ends, at(BLOCK + 20), vec![command]);
    let mut pcm = Vec::new();
    for offset in (0..32).step_by(block) {
        pcm.extend(render_frames(&mut mixer, BLOCK + offset, block));
    }
    let mut reference =
        SmoothedParam64::new(0.5, 0.25, SmootherConfig::default(), shape().sample_rate);
    reference.set_value(0.75);
    for &sample in &pcm[8..] {
        reference.next_smoothed();
        reference.settle();
        assert_eq!(
            sample,
            reference.current_value().to_f32().expect("amplitude")
        );
    }
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, owner), BLOCK + 8);
    assert!(matches!(
        outcome_of(&replies, stale_seq),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::Outdated { slot: A }))
    ));
    let superseded = |id| {
        replies.iter().any(|(seq, _, parts)| {
            *seq == id
                && matches!(parts.as_slice(), [DeckPart::Returned(Returned::GainProgram { program, .. })]
                    if program.verdict() == ProgramVerdict::Superseded)
        })
    };
    assert!(superseded(old));
    if manual_first {
        assert!(matches!(
            outcome_of(&replies, replaced),
            Outcome::Rejected(Rejection::Refused(DeckRefusal::Outdated { slot: A }))
        ));
    } else {
        assert_applied_at(outcome_of(&replies, replaced), BLOCK + 8);
        assert!(superseded(replaced));
    }
    let output = ends.deck.snapshot.read().slots[A.index()].output;
    assert_eq!(output.authority(), Some(owner));
    assert_eq!(output.program(), None);
    assert_eq!(output.gain(), reference.current_value());
}

#[kithara::test]
#[case::stop(Some(DeckPart::Stop { slot: A, fade: Fade::Declick }))]
#[case::detach(Some(DeckPart::Detach { slot: A }))]
#[case::epoch(None)]
fn transport_revocation_returns_the_interrupted_gain(#[case] revoke: Option<DeckPart>) {
    let (mut mixer, mut ends) = mixer_with_config(DeckMixerConfig::default(), 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    let program = SlotGainProgram::new(vec![
        ParameterKnot::new(frame_at(BLOCK), 1.0, CurveShape::LINEAR).expect("start"),
        ParameterKnot::new(frame_at(BLOCK + 64), 0.0, CurveShape::HOLD).expect("end"),
    ])
    .expect("slot program");
    let command = slot_part(&mut ends, program);
    let seq = send(&mut ends, at(BLOCK), vec![command]);
    render_frames(&mut mixer, BLOCK, 8);
    assert!(receipts(&mut ends).is_empty());
    if let Some(part) = revoke {
        send(&mut ends, at(BLOCK + 8), vec![part]);
        render_frames(&mut mixer, BLOCK + 8, 1);
    } else {
        render_frames_in(&mut mixer, SessionEpoch::new(1), BLOCK + 8, 1);
    }
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, seq), BLOCK);
    assert!(replies.iter().any(|(answered, _, parts)| {
        *answered == seq
            && matches!(parts.as_slice(),
            [DeckPart::Returned(Returned::GainProgram { slot: A, program, .. })]
                if program.verdict() == ProgramVerdict::Superseded)
    }));
}

#[kithara::test]
#[case::finished(7, ProgramVerdict::Completed)]
#[case::revoked(8, ProgramVerdict::Superseded)]
fn the_last_rendered_frame_decides_the_gain_verdict_at_eof(
    #[case] end: usize,
    #[case] expected: ProgramVerdict,
) {
    for block in [1, 16] {
        let (mut mixer, mut ends) = mixer_with_config(DeckMixerConfig::default(), 64);
        send(&mut ends, at(0), pcm_start(&[A], &[1.0; 16], true));
        render_frames(&mut mixer, 0, 1);
        let program = SlotGainProgram::new(vec![
            ParameterKnot::new(frame_at(1), 1.0, CurveShape::LINEAR).expect("start"),
            ParameterKnot::new(frame_at(end), 0.0, CurveShape::HOLD).expect("end"),
        ])
        .expect("slot program");
        let command = slot_part(&mut ends, program);
        let seq = send(&mut ends, at(1), vec![command]);
        for offset in (1..17).step_by(block) {
            render_frames(&mut mixer, offset, block);
        }
        let replies = receipts(&mut ends);
        assert!(replies.iter().any(|(answered, _, parts)| {
            *answered == seq
                && matches!(parts.as_slice(),
                [DeckPart::Returned(Returned::GainProgram { slot: A, program, .. })]
                    if program.verdict() == expected)
        }));
    }
}

#[kithara::test]
fn a_delayed_batch_returns_only_the_displaced_parameter_as_superseded() {
    let (mut mixer, mut ends) =
        mixer_with_config(DeckMixerConfig::builder().eq_bands(0).build(), 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    let epoch = ends.deck.snapshot.read().epoch.expect("live deck");
    let parts = [DeckParameter::Volume, DeckParameter::Crossfader]
        .into_iter()
        .map(|parameter| DeckPart::Program {
            epoch,
            authority: None,
            program: DeckProgram::new(
                parameter,
                vec![
                    ParameterKnot::new(frame_at(BLOCK), 1.0, CurveShape::LINEAR).expect("start"),
                    ParameterKnot::new(frame_at(BLOCK + 24), 0.5, CurveShape::HOLD).expect("end"),
                ],
            )
            .expect("channel program"),
        })
        .collect();
    let old = send(&mut ends, at(BLOCK), parts);
    let value = kithara_signal::FaderValue::checked(0.25).expect("volume");
    let owner = send(
        &mut ends,
        at(BLOCK + 8),
        vec![DeckPart::Mix(DeckMixSettingsChange::Volume(value))],
    );
    render_frames(&mut mixer, BLOCK, 16);
    let early = receipts(&mut ends);
    assert_eq!(early.len(), 1);
    assert_applied_at(outcome_of(&early, owner), BLOCK + 8);
    render_frames(&mut mixer, BLOCK + 16, 16);
    let late = receipts(&mut ends);
    assert_eq!(late.len(), 1);
    assert_applied_at(outcome_of(&late, old), BLOCK);
    let verdicts: Vec<_> = late[0]
        .2
        .iter()
        .filter_map(|part| match part {
            DeckPart::Returned(Returned::Program(program)) => Some(program.verdict()),
            _ => None,
        })
        .collect();
    assert_eq!(
        verdicts,
        [ProgramVerdict::Superseded, ProgramVerdict::Completed]
    );
    let snapshot = ends.deck.snapshot.read();
    let volume = snapshot.parameter(DeckParameter::Volume).expect("volume");
    assert_eq!((volume.authority(), volume.program()), (Some(owner), None));
    let cross = snapshot
        .parameter(DeckParameter::Crossfader)
        .expect("crossfader");
    assert_eq!((cross.program(), cross.value()), (Some(old), Some(0.5)));
}

#[kithara::test]
fn late_manual_gain_leaves_the_sounding_slot_program_intact() {
    let (mut mixer, mut ends) =
        mixer_with_config(DeckMixerConfig::builder().eq_bands(0).build(), 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    let program = SlotGainProgram::new(vec![
        ParameterKnot::new(frame_at(BLOCK), 1.0, CurveShape::LINEAR).expect("start"),
        ParameterKnot::new(frame_at(BLOCK + 32), 0.0, CurveShape::HOLD).expect("mute"),
    ])
    .expect("slot program");
    let first = slot_part(&mut ends, program);
    let owner = send(&mut ends, at(BLOCK), vec![first]);
    render_frames(&mut mixer, BLOCK, 8);
    let write = SlotGainProgram::manual(frame_at(BLOCK + 7), 1.0).expect("manual gain");
    let command = slot_part(&mut ends, write);
    let late = send(&mut ends, at(BLOCK + 7), vec![command]);
    let pcm = render_frames(&mut mixer, BLOCK + 8, 8);
    assert_eq!(pcm[0], 0.75);
    let replies = receipts(&mut ends);
    assert!(matches!(
        outcome_of(&replies, late),
        Outcome::Rejected(Rejection::Late)
    ));
    let output = ends.deck.snapshot.read().slots[A.index()].output;
    assert_eq!(output.program(), Some(owner));
    assert_eq!(output.authority(), None);
}

#[kithara::test]
fn early_slot_replacement_uses_its_own_first_knot_for_a_later_manual_write() {
    let (mut mixer, mut ends) =
        mixer_with_config(DeckMixerConfig::builder().eq_bands(0).build(), 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    for (delivery, start, gain) in [(0, 0, 0.75), (8, 16, 0.25)] {
        let program = SlotGainProgram::new(vec![
            ParameterKnot::new(frame_at(BLOCK + start), gain, CurveShape::HOLD).expect("start"),
            ParameterKnot::new(frame_at(BLOCK + 32), 0.0, CurveShape::HOLD).expect("mute"),
        ])
        .expect("slot program");
        let command = slot_part(&mut ends, program);
        send(&mut ends, at(BLOCK + delivery), vec![command]);
    }
    let at_knot = BLOCK + 16;
    let write = SlotGainProgram::manual(frame_at(at_knot), 0.5).expect("manual gain");
    let manual = slot_part(&mut ends, write);
    let owner = send(&mut ends, at(at_knot), vec![manual]);
    let pcm = render_frames(&mut mixer, BLOCK, 17);
    assert_eq!(&pcm[..16], &[0.75; 16]);
    let mut reference =
        SmoothedParam64::new(0.25, 0.25, SmootherConfig::default(), shape().sample_rate);
    reference.set_value(0.5);
    assert_eq!(pcm[16], reference.next_smoothed().to_f32().expect("gain"));
    let output = ends.deck.snapshot.read().slots[A.index()].output;
    assert_eq!(output.authority(), Some(owner));
    assert_eq!(output.program(), None);
}
