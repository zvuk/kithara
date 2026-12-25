use kithara_command::{Outcome, Rejection, Seq, When};
use kithara_sampler::{Command, Refusal, SlotId, Start, SubmitError};
use kithara_signal::SessionFrame;
use kithara_test_utils::kithara;

use super::support::{Rig, applied_at, config, output};

fn start(rig: &mut Rig, slot: usize) -> Vec<Command> {
    vec![Command::Start(Start::new(
        rig.control.voice(),
        SlotId(slot),
    ))]
}

fn rig4() -> Rig {
    Rig::new(config(4, 16, 16))
}

fn submit_at(rig: &mut Rig, frame: i64, slot: usize) -> Result<Seq, SubmitError> {
    let (applied, cmds) = (rig.applied().clone(), start(rig, slot));
    rig.control
        .submit(&applied, When::At(SessionFrame::new(frame)), cmds)
}

#[kithara::test]
fn onset_late_horizon_and_channel_refill_contracts() {
    let mut rig = rig4();
    let seq = rig.next(start(&mut rig, 1));
    assert_eq!(rig.render(4), vec![3.0, 4.0, 5.0, 6.0]);
    assert_eq!(rig.outcomes(), vec![(seq, applied_at(0))]);
    let mut rig = rig4();
    let seq = rig.at(4, start(&mut rig, 1));
    assert_eq!(
        rig.render_blocks(&[4, 4]),
        [0.0, 0.0, 0.0, 0.0, 3.0, 4.0, 5.0, 6.0]
    );
    assert_eq!(rig.outcomes(), vec![(seq, applied_at(4))]);
    let mut rig = rig4();
    rig.render(4);
    assert!(matches!(
        submit_at(&mut rig, 2, 1),
        Err(SubmitError::Late { .. })
    ));
    let mut rig = rig4();
    assert_eq!(rig.render(8), vec![0.0; 8]);
    let cmds = start(&mut rig, 1);
    let seq = rig
        .control
        .submit(&output(0, 0, 0), When::At(SessionFrame::new(4)), cmds)
        .expect("invariant: stale snapshot admits At(4)");
    assert_eq!(rig.render(4), vec![0.0; 4]);
    assert_eq!(
        rig.outcomes(),
        vec![(seq, Outcome::Rejected(Rejection::Late))]
    );
    let mut rig = rig4();
    submit_at(&mut rig, 15, 1).expect("invariant: At(15) inside horizon");
    let err = submit_at(&mut rig, 16, 1).expect_err("invariant: At(16) past horizon");
    assert!(matches!(err, SubmitError::Horizon { limit, .. } if limit == SessionFrame::new(16)));
    let mut rig = Rig::new(config(1, 2, 64));
    rig.render(4);
    assert!(rig.outcomes().is_empty());
    let (first, second) = (rig.next(Vec::new()), rig.next(Vec::new()));
    let applied = rig.applied().clone();
    assert!(matches!(
        rig.control.submit(&applied, When::Next, Vec::new()),
        Err(SubmitError::Full(_))
    ));
    rig.render(4);
    assert_eq!(
        rig.outcomes(),
        vec![(first, applied_at(4)), (second, applied_at(4))]
    );
    assert_eq!(rig.control.available(), 2);
}

#[kithara::test]
fn cancel_epoch_and_same_frame_order_contracts() {
    let mut rig = rig4();
    let began = rig.at(8, start(&mut rig, 0));
    let cancel = rig.next(vec![Command::Cancel(began)]);
    assert_eq!(rig.render(16), vec![0.0; 16]);
    assert_eq!(
        rig.outcomes(),
        vec![
            (began, Outcome::Rejected(Rejection::Stale)),
            (cancel, applied_at(0)),
        ]
    );
    let mut rig = rig4();
    let seq = rig.at(8, start(&mut rig, 0));
    assert_eq!(rig.render(4), vec![0.0; 4]);
    rig.set_epoch(1);
    assert_eq!(rig.render(8), vec![0.0; 8]);
    assert_eq!(
        rig.outcomes(),
        vec![(seq, Outcome::Rejected(Rejection::Refused(Refusal::Epoch)))]
    );
    let mut rig = rig4();
    let voice = rig.control.voice();
    let began = rig.at(4, vec![Command::Start(Start::new(voice, SlotId(1)))]);
    let stopped = rig.at(4, vec![Command::Stop(voice)]);
    assert_eq!(rig.render_blocks(&[4, 4]), vec![0.0; 8]);
    assert_eq!(
        rig.outcomes(),
        vec![(began, applied_at(4)), (stopped, applied_at(4))]
    );
    let mut rig = rig4();
    let voice = rig.control.voice();
    let stopped = rig.at(4, vec![Command::Stop(voice)]);
    let began = rig.at(4, vec![Command::Start(Start::new(voice, SlotId(1)))]);
    assert_eq!(
        rig.render_blocks(&[4, 4]),
        [0.0, 0.0, 0.0, 0.0, 3.0, 4.0, 5.0, 6.0]
    );
    let unknown = Outcome::Rejected(Rejection::Refused(Refusal::Unknown(voice)));
    assert_eq!(
        rig.outcomes(),
        vec![(stopped, unknown), (began, applied_at(4))]
    );
}
