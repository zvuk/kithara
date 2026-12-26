use kithara_command::{Outcome, Rejection, When};
use kithara_sampler::{Command, Refusal, SlotId, Start, SubmitError};
use kithara_signal::SessionFrame;
use kithara_test_utils::kithara;

use super::{
    support::{Rig, applied_at, config, output},
    voices::{play, refused},
};

fn rig4() -> Rig {
    Rig::new(config(4, 16, 16))
}

fn at(frame: i64) -> When<SessionFrame> {
    When::At(SessionFrame::new(frame))
}

#[kithara::test]
fn onset_late_horizon_and_channel_refill_contracts() {
    let mut rig = rig4();
    let id = rig.control.voice().expect("generation");
    let seq = rig.next(vec![Command::Start(Start::new(id, SlotId(1)))]);
    assert_eq!(rig.render(4), [3.0, 4.0, 5.0, 6.0]);
    assert_eq!(rig.outcomes(), [(seq, applied_at(0))]);
    let old = output(0, 0, 0);
    let late = rig.control.submit(&rig.applied, at(2), vec![]);
    assert!(matches!(late, Err(SubmitError::Late { .. })));
    assert_eq!(rig.render(4), [0.0; 4]);
    let seq = rig
        .control
        .submit(&old, at(4), vec![])
        .expect("stale snapshot");
    assert_eq!(rig.render(4), [0.0; 4]);
    assert_eq!(rig.outcomes(), [(seq, Outcome::Rejected(Rejection::Late))]);
    let mut rig = rig4();
    play(&mut rig, 15, 1, |s| s);
    let err = rig
        .control
        .submit(&old, at(16), vec![])
        .expect_err("outside horizon");
    assert!(matches!(err, SubmitError::Horizon { limit, .. } if limit == SessionFrame::new(16)));
    assert_eq!(rig.render(15), [0.0; 15]);
    play(&mut rig, 16, 1, |s| s);
    assert_eq!(rig.render(2), [3.0, 7.0]);
    let mut rig = Rig::new(config(1, 2, 64));
    rig.render(4);
    assert!(rig.outcomes().is_empty());
    let (first, second) = (rig.next(Vec::new()), rig.next(Vec::new()));
    let full = rig.control.submit(&rig.applied, When::Next, vec![]);
    assert!(matches!(full, Err(SubmitError::Full(_))));
    assert_eq!(rig.render(4), [0.0; 4]);
    assert_eq!(
        rig.outcomes(),
        [(first, applied_at(4)), (second, applied_at(4))]
    );
    assert_eq!(rig.control.available(), 2);
}

#[kithara::test]
fn cancel_and_same_frame_order_contracts() {
    let mut rig = rig4();
    let (_, began) = play(&mut rig, 8, 0, |s| s);
    let cancel = rig.next(vec![Command::Cancel(began)]);
    assert_eq!(rig.render(16), [0.0; 16]);
    let stale = Outcome::Rejected(Rejection::Stale);
    assert_eq!(rig.outcomes(), [(began, stale), (cancel, applied_at(0))]);
    let mut rig = rig4();
    let (voice, began) = play(&mut rig, 4, 1, |s| s);
    let stopped = rig.at(4, vec![Command::Stop(voice)]);
    assert_eq!(rig.render_blocks(&[4, 4]), [0.0; 8]);
    assert_eq!(
        rig.outcomes(),
        [(began, applied_at(4)), (stopped, applied_at(4))]
    );
    let mut rig = rig4();
    let voice = rig.control.voice().expect("generation");
    let stopped = rig.at(4, vec![Command::Stop(voice)]);
    let began = rig.at(4, vec![Command::Start(Start::new(voice, SlotId(1)))]);
    assert_eq!(
        rig.render_blocks(&[4, 4]),
        [0.0, 0.0, 0.0, 0.0, 3.0, 4.0, 5.0, 6.0]
    );
    let unknown = refused(Refusal::Unknown(voice));
    assert_eq!(rig.outcomes(), [(stopped, unknown), (began, applied_at(4))]);
}

#[kithara::test]
fn refused_unbind_restores_the_voice_and_the_slot() {
    let mut rig = rig4();
    let (id, _) = play(&mut rig, 0, 1, |s| s);
    let unbind = Command::Bind {
        slot: SlotId(1),
        backing: None,
    };
    let seq = rig.at(1, vec![unbind, Command::Stop(id)]);
    assert_eq!(rig.render(4), [3.0, 4.0, 5.0, 6.0]);
    assert_eq!(
        rig.outcomes().pop(),
        Some((seq, refused(Refusal::Unknown(id))))
    );
}

#[kithara::test]
fn only_standalone_immediate_cancellation_can_replace_work() {
    let mut rig = rig4();
    let (_, seq) = play(&mut rig, 1, 1, |s| s);
    let stop = Command::Stop(rig.control.voice().expect("generation"));
    let cancel = || Command::Cancel(seq);
    let at = When::At(SessionFrame::new(2));
    for (when, batch) in [(at, vec![cancel()]), (When::Next, vec![cancel(), stop])] {
        let result = rig.control.submit(&output(0, 0, 0), when, batch);
        assert!(matches!(result, Err(SubmitError::Cancel(_))));
    }
    assert_eq!(rig.render(2), [0.0, 3.0]);
    let first = rig.next(vec![cancel()]);
    let second = rig.next(vec![Command::Cancel(first)]);
    assert_eq!(rig.render(2), [4.0, 5.0]);
    assert_eq!(
        rig.outcomes(),
        [
            (seq, applied_at(1)),
            (first, applied_at(2)),
            (second, applied_at(2))
        ]
    );
}

#[kithara::test]
fn timed_epoch_survives_submission_and_first_block_races() {
    for (before, after) in [(0, 0), (0, 1), (1, 0)] {
        let mut rig = rig4();
        rig.epoch = 1;
        let old = rig.applied.clone();
        if before > 0 {
            rig.render(before);
        }
        let id = rig.control.voice().expect("generation");
        let cmd = Command::Start(Start::new(id, SlotId(0)));
        let seq = rig
            .control
            .submit(&old, at(1), vec![cmd])
            .expect("in horizon");
        if after > 0 {
            assert_eq!(rig.render(after), [0.0]);
        }
        assert_eq!(rig.render(2), [0.0; 2]);
        assert_eq!(rig.outcomes(), [(seq, refused(Refusal::Epoch))]);
    }
}

#[kithara::test]
fn voice_generation_cannot_restart_after_stop() {
    let mut rig = rig4();
    let id = rig.control.voice().expect("generation");
    let trigger = || vec![Command::Start(Start::new(id, SlotId(0)))];
    rig.next(trigger());
    rig.at(1, vec![Command::Stop(id)]);
    let stale = rig.at(3, vec![Command::Stop(id)]);
    assert_eq!(rig.render(2), [1.0, 0.0]);
    let now = rig.applied.clone();
    assert!(matches!(
        rig.control.submit(&now, When::Next, trigger()),
        Err(SubmitError::Generation(_))
    ));
    play(&mut rig, 2, 1, |s| s);
    assert_eq!(rig.render(2), [3.0, 4.0]);
    let refusal = refused(Refusal::Unknown(id));
    assert_eq!(rig.outcomes().pop(), Some((stale, refusal)));
}
