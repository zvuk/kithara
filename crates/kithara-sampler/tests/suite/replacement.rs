use kithara_command::Seq;
use kithara_platform::time::Duration;
use kithara_sampler::{
    Adsr, AppliedVoice, Command, Refusal, SamplerReceipt, SlotId, Start, VoiceId,
};
use kithara_signal::SessionFrame;
use kithara_test_utils::kithara;

use super::{
    support::{RATE, Rig, applied_at, bits, config, hz, mono_clip},
    voices::{play, refused},
};

const STAGE: Duration = Duration::from_nanos(83_333);
const ATTACK_DECAY: [f32; 8] = [0.25, 0.5, 0.75, 1.0, 0.875, 0.75, 0.625, 0.5];
const RELEASE_MIX: [f32; 8] = [1.375, 1.25, 1.125, 1.0, 1.0, 1.0, 1.0, 1.0];

fn held() -> Adsr {
    Adsr::builder()
        .attack(STAGE)
        .decay(STAGE)
        .sustain(0.5)
        .release(STAGE)
        .build()
}

fn ones(voices: usize) -> Rig {
    Rig::with_clip(config(voices, 16, 64), mono_clip(&[1.0; 32], hz(RATE)))
}

fn token(rig: &mut Rig, seq: Seq, id: VoiceId) -> AppliedVoice {
    let receipt = take(rig, seq);
    receipt.started(id).expect("applied start")
}

fn replace(rig: &mut Rig, at: i64, slot: usize, old: AppliedVoice) -> (VoiceId, Seq) {
    let mut batch = rig.control.batch();
    let new_id = batch
        .start_replacing(Start::new(SlotId(slot)), old)
        .expect("pair");
    let seq = batch
        .submit_at(&rig.applied, SessionFrame::new(at))
        .expect("replace");
    (new_id, seq)
}

fn take(rig: &mut Rig, seq: Seq) -> SamplerReceipt {
    rig.control
        .receipts()
        .find(|receipt| receipt.seq() == seq)
        .expect("receipt")
}

#[kithara::test]
fn live_nonzero_release_mixes_the_old_tail_with_the_new_attack() {
    let mut rig = ones(2);
    let (old_id, start) = play(&mut rig, 0, 0, |s| s.with_adsr(held()));
    assert_eq!(rig.render(8), ATTACK_DECAY);
    let old = token(&mut rig, start, old_id);
    let (new_id, seq) = replace(&mut rig, 8, 0, old);
    assert_eq!(rig.render(8), RELEASE_MIX);
    let receipt = take(&mut rig, seq);
    assert_eq!(receipt.outcome(), &applied_at(8));
    assert!(receipt.started(new_id).is_some());
    assert!(receipt.skipped_releases().next().is_none());
}

#[kithara::test]
fn same_slot_bystander_continues_when_the_named_voice_is_replaced() {
    let mut rig = Rig::new(config(3, 16, 64));
    let (old_id, start) = play(&mut rig, 0, 0, |s| s);
    play(&mut rig, 1, 0, |s| s);
    assert_eq!(rig.render(4), [1.0, 3.0, 5.0, 7.0]);
    let old = token(&mut rig, start, old_id);
    let (new_id, seq) = replace(&mut rig, 4, 1, old);
    assert_eq!(rig.render(4), [7.0, 9.0, 11.0, 13.0]);
    let receipt = take(&mut rig, seq);
    assert_eq!(receipt.outcome(), &applied_at(4));
    assert!(receipt.started(new_id).is_some());
    assert!(receipt.skipped_releases().next().is_none());
}

#[kithara::test]
fn full_pool_refuses_replacement_and_keeps_the_live_voice() {
    let mut rig = Rig::new(config(1, 16, 64));
    let (old_id, start) = play(&mut rig, 0, 0, |s| s.with_adsr(held()).with_gain(0.5));
    assert_eq!(rig.render(4), [0.125, 0.5, 1.125, 2.0]);
    let old = token(&mut rig, start, old_id);
    let (new_id, seq) = replace(&mut rig, 4, 0, old);
    assert_eq!(rig.render(4), [2.1875, 2.25, 2.1875, 2.0]);
    let receipt = take(&mut rig, seq);
    assert_eq!(receipt.outcome(), &refused(Refusal::Voices));
    assert!(receipt.started(new_id).is_none());
    assert!(receipt.skipped_releases().next().is_none());
}

#[kithara::test]
fn voice_ends_one_frame_before_or_at_the_scheduled_attack() {
    for (frame, expected) in [(4, [1.0, 2.0, 3.0]), (5, [0.0, 1.0, 2.0])] {
        let mut rig = Rig::new(config(1, 16, 64));
        let (old_id, start) = play(&mut rig, 0, 1, |s| s);
        assert_eq!(rig.render(1), [3.0]);
        let old = token(&mut rig, start, old_id);
        let (new_id, seq) = replace(&mut rig, frame, 0, old);
        assert_eq!(rig.render(3), [4.0, 5.0, 6.0]);
        assert_eq!(rig.render(3), expected);
        let receipt = take(&mut rig, seq);
        assert_eq!(receipt.outcome(), &applied_at(frame));
        assert!(receipt.started(new_id).is_some());
        assert!(receipt.skipped_releases().eq([old_id]));
    }
}

#[kithara::test]
fn slot_reused_by_bystander_keeps_the_new_occupant() {
    let mut rig = Rig::new(config(2, 16, 64));
    let (old_id, start) = play(&mut rig, 0, 1, |s| s);
    assert_eq!(rig.render(4), [3.0, 4.0, 5.0, 6.0]);
    let old = token(&mut rig, start, old_id);
    play(&mut rig, 4, 1, |s| s);
    let (new_id, seq) = replace(&mut rig, 5, 0, old);
    assert_eq!(rig.render(4), [3.0, 5.0, 7.0, 9.0]);
    let receipt = take(&mut rig, seq);
    assert_eq!(receipt.outcome(), &applied_at(5));
    assert!(receipt.started(new_id).is_some());
    assert!(receipt.skipped_releases().eq([old_id]));
}

#[kithara::test]
fn stale_release_cannot_change_the_new_occupant() {
    let mut rig = Rig::new(config(1, 16, 64));
    let (old, _) = play(&mut rig, 0, 1, |s| s);
    play(&mut rig, 4, 0, |s| s);
    let stale = rig.at(5, vec![Command::Release(old)]);
    assert_eq!(rig.render(8), [3.0, 4.0, 5.0, 6.0, 1.0, 2.0, 3.0, 4.0]);
    assert_eq!(
        take(&mut rig, stale).outcome(),
        &refused(Refusal::Unknown(old))
    );
}

#[kithara::test]
fn replacement_pcm_is_partition_invariant() {
    let run = |sizes: &[usize]| {
        let mut rig = ones(2);
        let (old_id, start) = play(&mut rig, 0, 0, |s| s.with_adsr(held()));
        let head = rig.render(8);
        let old = token(&mut rig, start, old_id);
        replace(&mut rig, 8, 0, old);
        let mut pcm = head;
        pcm.extend(rig.render_blocks(sizes));
        pcm
    };
    let one = run(&[16]);
    let many = run(&[3, 5, 1, 7]);
    assert!(bits(&one) == bits(&many) && one.iter().any(|sample| *sample != 0.0));
    assert_eq!(&one[..8], &ATTACK_DECAY);
    assert_eq!(&one[8..16], &RELEASE_MIX);
}
