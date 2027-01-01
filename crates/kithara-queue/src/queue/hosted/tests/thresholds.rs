use kithara_render::bridge::{CurveShape, ParameterKnot, SlotGainProgram};

use super::{
    super::PlayError, Duration, Player, QueueCommand, SessionFrame, SlotState, THRESHOLD_BLOCK,
    THRESHOLD_ITEM, ThresholdRig, ToPrimitive, WorkerOwner, kithara, mock, worker_owner,
};

#[kithara::test(tokio)]
async fn late_manual_slot_gain_uses_program_admission_without_revoking_it(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut rig = ThresholdRig::playing(&worker_owner.0, 10.0, 0.0, 3.5, None).await;
    let baseline = rig.read(1024).await[0][1023];
    assert_ne!(baseline, 0.0);
    let lead = i64::try_from(THRESHOLD_BLOCK).expect("delivery lead");
    let start = SessionFrame::new(rig.frame + lead);
    let end = SessionFrame::new(i64::from(start) + 2 * lead);
    let program = SlotGainProgram::new(vec![
        ParameterKnot::new(start, 1.0, CurveShape::LINEAR).expect("unity knot"),
        ParameterKnot::new(end, 0.5, CurveShape::HOLD).expect("program endpoint"),
    ])
    .expect("bounded gain program");
    let schedule = |rig: &mut ThresholdRig, program| {
        let command = QueueCommand::GainProgram {
            item: THRESHOLD_ITEM,
            program,
        };
        rig.pass(|queue, out| Player::apply(queue, command, out))
    };
    schedule(&mut rig, program).expect("program admitted");

    let started = rig.read(THRESHOLD_BLOCK + 1).await;
    assert_eq!(started[0][THRESHOLD_BLOCK].to_bits(), baseline.to_bits());
    assert_eq!(started[1][THRESHOLD_BLOCK].to_bits(), baseline.to_bits());
    let seq = rig.slot().output.program().expect("running gain program");
    for at in [rig.frame - 1, rig.frame + lead - 1] {
        let late = SlotGainProgram::manual(SessionFrame::new(at), 0.25).expect("manual gain");
        assert!(matches!(schedule(&mut rig, late), Err(PlayError::Late)));
    }
    let output = rig.slot().output;
    assert_eq!(output.program(), Some(seq));
    assert_eq!(output.gain(), 1.0);
    let mixer = rig.mixer.as_mut().expect("real mixer");
    assert!(mixer.ring.receipt().is_none());

    let first_frame = rig.frame;
    let pcm = rig.read(16).await;
    for (index, (&left, &right)) in pcm[0].iter().zip(&pcm[1]).enumerate() {
        let offset =
            first_frame + i64::try_from(index).expect("small frame offset") - i64::from(start);
        let time = offset.to_f64().expect("bounded program offset")
            / (2 * lead).to_f64().expect("program span");
        let gain = (1.0 + (0.5 - 1.0) * time)
            .to_f32()
            .expect("bounded program gain");
        assert_eq!(left.to_bits(), (baseline * gain).to_bits());
        assert_eq!(right.to_bits(), (baseline * gain).to_bits());
    }

    let reachable = SessionFrame::new(rig.frame + lead);
    let manual = SlotGainProgram::manual(reachable, 0.75).expect("bounded manual gain");
    let owner = schedule(&mut rig, manual)
        .expect("reachable manual gain")
        .expect("scheduled write");
    rig.read(THRESHOLD_BLOCK + 1).await;
    let output = rig.slot().output;
    assert_eq!(output.authority(), Some(owner));
    assert_eq!(output.program(), None);
}

#[kithara::test(tokio)]
async fn handover_emits_once_when_position_crosses_fade_threshold(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut rig = ThresholdRig::playing(&worker_owner.0, 10.0, 0.2, 3.5, None).await;
    rig.seek(9.79).await;
    rig.until(4, false).await;
    assert_eq!(rig.handovers, 1);
    assert_eq!(rig.ends, 0);
    rig.read(THRESHOLD_BLOCK).await;
    assert_eq!(rig.handovers, 1);
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn prefetch_fires_before_handover(#[by_ref] worker_owner: &WorkerOwner) {
    for (duration, lead, seek) in [(10.0, 2.0, Some(8.5)), (0.5, 5.0, None)] {
        hang_tick!();
        let mut rig = ThresholdRig::playing(&worker_owner.0, duration, 0.0, lead, None).await;
        if let Some(position) = seek {
            rig.seek(position).await;
        }
        rig.read(THRESHOLD_BLOCK).await;
        hang_reset!();
        assert_eq!(rig.prefetches, 1);
        assert_eq!(rig.handovers, 0);
    }
}

#[kithara::test(tokio)]
async fn handover_fires_after_prefetch_when_position_reaches_fade_threshold(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut rig = ThresholdRig::playing(&worker_owner.0, 10.0, 0.2, 2.0, None).await;
    rig.seek(8.5).await;
    rig.read(THRESHOLD_BLOCK).await;
    assert_eq!(rig.prefetches, 1);
    assert_eq!(rig.handovers, 0);
    rig.seek(9.79).await;
    rig.until(4, false).await;
    assert_eq!(rig.handovers, 1);
    let events = rig.order.into_iter().filter(|event| *event != "eof");
    assert!(events.eq(["prefetch", "handover"]));
}

#[kithara::test(tokio)]
async fn prefetch_and_handover_both_fire_when_thresholds_coincide(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut rig = ThresholdRig::playing(&worker_owner.0, 10.0, 0.2, 0.0, None).await;
    rig.seek(5.0).await;
    rig.read(THRESHOLD_BLOCK).await;
    assert_eq!(rig.prefetches, 0);
    assert_eq!(rig.handovers, 0);
    rig.seek(9.79).await;
    rig.until(4, false).await;
    assert_eq!(rig.prefetches, 1, "prefetch must fire exactly once");
    assert_eq!(rig.handovers, 1, "handover must fire exactly once");
}

#[kithara::test(tokio)]
async fn handover_backstops_eof_when_threshold_was_not_reached_earlier(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut rig = ThresholdRig::playing(&worker_owner.0, 0.01, 0.0, 3.5, None).await;
    rig.read(THRESHOLD_BLOCK).await;
    let slot = rig.slot();
    assert_eq!(slot.state, SlotState::Ended);
    let frames = slot.position * f64::from(mock::SAMPLE_RATE.get());
    assert_eq!(frames.round().to_usize(), Some(441));
    assert!(frames < THRESHOLD_BLOCK.to_f64().expect("block size"));
    assert_eq!(rig.handovers, 1);
    assert_eq!(rig.ends, 1);
}

#[kithara::test(tokio)]
async fn handover_is_not_duplicated_at_eof_after_early_trigger(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut rig = ThresholdRig::playing(&worker_owner.0, 5.0, 0.2, 3.5, None).await;
    rig.until(600, true).await;
    assert_eq!(rig.handovers, 1);
    assert_eq!(rig.ends, 1);
    assert_eq!(rig.order, ["prefetch", "handover", "eof"]);
}
