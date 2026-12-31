use kithara_command::Target;
use kithara_effects::filter::{FilterEffect, FilterKnob};

use super::{
    A, BLOCK, CrossfadeCurve, CrossfadeSettings, DeckEvent, DeckMixerConfig, DeckPart, DeckRefusal,
    Fade, Outcome, Rejection, SegmentId, SessionEpoch, SlotState, SmootherConfig, TestEnds,
    ToPrimitive, When, assert_applied_at, at,
    filter::{bits, prepared, reference, turn},
    frame_at, kithara, mixer_with_config, mixer_without_declick, outcome_of, pcm_samples, receipts,
    render_frames, render_frames_in, send, shape,
};
use crate::{
    CrossfadeLength::Seconds,
    bridge::{CurveShape, DeckParameter, DeckProgram, ParameterKnot, Returned},
};

fn linear(start: usize, end: usize, left: f64, right: f64) -> DeckProgram {
    DeckProgram::new(
        DeckParameter::Filter,
        vec![
            ParameterKnot::new(frame_at(start), left, CurveShape::LINEAR).expect("left"),
            ParameterKnot::new(frame_at(end), right, CurveShape::HOLD).expect("right"),
        ],
    )
    .expect("program")
}

fn program_part(ends: &mut TestEnds, program: DeckProgram) -> DeckPart {
    let snapshot = ends.deck.snapshot.read();
    DeckPart::Program {
        epoch: snapshot.epoch.expect("observed output stream"),
        authority: snapshot.filter.authority(),
        program,
    }
}

fn position(frame: usize, start: usize, end: usize, left: f64, right: f64) -> f64 {
    if frame >= end {
        return right;
    }
    let elapsed = (frame - start).to_f64().expect("frame offset");
    let duration = (end - start).to_f64().expect("segment length");
    left + (right - left) * (elapsed / duration)
}

fn programmed(filter: &mut FilterEffect, knobs: &[f64]) -> Vec<f32> {
    let mut planes = [vec![1.0; knobs.len()], vec![1.0; knobs.len()]];
    filter
        .process_program(&mut planes, 0..knobs.len(), knobs)
        .expect("reference program");
    assert_eq!(bits(&planes[0]), bits(&planes[1]));
    planes[0].clone()
}

#[kithara::test]
#[case::frame(1)]
#[case::odd(3)]
#[case::prime(7)]
#[case::whole(32)]
fn a_knob_program_is_frame_exact_in_any_block_partition(#[case] block: usize) {
    let (mut mixer, mut ends) = prepared();
    let origin = BLOCK;
    let sweep = program_part(&mut ends, linear(origin + 5, origin + 21, -0.2, -0.8));
    let seq = send(&mut ends, at(origin + 5), vec![sweep]);
    let late = program_part(&mut ends, linear(origin + 5, origin + 9, 0.5, 0.6));
    let refused_clock = send(&mut ends, at(origin + 6), vec![late]);
    let mut actual = Vec::new();
    for offset in (0..32).step_by(block) {
        actual.extend(render_frames(
            &mut mixer,
            origin + offset,
            block.min(32 - offset),
        ));
    }
    let knobs: Vec<_> = (5..32)
        .map(|frame| position(frame, 5, 21, -0.2, -0.8))
        .collect();
    let mut filter = reference(shape().sample_rate, FilterKnob::DEFAULT);
    let mut expected = vec![1.0; 5];
    expected.extend(programmed(&mut filter, &knobs));
    assert_eq!(bits(&actual), bits(&expected));
    let replies = receipts(&mut ends);
    assert_eq!(replies.len(), 2);
    assert_applied_at(outcome_of(&replies, seq), origin + 5);
    assert!(matches!(
        outcome_of(&replies, refused_clock),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::ProgramClock {
            parameter: DeckParameter::Filter
        }))
    ));
    let returned = &replies
        .iter()
        .find(|(returned, _, _)| *returned == seq)
        .expect("sweep receipt")
        .2;
    assert!(
        matches!(&returned[..], [DeckPart::Returned(Returned::Program(program))] if program.start() == frame_at(origin + 5) && program.end() == frame_at(origin + 21))
    );
    let snapshot = ends.deck.snapshot.read();
    assert_eq!(snapshot.filter.program(), Some(seq));
    assert_eq!(snapshot.filter.authority(), None);
    assert_eq!(snapshot.filter.knob(), -0.8);
    assert_eq!(snapshot.metrics.underruns(), 0);
}

#[kithara::test]
fn the_high_pass_and_volume_follow_their_simultaneous_programs() {
    const SPAN: usize = 32;
    let (mut mixer, mut ends) = prepared();
    let filter = program_part(&mut ends, linear(BLOCK, BLOCK + SPAN, 0.0, 1.0));
    let volume = DeckProgram::new(
        DeckParameter::Volume,
        vec![
            ParameterKnot::new(frame_at(BLOCK), 1.0, CurveShape::LINEAR).expect("start"),
            ParameterKnot::new(frame_at(BLOCK + SPAN), 0.25, CurveShape::HOLD).expect("end"),
        ],
    )
    .expect("volume program");
    let volume = program_part(&mut ends, volume);
    send(&mut ends, at(BLOCK), vec![filter, volume]);
    let actual = render_frames(&mut mixer, BLOCK, SPAN + 1);
    let knobs: Vec<_> = (0..=SPAN)
        .map(|frame| position(frame, 0, SPAN, 0.0, 1.0))
        .collect();
    let mut filter = reference(shape().sample_rate, FilterKnob::DEFAULT);
    let mut expected = programmed(&mut filter, &knobs);
    for (sample, frame) in expected.iter_mut().zip(0..=SPAN) {
        let volume = position(frame, 0, SPAN, 1.0, 0.25)
            .to_f32()
            .expect("volume");
        *sample *= volume * volume;
    }
    assert_eq!(bits(&actual), bits(&expected));
}

#[kithara::test]
fn a_new_epoch_preserves_the_manual_filter_glide() {
    let take = |epoch| {
        let (mut mixer, mut ends) = prepared();
        let sweep = program_part(&mut ends, linear(BLOCK, BLOCK + 32, -0.2, -0.8));
        send(&mut ends, at(BLOCK), vec![sweep]);
        let owner = send(&mut ends, at(BLOCK + 8), vec![turn(-0.75)]);
        render_frames(&mut mixer, BLOCK, 11);
        let before = ends.deck.snapshot.read().filter.knob();
        let epoch = SessionEpoch::new(epoch);
        let mut pcm = render_frames_in(&mut mixer, epoch, BLOCK + 11, BLOCK);
        let moving = ends.deck.snapshot.read().filter.knob();
        assert!((-0.75..before).contains(&moving));
        for block in 2..=6 {
            pcm.extend(render_frames_in(
                &mut mixer,
                epoch,
                block * BLOCK + 11,
                BLOCK,
            ));
        }
        let filter = ends.deck.snapshot.read().filter;
        assert_eq!(filter.authority(), Some(owner));
        assert_eq!(filter.program(), None);
        assert_eq!(filter.knob(), -0.75);
        bits(&pcm)
    };
    assert_eq!(take(1), take(0));
}

#[kithara::test]
fn a_manual_turn_takes_over_at_the_admitted_frame() {
    let mut outputs = Vec::new();
    for manual_first in [false, true] {
        let (mut mixer, mut ends) = prepared();
        let origin = BLOCK;
        let sweep = program_part(&mut ends, linear(origin, origin + 16, -0.2, -0.8));
        let seq = send(&mut ends, at(origin), vec![sweep]);
        let mut actual = render_frames(&mut mixer, origin, 8);
        let replacement = program_part(&mut ends, linear(origin + 10, origin + 12, 1.0, 1.0));
        let manual = turn(0.5);
        let (manual_seq, replacement_seq) = if manual_first {
            let manual = send(&mut ends, at(origin + 10), vec![manual]);
            (manual, send(&mut ends, at(origin + 10), vec![replacement]))
        } else {
            let replacement = send(&mut ends, at(origin + 10), vec![replacement]);
            (send(&mut ends, at(origin + 10), vec![manual]), replacement)
        };
        actual.extend(render_frames(&mut mixer, origin + 8, 24));
        let knobs: Vec<_> = (0..10)
            .map(|frame| position(frame, 0, 16, -0.2, -0.8))
            .collect();
        let mut filter = reference(shape().sample_rate, FilterKnob::DEFAULT);
        let mut expected = programmed(&mut filter, &knobs);
        let takeover_knob = position(10, 0, 16, -0.2, -0.8);
        assert_ne!(filter.knob(), takeover_knob);
        let mut glide = kithara_dsp::param::SmoothedParam64::new(
            takeover_knob,
            (0.5 - takeover_knob).abs(),
            SmootherConfig::default(),
            shape().sample_rate,
        );
        glide.set_value(0.5);
        let values: Vec<_> = (0..22)
            .map(|_| {
                glide.next_smoothed();
                glide.settle();
                glide.current_value()
            })
            .collect();
        expected.extend(programmed(&mut filter, &values));
        assert_eq!(bits(&actual), bits(&expected));
        let replies = receipts(&mut ends);
        assert_applied_at(outcome_of(&replies, seq), origin);
        assert_applied_at(outcome_of(&replies, manual_seq), origin + 10);
        if manual_first {
            assert!(matches!(
                outcome_of(&replies, replacement_seq),
                Outcome::Rejected(Rejection::Refused(DeckRefusal::ParameterOutdated {
                    parameter: DeckParameter::Filter
                }))
            ));
        } else {
            assert_applied_at(outcome_of(&replies, replacement_seq), origin + 10);
        }
        let snapshot = ends.deck.snapshot.read();
        assert_eq!(snapshot.filter.authority(), Some(manual_seq));
        assert_eq!(snapshot.filter.program(), None);
        assert_eq!(snapshot.filter.knob().to_bits(), filter.knob().to_bits());
        outputs.push(actual);
    }
    assert_eq!(
        outputs.first().map(|pcm| bits(pcm)),
        outputs.last().map(|pcm| bits(pcm))
    );
}

#[kithara::test]
fn a_filter_tail_and_program_outlive_eof_until_the_owner_closes() {
    const SOURCE: usize = 67;
    const TAKE: usize = 2048;
    let (mut mixer, mut ends) = mixer_without_declick();
    let loaded = send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: A,
                pcm: pcm_samples(1.0, &vec![1.0; SOURCE * 2], true),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Crossfade(crate::mock::envelope(
                    CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5)
                        .expect("instant start"),
                )),
            },
        ],
    );
    assert_eq!(render_frames(&mut mixer, 0, 1), [1.0]);
    assert_applied_at(outcome_of(&receipts(&mut ends), loaded), 0);
    let origin = 1;
    let start = origin + 5;
    let end = origin + 1024;
    let command = program_part(&mut ends, linear(start, end, -0.2, -0.8));
    let seq = send(&mut ends, at(start), vec![command]);
    let mut actual = Vec::with_capacity(TAKE);
    for frame in (origin..origin + TAKE).step_by(32) {
        actual.extend(render_frames(&mut mixer, frame, 32));
    }
    let mut filter = reference(shape().sample_rate, FilterKnob::DEFAULT);
    let mut expected = Vec::with_capacity(TAKE);
    for frame in origin..origin + TAKE {
        let input = if frame < SOURCE { 1.0 } else { 0.0 };
        let (mut left, mut right) = ([input], [input]);
        let planes = &mut [&mut left[..], &mut right[..]];
        if frame < start {
            filter.process(planes, 0..1).expect("reference center");
        } else {
            filter
                .process_program(planes, 0..1, &[position(frame, start, end, -0.2, -0.8)])
                .expect("reference programme and tail");
        }
        expected.push(left[0]);
    }
    assert_eq!(bits(&actual), bits(&expected));
    assert!(
        actual[SOURCE - origin..SOURCE - origin + 32]
            .iter()
            .any(|sample| *sample != 0.0)
    );
    assert!(
        actual[TAKE - 64..]
            .iter()
            .all(|sample| sample.to_bits() == 0)
    );
    assert_eq!(
        ends.events.drain().collect::<Vec<_>>(),
        [DeckEvent::Ended {
            slot: A,
            at: frame_at(SOURCE)
        }]
    );
    assert_applied_at(outcome_of(&receipts(&mut ends), seq), start);
    {
        let snapshot = ends.deck.snapshot.read();
        assert_eq!(snapshot.slots[A.index()].state, SlotState::Ended);
        assert_eq!(snapshot.filter.program(), Some(seq));
        assert_eq!(snapshot.filter.knob(), -0.8);
        assert_eq!(snapshot.metrics.underruns(), 0);
    }
    let close_start = origin + TAKE;
    let command = program_part(
        &mut ends,
        linear(close_start, close_start + 128, -0.8, -0.5),
    );
    let closing = send(&mut ends, at(close_start), vec![command]);
    assert!(
        render_frames(&mut mixer, close_start, 8)
            .iter()
            .all(|sample| sample.to_bits() == 0)
    );
    assert!(receipts(&mut ends).is_empty());
    let scope = ends.deck.scope;
    ends.ring.close(scope).expect("close filter owner");
    ends.ring.publish().expect("publish close");
    assert!(
        render_frames(&mut mixer, close_start + 8, 8)
            .iter()
            .all(|sample| sample.to_bits() == 0)
    );
    let replies = receipts(&mut ends);
    assert_eq!(replies.len(), 1);
    assert_applied_at(outcome_of(&replies, closing), close_start);
    let returned = replies
        .iter()
        .find(|(answered, _, _)| *answered == closing)
        .and_then(|(_, _, parts)| {
            parts.iter().find_map(|part| match part {
                DeckPart::Returned(Returned::Program(program)) => Some(program),
                _ => None,
            })
        })
        .expect("returned programme storage");
    assert_eq!(returned.start(), frame_at(close_start));
    assert_eq!(returned.end(), frame_at(close_start + 128));
    {
        let snapshot = ends.deck.snapshot.read();
        assert_eq!(
            snapshot.filter.knob(),
            position(close_start + 15, close_start, close_start + 128, -0.8, -0.5)
        );
        assert_ne!(snapshot.filter.knob(), -0.5);
        assert_eq!(snapshot.epoch, None);
        assert_eq!(snapshot.filter.program(), None);
        assert_eq!(snapshot.metrics.underruns(), 0);
    }
    assert!(ends.events.drain().next().is_none());
}

#[kithara::test]
fn a_program_switching_between_the_knob_ends_is_admitted_and_stays_finite() {
    const PERIOD: usize = 552;
    const CYCLES: usize = DeckProgram::MAX_KNOTS / 2;
    const TAKE: usize = PERIOD * CYCLES;
    let (mut mixer, mut ends) = mixer_with_config(DeckMixerConfig::default(), 32);
    render_frames(&mut mixer, 0, 1);
    send(
        &mut ends,
        at(1),
        vec![
            DeckPart::Attach {
                slot: A,
                item_id: kithara_events::TrackId::allocate(),
                pcm: pcm_samples(1.0, &vec![1.0; (TAKE + 2) * 2], false),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Crossfade(crate::mock::envelope(
                    CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5)
                        .expect("instant start"),
                )),
            },
        ],
    );
    render_frames(&mut mixer, 1, 1);
    assert_eq!(receipts(&mut ends).len(), 1);
    let origin = 2;
    let mut knots = Vec::new();
    for cycle in 0..CYCLES {
        let start = origin + cycle * PERIOD;
        knots.push(ParameterKnot::new(frame_at(start), -1.0, CurveShape::HOLD).expect("low end"));
        knots.push(
            ParameterKnot::new(frame_at(start + PERIOD - 1), 1.0, CurveShape::HOLD)
                .expect("high end"),
        );
    }
    let program = DeckProgram::new(DeckParameter::Filter, knots).expect("knob positions");
    let command = program_part(&mut ends, program);
    let seq = send(&mut ends, at(origin), vec![command]);
    for offset in (0..TAKE).step_by(BLOCK) {
        let pcm = render_frames(&mut mixer, origin + offset, BLOCK.min(TAKE - offset));
        assert!(
            pcm.iter().all(|sample| sample.is_finite()),
            "nonfinite PCM at offset {offset}"
        );
    }
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, seq), origin);
    let snapshot = ends.deck.snapshot.read();
    assert_eq!(snapshot.metrics.underruns(), 0);
    assert_eq!(snapshot.slots[A.index()].state, SlotState::Playing);
}

#[kithara::test]
fn repeated_filter_turns_on_a_knot_retain_its_position() {
    let (mut mixer, mut ends) = prepared();
    let sweep = DeckProgram::new(
        DeckParameter::Filter,
        vec![
            ParameterKnot::new(frame_at(BLOCK), -0.75, CurveShape::HOLD).expect("left"),
            ParameterKnot::new(frame_at(BLOCK + 8), 0.75, CurveShape::HOLD).expect("right"),
        ],
    )
    .expect("step");
    let command = program_part(&mut ends, sweep);
    send(&mut ends, at(BLOCK), vec![command]);
    send(&mut ends, at(BLOCK + 8), vec![turn(-0.5)]);
    let owner = send(&mut ends, at(BLOCK + 8), vec![turn(0.25)]);
    render_frames(&mut mixer, BLOCK, 9);
    let mut glide = kithara_dsp::param::SmoothedParam64::new(
        0.75,
        0.5,
        SmootherConfig::default(),
        shape().sample_rate,
    );
    glide.set_value(0.25);
    let filter = ends.deck.snapshot.read().filter;
    assert_eq!(filter.knob(), glide.next_smoothed());
    assert_eq!((filter.authority(), filter.program()), (Some(owner), None));
}
