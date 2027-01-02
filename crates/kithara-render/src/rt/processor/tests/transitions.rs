use kithara_events::TrackId;
use kithara_test_fixtures::unit_fixtures::{render_crossfade_incoming, render_crossfade_outgoing};

use super::{
    A, AudioSpec, B, BLOCK, CrossfadeCurve, CrossfadeSettings, DeckEvent, DeckPart, DeckReply,
    Duration, Fade, FadeDir, LEVEL, Outcome, PacketRing, PcmPacket, PlayerTrack, RATE, Rejection,
    Returned, Seconds, SegmentId, Seq, Slot, SlotState, TestEnds, TestMixer, When,
    assert_applied_at, assert_stopped_once, at, cast, chunk, constant_half, frame_at, kithara,
    mixer, mixer_without_declick, outcome_of, pcm, pcm_samples, receipts, render, render_frames,
    send, send_on, shape,
};
use crate::{
    PcmReceiver,
    mock::{apply_initial_batch, envelope},
};

const EOF: usize = BLOCK + 88;
const BOTH: [(Slot, Option<Seq>); 2] = [(A, None), (B, None)];
const START: DeckPart = DeckPart::Start {
    slot: A,
    fade: Fade::Declick,
};
const CHAIN: DeckPart = DeckPart::Chain { from: A, to: B };

fn attach(slot: Slot, pcm: Box<PcmReceiver>) -> DeckPart {
    DeckPart::Attach {
        slot,
        item_id: TrackId::allocate(),
        pcm,
        segment: SegmentId::FIRST,
    }
}

fn pair(a: Box<PcmReceiver>, b: Box<PcmReceiver>) -> Vec<DeckPart> {
    vec![attach(A, a), attach(B, b), START]
}

fn state(mixer: &TestMixer, slot: Slot) -> SlotState {
    mixer.track(slot).expect("attached slot").state()
}

fn ended(mixer: &TestMixer, ends: &mut TestEnds, frame: usize) {
    assert_eq!(state(mixer, A), SlotState::Ended);
    let event = DeckEvent::Ended {
        slot: A,
        at: frame_at(frame),
    };
    assert!(ends.events.drain().eq([event]));
}

fn linear(seconds: f32) -> CrossfadeSettings {
    CrossfadeSettings::new(Seconds(seconds), CrossfadeCurve::Linear, 1.0, 0.5).expect("fade")
}

fn fade_out(settings: CrossfadeSettings) -> DeckPart {
    DeckPart::Fade {
        slot: A,
        envelope: envelope(settings),
        dir: FadeDir::Out,
    }
}

fn transition(ends: &mut TestEnds, initial: Seq, frame: usize, settings: CrossfadeSettings) -> Seq {
    let incoming = DeckPart::Start {
        slot: B,
        fade: Fade::Crossfade(envelope(settings)),
    };
    let basis = [(A, Some(initial)), (B, Some(initial))];
    send_on(ends, at(frame), &basis, vec![incoming, fade_out(settings)])
}

fn assert_transition(replies: &[DeckReply], seq: Seq, frame: usize, settings: CrossfadeSettings) {
    let [(actual, outcome, parts)] = replies else {
        panic!("one transition receipt");
    };
    assert_eq!(*actual, seq);
    assert_applied_at(outcome, frame);
    assert!(matches!(parts.as_slice(), [
        DeckPart::Start { slot: incoming, fade: Fade::Crossfade(applied_in) },
        DeckPart::Fade { slot: outgoing, envelope: applied_out, dir: FadeDir::Out },
    ] if *incoming == B && *outgoing == A
        && applied_in.settings() == settings && applied_out.settings() == settings));
}

#[kithara::test]
fn eof_during_a_crossfade_answers_the_transition_batch_once() {
    let (mut mixer, mut ends) = mixer();
    let a = pcm_samples(1.0, &vec![LEVEL; EOF * 2], true);
    let b = pcm_samples(1.0, &vec![LEVEL; BLOCK * 8], false);
    let attached = send_on(&mut ends, When::Next, &BOTH, pair(a, b));
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    let settings = linear(1.0);
    let seq = transition(&mut ends, attached, BLOCK, settings);
    render_frames(&mut mixer, BLOCK, 1);
    assert_transition(&receipts(&mut ends), seq, BLOCK, settings);
    for slot in [A, B] {
        assert_eq!(state(&mixer, slot), SlotState::Playing);
    }
    assert!(ends.events.drain().next().is_none());
    render_frames(&mut mixer, BLOCK + 1, BLOCK - 1);
    assert!(receipts(&mut ends).is_empty());
    ended(&mixer, &mut ends, EOF);
    render(&mut mixer, BLOCK * 2);
    assert!(receipts(&mut ends).is_empty());
}

#[kithara::test]
fn eof_during_an_explicit_stop_returns_its_resume_mark_once() {
    let (mut mixer, mut ends) = mixer();
    let a = pcm_samples(1.0, &vec![LEVEL; EOF * 2], true);
    send(&mut ends, When::Next, vec![attach(A, a), START]);
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    let fade = Fade::Crossfade(envelope(linear(1.0)));
    let stop = send(&mut ends, at(BLOCK), vec![DeckPart::Stop { slot: A, fade }]);
    render(&mut mixer, BLOCK);
    assert_stopped_once(&receipts(&mut ends), stop, BLOCK, A, EOF);
    ended(&mixer, &mut ends, EOF);
    render(&mut mixer, BLOCK * 2);
    assert!(receipts(&mut ends).is_empty());
}

#[kithara::test(tokio)]
async fn a_started_slot_sounds_from_its_frame(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer();
    let source = attach(A, pcm(constant_half, 60.0));
    send(&mut ends, When::Next, vec![source]);
    let start = send_on(&mut ends, at(100), &[(A, None)], vec![START]);
    let left = render(&mut mixer, 0);
    assert!(left[..100].iter().all(|sample| *sample == 0.0));
    assert!(left[BLOCK - 1] > 0.0);
    assert_applied_at(outcome_of(&receipts(&mut ends), start), 100);
}

fn equal_power(seconds: f32) -> CrossfadeSettings {
    CrossfadeSettings::new(Seconds(seconds), CrossfadeCurve::EqualPower, 0.7, 0.3).expect("fade")
}

#[kithara::test(tokio)]
async fn a_crossfade_start_follows_the_incoming_gains(constant_half: &'static [u8]) {
    let settings = equal_power(0.016);
    let (mut mixer, mut ends) = mixer();
    let source = attach(A, pcm(constant_half, 60.0));
    let fade = Fade::Crossfade(envelope(settings));
    send(
        &mut ends,
        When::Next,
        vec![source, DeckPart::Start { slot: A, fade }],
    );
    let frames = (0.016_f32 * 44_100.0).round();
    for (frame, sample) in render(&mut mixer, 0).iter().enumerate() {
        let progress = cast::<usize, f32>(frame).expect("frame") / (frames - 1.0);
        let (_, into) = settings.gains(progress);
        assert!((sample - LEVEL * into).abs() < 1e-6, "frame {frame}");
    }
}

#[kithara::test]
fn a_four_second_crossfade_preserves_both_lane_clocks() {
    const FADE_AT: usize = BLOCK + 100;
    const FADE_FRAMES: usize = 4 * RATE as usize;
    const END: usize = FADE_AT + FADE_FRAMES + BLOCK;
    let settings = equal_power(4.0);
    let outgoing = render_crossfade_outgoing();
    let incoming = render_crossfade_incoming();
    assert_eq!((outgoing.len(), incoming.len()), (END * 2, END * 2));
    let (mut mixer, mut ends) = mixer_without_declick();
    let parts = pair(
        pcm_samples(5.0, &outgoing, true),
        pcm_samples(5.0, &incoming, true),
    );
    let attached = send_on(&mut ends, When::Next, &BOTH, parts);
    let before = render(&mut mixer, 0);
    assert!(before.iter().eq(outgoing.iter().step_by(2).take(BLOCK)));
    let initial = receipts(&mut ends);
    assert_eq!(initial.len(), 1);
    assert_applied_at(outcome_of(&initial, attached), 0);
    assert_eq!(state(&mixer, A), SlotState::Playing);
    assert_eq!(state(&mixer, B), SlotState::Stopped);
    assert!(ends.events.drain().next().is_none());
    let seq = transition(&mut ends, attached, FADE_AT, settings);
    let mut events = Vec::new();
    for cursor in (BLOCK..END).step_by(BLOCK) {
        let rendered = render_frames(&mut mixer, cursor, BLOCK.min(END - cursor));
        for (offset, sample) in rendered.into_iter().enumerate() {
            let frame = cursor + offset;
            let expected = if frame < FADE_AT {
                outgoing[frame * 2]
            } else {
                let elapsed = frame - FADE_AT;
                let progress = cast::<usize, f32>(elapsed).expect("frame")
                    / cast::<usize, f32>(FADE_FRAMES - 1).expect("duration");
                let (out, into) = settings.gains(progress);
                outgoing[frame * 2] * out + incoming[elapsed * 2] * into
            };
            assert!((sample - expected).abs() < 1e-6, "frame {frame}");
        }
        let replies = receipts(&mut ends);
        if cursor == BLOCK {
            assert_transition(&replies, seq, FADE_AT, settings);
        } else {
            assert!(replies.is_empty());
        }
        events.extend(ends.events.drain());
    }
    let end = FADE_AT + FADE_FRAMES;
    assert_eq!(
        events,
        [DeckEvent::Faded {
            slot: A,
            at: frame_at(end)
        }]
    );
    assert_eq!(state(&mixer, A), SlotState::Stopped);
    assert_eq!(state(&mixer, B), SlotState::Playing);
    let snapshot = ends.deck.snapshot.read();
    assert_eq!(
        (
            snapshot.metrics.underruns(),
            snapshot.metrics.decode_errors()
        ),
        (0, 0)
    );
    for (slot, expected) in [(A, end), (B, END - FADE_AT)] {
        let mark = snapshot.slots[usize::from(slot.get())].mark.expect("mark");
        assert_eq!(
            mark.lane.frame,
            u64::try_from(expected).expect("lane frame")
        );
    }
}

#[kithara::test(tokio)]
async fn a_fade_to_silence_stops_the_slot_and_reports_faded(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer();
    let source = attach(A, pcm(constant_half, 60.0));
    send(&mut ends, When::Next, vec![source, START]);
    render(&mut mixer, 0);
    let start = BLOCK + 10;
    send(&mut ends, at(start), vec![fade_out(linear(0.004))]);
    render(&mut mixer, BLOCK);
    let event = DeckEvent::Faded {
        slot: A,
        at: frame_at(start + 176),
    };
    assert!(ends.events.drain().eq([event]));
    assert_eq!(state(&mixer, A), SlotState::Stopped);
}

#[kithara::test(tokio)]
#[case::different_item(false)]
#[case::same_item(true)]
async fn a_replace_plays_the_old_consumer_out_of_the_tail(
    constant_half: &'static [u8],
    #[case] same_item: bool,
) {
    let (mut mixer, mut ends) = mixer_without_declick();
    let old = pcm(constant_half, 60.0);
    let old_ptr = std::ptr::from_ref(old.as_ref());
    let item_id = TrackId::allocate();
    let segment = SegmentId::FIRST;
    let source = DeckPart::Attach {
        slot: A,
        item_id,
        pcm: old,
        segment,
    };
    send(&mut ends, When::Next, vec![source, START]);
    render(&mut mixer, 0);
    let item_id = if same_item {
        item_id
    } else {
        TrackId::allocate()
    };
    let pcm = pcm(constant_half, 60.0);
    let swap = DeckPart::Replace {
        slot: A,
        item_id,
        pcm,
        segment,
    };
    let frame = BLOCK + 100;
    let seq = send_on(&mut ends, at(frame), &[(A, None)], vec![swap, START]);
    let left = render(&mut mixer, BLOCK);
    assert!((left[99] - LEVEL).abs() < 1e-6);
    assert!((left[100] - 2.0 * LEVEL).abs() < 1e-6);
    assert!(left[100..].windows(2).all(|pair| pair[1] <= pair[0]));
    let mark = mixer
        .track(A)
        .expect("new track")
        .mark(frame_at(BLOCK * 2))
        .expect("mark");
    assert_eq!(
        mark.lane.frame,
        u64::try_from(2 * BLOCK - frame).expect("lane frame")
    );
    let replies = receipts(&mut ends);
    let (_, outcome, parts) = replies.iter().find(|(s, ..)| *s == seq).expect("replace");
    assert_applied_at(outcome, frame);
    assert!(
        matches!(parts.as_slice(), [DeckPart::Returned(Returned::Pcm { slot, pcm: old, .. }), DeckPart::Start { .. }] if *slot == A && std::ptr::eq(old.as_ref(), old_ptr))
    );
}

fn chain(mixer: &mut TestMixer, ends: &mut TestEnds, half: &'static [u8], stale: bool) -> Seq {
    let parts = pair(pcm(half, 0.005), pcm(half, 60.0));
    let basis = if stale { &[][..] } else { &BOTH[..] };
    let seq = send_on(ends, When::Next, basis, parts);
    assert!(apply_initial_batch(&mut mixer.mixer, &mut mixer.inbox.0));
    let next = [(B, Some(seq))];
    let chain = send_on(ends, When::Deferred, &next, vec![CHAIN]);
    if stale {
        let adopt = DeckPart::Adopt {
            slot: B,
            segment: SegmentId::FIRST.next(),
        };
        send_on(ends, at(10), &next, vec![adopt]);
    }
    chain
}

#[kithara::test(tokio)]
async fn a_chain_starts_its_slot_on_the_frame_after_the_end(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer_without_declick();
    let seq = chain(&mut mixer, &mut ends, constant_half, false);
    let left = render(&mut mixer, 0);
    let ended = ends
        .events
        .drain()
        .find_map(|event| match event {
            DeckEvent::Ended { slot, at } if slot == A => Some(at),
            _ => None,
        })
        .expect("first slot ends");
    let end = usize::try_from(i64::from(ended)).expect("end in block");
    assert!(left.iter().all(|sample| (sample - LEVEL).abs() < 1e-6));
    assert_applied_at(outcome_of(&receipts(&mut ends), seq), end);
    assert_eq!(state(&mixer, B), SlotState::Playing);
}

#[kithara::test(tokio)]
async fn a_chain_whose_slot_shifted_comes_back_stale(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer();
    let seq = chain(&mut mixer, &mut ends, constant_half, true);
    render(&mut mixer, 0);
    assert!(matches!(
        outcome_of(&receipts(&mut ends), seq),
        Outcome::Rejected(Rejection::Stale)
    ));
    assert_eq!(state(&mixer, B), SlotState::Stopped);
}

fn render_to_end(
    mixer: &mut TestMixer,
    ends: &mut TestEnds,
    attached: Seq,
    next: Option<SlotState>,
) {
    let first = render_frames(mixer, 0, 8);
    assert_eq!(first, [LEVEL, LEVEL, LEVEL, LEVEL, 0.0, 0.0, 0.0, 0.0]);
    assert_applied_at(outcome_of(&receipts(ends), attached), 0);
    assert_eq!(mixer.track(B).map(PlayerTrack::state), next);
    ended(mixer, ends, 4);
    assert_eq!(render_frames(mixer, 8, 4), [0.0; 4]);
    assert_eq!(state(mixer, A), SlotState::Ended);
    assert!(receipts(ends).is_empty());
    assert!(ends.events.drain().next().is_none());
}

fn resume(mixer: &mut TestMixer, ends: &mut TestEnds, seq: Seq) -> Vec<DeckPart> {
    assert_eq!(render_frames(mixer, 12, 4), [0.25; 4]);
    let mut replies = receipts(ends);
    assert_eq!(replies.len(), 1);
    let (actual, outcome, parts) = replies.pop().expect("deferred command");
    assert_eq!(actual, seq);
    assert_applied_at(&outcome, 12);
    assert!(ends.events.drain().next().is_none());
    parts
}

fn assert_continues(mixer: &mut TestMixer, ends: &mut TestEnds) {
    assert_eq!(render_frames(mixer, 16, 4), [0.25; 4]);
    assert!(receipts(ends).is_empty());
    assert!(
        ends.events
            .drain()
            .all(|event| !matches!(event, DeckEvent::Ended { .. }))
    );
}

#[kithara::test]
fn a_deferred_adopt_restarts_an_ended_slot_after_repeated_eof_observation() {
    let (mut mixer, mut ends) = mixer_without_declick();
    let spec = AudioSpec::stereo(shape().sample_rate);
    let old = SegmentId::FIRST;
    let current = old.next();
    let mut packets = PacketRing::new(spec, Duration::from_secs(1), 4);
    let audio = chunk(spec, old, 0, 0, &[LEVEL; 8]);
    packets.push(PcmPacket::Chunk(Box::new(audio)));
    let mut end = chunk(spec, old, 4, 4, &[]);
    end.meta.end_of_track = true;
    packets.push(PcmPacket::Chunk(Box::new(end)));
    let source = Box::new(packets.receiver.take().expect("receiver"));
    let parts = vec![attach(A, source), START];
    let seq = send_on(&mut ends, When::Next, &[(A, None)], parts);
    render_to_end(&mut mixer, &mut ends, seq, None);
    let next = chunk(spec, current, 100, 1_000, &[0.25; 16]);
    packets.push(PcmPacket::Chunk(Box::new(next)));
    let adopt = DeckPart::Adopt {
        slot: A,
        segment: current,
    };
    let owner = send_on(&mut ends, When::Deferred, &[(A, Some(seq))], vec![adopt]);
    let parts = resume(&mut mixer, &mut ends, owner);
    assert!(
        matches!(parts.as_slice(), [DeckPart::Adopt { slot, segment }] if *slot == A && *segment == current)
    );
    assert_eq!(state(&mixer, A), SlotState::Playing);
    let mark = mixer
        .track(A)
        .expect("restarted slot")
        .mark(frame_at(16))
        .expect("mark");
    assert_eq!(mark.session, frame_at(16));
    assert_eq!((mark.lane.segment, mark.lane.frame), (current, 104));
    assert_eq!(mark.position, spec.duration_for(1_004).expect("position"));
    assert_continues(&mut mixer, &mut ends);
}

#[kithara::test]
fn a_late_chain_enters_after_repeated_eof_observation() {
    let (mut mixer, mut ends) = mixer_without_declick();
    let a = pcm_samples(1.0, &[LEVEL; 8], true);
    let b = pcm_samples(1.0, &[0.25; 32], false);
    let seq = send_on(&mut ends, When::Next, &BOTH, pair(a, b));
    render_to_end(&mut mixer, &mut ends, seq, Some(SlotState::Stopped));
    assert_eq!(state(&mixer, B), SlotState::Stopped);
    let basis = [(A, Some(seq)), (B, Some(seq))];
    let owner = send_on(&mut ends, When::Deferred, &basis, vec![CHAIN]);
    let parts = resume(&mut mixer, &mut ends, owner);
    assert!(matches!(parts.as_slice(), [DeckPart::Chain { from, to }] if *from == A && *to == B));
    assert_eq!(state(&mixer, A), SlotState::Ended);
    assert_eq!(state(&mixer, B), SlotState::Playing);
    assert_continues(&mut mixer, &mut ends);
}
