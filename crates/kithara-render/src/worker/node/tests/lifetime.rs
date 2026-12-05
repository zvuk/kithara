use kithara_command::{Outcome, Publication, PublicationState, Rejection};
use kithara_sync::SpeedCurve;

use super::{
    admission::{at, capture, samples, source, speed},
    *,
};

#[kithara::test(tokio)]
#[case::before_second_vote(false)]
#[case::after_second_vote(true)]
async fn retiring_worker_returns_its_vote_without_changing_peer_pcm(#[case] ready: bool) {
    let target = at(256);
    let through = 1024;
    let (mut control, mut control_rx, _control_lane) = prepared_node(source(), 1, 1).await;
    let control = capture(&mut control, &mut control_rx, through);
    let (mut node, mut receiver, mut lane) = prepared_node(source(), 1, 1).await;
    let mut output = capture(&mut node, &mut receiver, 128);
    let (mut retiring, mut retiring_rx, mut retiring_lane) = prepared_node(source(), 1, 1).await;
    let _ = capture(&mut retiring, &mut retiring_rx, 128);
    let credits = (lane.available(), retiring_lane.available());
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("unique votes");
    let seq = lane
        .propose(target, speed(2.0), first)
        .expect("first proposal");
    let retired_seq = retiring_lane
        .propose(target, speed(2.0), second)
        .expect("retiring proposal");
    node.synchronize().expect("first worker prepares");
    if ready {
        retiring.synchronize().expect("second worker prepares");
    }
    assert_eq!(
        owner.state(),
        if ready {
            PublicationState::Ready
        } else {
            PublicationState::Preparing
        }
    );
    assert_eq!(node.source.cursor(), at(128));
    assert_eq!(retiring.source.cursor(), at(128));
    assert!(lane.receipts().next().is_none());
    assert!(retiring_lane.receipts().next().is_none());

    drop(retiring);
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    node.synchronize().expect("peer observes retirement");
    assert_eq!(node.source.cursor(), at(128));

    let receipt = retiring_lane.receipts().next().expect("retired custody");
    assert_eq!(receipt.seq(), retired_seq);
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Unanswered)
    ));
    let (_, returned) = receipt.into();
    assert!(matches!(
        returned.commands.as_slice(),
        [LaneCommand::SetSpeed(SpeedCurve::Constant(2.0))]
    ));
    let receipt = lane.receipts().next().expect("peer custody");
    assert_eq!(receipt.seq(), seq);
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Aborted)
    ));
    let (_, returned) = receipt.into();
    assert!(matches!(
        returned.commands.as_slice(),
        [LaneCommand::SetSpeed(SpeedCurve::Constant(2.0))]
    ));
    assert!(lane.receipts().next().is_none());
    assert!(retiring_lane.receipts().next().is_none());
    assert_eq!((lane.available(), retiring_lane.available()), credits);

    output.extend(capture(&mut node, &mut receiver, through));
    assert_eq!(samples(&output, through), samples(&control, through));
    let mut end = 0;
    for chunk in output {
        assert_eq!(chunk.meta.lane_frame, end, "uninterrupted refill");
        end += u64::from(chunk.meta.frames);
        assert_eq!(chunk.meta.segment, SegmentId::FIRST);
        assert_eq!(chunk.meta.render_revision, 0);
        let span = chunk.meta.source_span.expect("unchanged source geometry");
        for offset in 0..=u64::from(chunk.meta.frames) {
            let (n, d) = span.source_ratio_at(offset).expect("source position");
            assert_eq!(n, u128::from(chunk.meta.lane_frame + offset) * d.get());
        }
    }
    assert!(end >= through);
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    node.synchronize().expect("late owner remains terminal");
    assert!(lane.receipts().next().is_none());
    assert!(retiring_lane.receipts().next().is_none());
}

#[kithara::test(tokio)]
async fn stale_segment_shared_proposal_is_rejected_late_and_aborts_peer() {
    let target = at(256);
    let through = 1024;
    let new_segment = SegmentId::FIRST.next();

    let (mut control, mut control_rx, _control_lane) = prepared_node(source(), 1, 1).await;
    let control = capture(&mut control, &mut control_rx, through);

    let (mut first, mut first_rx, mut first_lane) = prepared_node(source(), 1, 1).await;
    let mut first_output = capture(&mut first, &mut first_rx, 128);
    assert_eq!(first.source.cursor(), at(128));
    assert_eq!(first.source.cursor().segment, SegmentId::FIRST);

    let (mut second, mut second_rx, mut second_lane) = prepared_node(source(), 1, 1).await;
    let _ = capture(&mut second, &mut second_rx, 128);
    assert_eq!(second.source.cursor(), at(128));
    assert_eq!(second.source.cursor().segment, SegmentId::FIRST);

    let rate = NonZeroU32::new(44_100).expect("same host rate");
    let rate_seq = second_lane
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![LaneCommand::SetHostRate {
                    id: new_segment,
                    rate,
                }],
            },
        )
        .expect("host rate segment advance");
    second.synchronize().expect("segment advances");
    assert_eq!(second.source.cursor().segment, new_segment);
    assert_eq!(first.source.cursor().segment, SegmentId::FIRST);
    let mut adopted = false;
    for _ in 0..32 {
        while let Some(packet) = second_rx.pop() {
            assert!(matches!(packet, PcmPacket::Chunk(_)));
        }
        second.recycle();
        assert_eq!(second.tick(), TickResult::Progress);
        if let Some(receipt) = second_lane.receipts().next() {
            assert_eq!(receipt.seq(), rate_seq);
            let Outcome::Applied { data, .. } = receipt.outcome() else {
                panic!("source clock adoption failed: {:?}", receipt.outcome());
            };
            assert_eq!(data.ready, Some(new_segment));
            assert_eq!(
                data.source_basis.expect("new input basis").spec.sample_rate,
                rate
            );
            adopted = true;
            break;
        }
    }
    assert!(
        adopted,
        "new source clock must be ready before the stale proposal"
    );
    assert!(second.source.is_preloaded());
    assert_eq!(second.source.cursor().segment, new_segment);
    assert!(second_lane.receipts().next().is_none());

    let credits = (first_lane.available(), second_lane.available());

    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first_vote, second_vote] = participants.try_into().expect("unique votes");

    let first_seq = first_lane
        .propose(target, speed(2.0), first_vote)
        .expect("first proposal");
    first.synchronize().expect("first worker prepares");
    assert_eq!(owner.state(), PublicationState::Preparing);
    assert!(first_lane.receipts().next().is_none());

    let second_seq = second_lane
        .propose(target, speed(2.0), second_vote)
        .expect("stale segment proposal");
    second.synchronize().expect("late rejection");
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));

    first.synchronize().expect("peer observes abort");

    let receipt = second_lane.receipts().next().expect("late custody");
    assert_eq!(receipt.seq(), second_seq);
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Late)
    ));
    let (_, returned) = receipt.into();
    assert!(matches!(
        returned.commands.as_slice(),
        [LaneCommand::SetSpeed(SpeedCurve::Constant(2.0))]
    ));

    let receipt = first_lane.receipts().next().expect("peer custody");
    assert_eq!(receipt.seq(), first_seq);
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Aborted)
    ));
    let (_, returned) = receipt.into();
    assert!(matches!(
        returned.commands.as_slice(),
        [LaneCommand::SetSpeed(SpeedCurve::Constant(2.0))]
    ));

    assert!(first_lane.receipts().next().is_none());
    assert!(second_lane.receipts().next().is_none());
    assert_eq!((first_lane.available(), second_lane.available()), credits);

    first_output.extend(capture(&mut first, &mut first_rx, through));
    assert_eq!(samples(&first_output, through), samples(&control, through));
    let mut end = 0;
    for chunk in first_output {
        assert_eq!(chunk.meta.lane_frame, end, "uninterrupted PCM");
        end += u64::from(chunk.meta.frames);
        assert_eq!(chunk.meta.segment, SegmentId::FIRST);
        assert_eq!(chunk.meta.render_revision, 0);
        let span = chunk.meta.source_span.expect("unchanged source geometry");
        for offset in 0..=u64::from(chunk.meta.frames) {
            let (n, d) = span.source_ratio_at(offset).expect("source position");
            assert_eq!(n, u128::from(chunk.meta.lane_frame + offset) * d.get());
        }
    }
    assert!(end >= through);
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
}
