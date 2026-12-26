use kithara_command::{Outcome, Rejection, Seq};
use kithara_platform::sync::Arc;
use kithara_sampler::{
    Command, Direction, Refusal, SampleBacking, SlotConfig, SlotId, Start, VoiceId, Voices,
};
use kithara_signal::SessionFrame;
use kithara_test_utils::kithara;

use super::support::{RAMP, Rig, applied_at, bits, config, hz, mono_clip};

pub(super) fn refused(reason: Refusal) -> Outcome<Voices> {
    Outcome::Rejected(Rejection::Refused(reason))
}

pub(super) fn play<F: FnOnce(Start) -> Start>(
    rig: &mut Rig,
    at: i64,
    slot: usize,
    f: F,
) -> (VoiceId, Seq) {
    rig.control
        .trigger_at(
            &rig.applied,
            SessionFrame::new(at),
            f(Start::new(SlotId(slot))),
        )
        .expect("trigger")
}

fn once<F: FnOnce(Start) -> Start>(slot: usize, f: F, pcm: &[f32]) {
    let mut rig = Rig::new(config(4, 16, 64));
    let (_, s) = play(&mut rig, 0, slot, f);
    assert_eq!(rig.render(pcm.len()), pcm);
    assert_eq!(rig.outcomes(), [(s, applied_at(0))]);
}

#[kithara::test]
fn voice_playback_capacity_and_ratio_match_the_readme() {
    let pad = |h: &[f32], n| {
        let mut o = h.to_vec();
        o.resize(n, 0.0);
        o
    };
    let a = applied_at;
    let rev_span = |s: Start| s.with_direction(Direction::Reverse).with_loop(2..5);
    let half = [
        1.0, 1.375, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5, 6.0, 6.5, 7.0, 7.5, 8.0, 8.125, 0.0,
        0.0, 0.0, 0.0,
    ];
    let ramp = pad(&RAMP, 16);
    let mut busy = Rig::new(config(1, 16, 64));
    let (_, q0) = play(&mut busy, 0, 0, |s| s);
    let (_, q2) = play(&mut busy, 2, 0, |s| s);
    let (_, q7) = play(&mut busy, 7, 0, |s| s);
    let v = || refused(Refusal::Voices);
    assert_eq!(busy.render(16), ramp);
    assert_eq!(busy.outcomes(), [(q0, a(0)), (q2, v()), (q7, v())]);
    let mut free = Rig::new(config(1, 16, 64));
    let (_, q0) = play(&mut free, 0, 0, |s| s);
    assert_eq!(free.render(8), ramp[..8]);
    let (_, q8) = play(&mut free, 8, 0, |s| s);
    assert_eq!(free.render(8), ramp[..8]);
    assert_eq!(free.outcomes(), [(q0, a(0)), (q8, a(8))]);
    let rev = pad(&[6.0, 5.0, 4.0, 3.0], 8);
    once(1, |s| s.with_direction(Direction::Reverse), &rev);
    let fl = [1.0, 2.0, 3.0, 4.0, 5.0, 3.0, 4.0, 5.0, 3.0, 4.0];
    let rl = [8.0, 7.0, 6.0, 5.0, 4.0, 3.0, 5.0, 4.0, 3.0, 5.0];
    once(0, |s| s.with_loop(2..5), &fl);
    once(0, rev_span, &rl);
    once(0, |s| s.with_rate(2.0), &pad(&[1.0, 3.0, 5.0, 7.0], 8));
    once(0, |s| s.with_rate(0.5), &half);
    let mut rig = Rig::new(config(4, 16, 64));
    let (voice, s0) = play(&mut rig, 0, 0, |s| s);
    let sg = rig.at(2, vec![Command::Gain { voice, gain: 0.5 }]);
    let g_want = pad(&[1.0, 2.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0], 16);
    assert_eq!(rig.render(16), g_want);
    assert_eq!(rig.outcomes(), [(s0, a(0)), (sg, a(2))]);
    let mut rig = Rig::new(config(4, 16, 64));
    let (v1, s0) = play(&mut rig, 0, 0, |s| s);
    let st = rig.at(3, vec![Command::Stop(v1)]);
    assert_eq!(rig.render(8), pad(&[1.0, 2.0, 3.0], 8));
    assert_eq!(rig.outcomes(), [(s0, a(0)), (st, a(3))]);
    let mut rig = Rig::new(config(4, 16, 64));
    let (_, q0) = play(&mut rig, 0, 0, |s| s);
    let (_, q1) = play(&mut rig, 1, 1, |s| s);
    let o_want = pad(&[1.0, 5.0, 7.0, 9.0, 11.0, 6.0, 7.0, 8.0], 16);
    assert_eq!(rig.render(16), o_want);
    assert_eq!(rig.outcomes(), [(q0, a(0)), (q1, a(1))]);
    let mut rig = Rig::with_clip(config(4, 16, 64), mono_clip(&RAMP, hz(24_000)));
    let (_, sq) = play(&mut rig, 0, 0, |s| s);
    assert_eq!(rig.render(20), half);
    assert_eq!(rig.outcomes(), [(sq, a(0))]);
}

#[kithara::test]
fn fractional_taps_follow_the_lead_in_then_wrap_inside_the_loop() {
    for (direction, expected) in [
        (Direction::Forward, [3.5, 4.5, 4.375, 3.125, 4.5, 4.375]),
        (Direction::Reverse, [5.5, 4.5, 3.125, 4.375, 4.5, 3.125]),
    ] {
        let mut rig = Rig::new(config(1, 16, 64));
        play(&mut rig, 0, 0, |s| {
            s.with_direction(direction).with_loop(2..5).with_rate(0.5)
        });
        let out = rig.render_blocks(&[10, 6]);
        assert_eq!(
            [out[5], out[7], out[9], out[11], out[13], out[15]],
            expected
        );
    }
}

#[kithara::test]
fn stale_bounds_partition_and_rebind_match_the_readme() {
    let a = applied_at;
    let rev_span = |s: Start| s.with_direction(Direction::Reverse).with_loop(2..5);
    let lp = |voice, s| Command::Loop {
        voice,
        span: Some(s),
    };
    let mut rig = Rig::new(config(1, 16, 64));
    let (v1, q0) = play(&mut rig, 0, 1, |s| s);
    let (_, q6) = play(&mut rig, 6, 0, |s| s);
    let st = rig.at(7, vec![Command::Stop(v1)]);
    let mut want = vec![3.0, 4.0, 5.0, 6.0, 0.0, 0.0, 1.0, 2.0];
    want.extend([3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 0.0, 0.0]);
    let unk = refused(Refusal::Unknown(v1));
    assert_eq!(rig.render(16), want);
    assert_eq!(rig.outcomes(), [(q0, a(0)), (q6, a(6)), (st, unk)]);
    let mut rig = Rig::new(config(4, 16, 64));
    let past = rig.clip.slice(6..9).expect_err("region past the clip");
    let empty = rig.clip.slice(3..3).expect_err("empty region");
    assert_eq!((past.start(), past.end(), past.frames()), (6, 9, 8));
    assert_eq!((empty.start(), empty.end(), empty.frames()), (3, 3, 8));
    let (v, s0) = play(&mut rig, 0, 1, |s| s);
    let (pe, vc) = (rig.at(1, vec![lp(v, 3..5)]), rig.at(2, vec![lp(v, 2..2)]));
    let bs = || refused(Refusal::Span(v));
    assert_eq!(rig.render(8), [3.0, 4.0, 5.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(rig.outcomes(), [(s0, a(0)), (pe, bs()), (vc, bs())]);
    let (mut whole, mut parts) = (Rig::new(config(4, 16, 64)), Rig::new(config(4, 16, 64)));
    for r in [&mut whole, &mut parts] {
        play(r, 0, 0, |s| s.with_loop(2..5));
        play(r, 1, 0, rev_span);
        play(r, 2, 0, |s| s.with_rate(0.5));
        play(r, 3, 1, |s| s);
    }
    let (one, many) = (whole.render(32), parts.render_blocks(&[3, 5, 1, 7, 16]));
    assert!(bits(&one) == bits(&many) && one.iter().any(|s| *s != 0.0));
    let mut rig = Rig::new(config(4, 16, 64));
    let (_, s0) = play(&mut rig, 0, 0, |s| s);
    let backing = Some(rig.clip.slice(0..8).expect("whole clip").into());
    let slot = SlotId(0);
    let bind = rig.at(4, vec![Command::Bind { slot, backing }]);
    assert_eq!(rig.render(8), [1.0, 2.0, 3.0, 4.0, 0.0, 0.0, 0.0, 0.0]);
    let mut receipts = rig
        .control
        .receipts()
        .filter(|r| r.seq() == s0 || r.seq() == bind);
    let first = receipts.next().expect("start");
    assert_eq!((first.seq(), first.outcome()), (s0, &a(0)));
    let last = receipts.next().expect("rebind");
    assert_eq!((last.seq(), last.outcome()), (bind, &a(4)));
    let returned = last.commands().iter().find_map(|command| match command {
        Command::Bind { backing, .. } => backing.as_ref().map(SlotConfig::backing),
        _ => None,
    });
    let Some(SampleBacking::Resident(old)) = returned else {
        panic!("missing retired slice");
    };
    assert_eq!(old.region(), 0..8);
    assert!(Arc::ptr_eq(old.clip().pcm(), rig.clip.pcm()));
}
