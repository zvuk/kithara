use std::task::Waker;

use kithara_command::{
    Batch, ChannelConfig, Inbox, Outcome, PublicationGuard, PublicationState, Rejection, Sender,
    Seq, When, channel,
};
use kithara_config::{Config, ConfigOwner};
use kithara_play::{
    DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, PlayWorkerConfig, TempoBounds,
    TempoProposal, TrackReceipt,
};
use kithara_render::{LaneCommand, LaneFrame, LaneProtocol, LaneTarget, rt::DeckMixerConfig};
use kithara_signal::{SegmentId, SessionEpoch, SessionFrame};
use kithara_sync::SpeedCurve;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_warp::BeatGridId;

use crate::{HostOwner, HostSettingsExec, api::Tempo, mock::TestState};

struct Member {
    lane: Sender<LaneProtocol>,
    worker: PlayWorker<TestPools>,
    ready: bool,
    affected: bool,
    guards: Vec<PublicationGuard>,
    proposed: Option<(SessionEpoch, Seq)>,
}

impl HostedDeck<TestPools> for Member {
    fn close(&mut self, _out: &mut Outbox<'_>) -> Result<(), PlayError> {
        Ok(())
    }

    fn drain(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn hold(&mut self, _waker: Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::default()
    }

    fn prepare_tempo(
        &mut self,
        proposal: &mut TempoProposal<'_>,
        _out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        if !self.affected {
            return Ok(());
        }
        let participant = proposal.participants.pop().ok_or(PlayError::NotReady)?;
        self.guards.push(participant.guard());
        self.proposed = Some(proposal.revision);
        let at = LaneFrame {
            segment: SegmentId::FIRST,
            frame: u64::try_from(i64::from(proposal.at))
                .map_err(|e| PlayError::Internal(e.to_string()))?,
        };
        let basis = self.lane.basis(LaneTarget::Speed, When::At(at));
        self.lane
            .propose(
                at,
                Batch {
                    basis: vec![(LaneTarget::Speed, basis)],
                    commands: vec![LaneCommand::SetSpeed(SpeedCurve::Constant(2.0))],
                },
                participant,
            )
            .map_err(|e| PlayError::Internal(e.to_string()))?;
        Ok(())
    }

    fn release(&mut self) {}

    fn settle(&mut self, _receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn tempo_bounds(&self, pass: DeckPass<'_>) -> TempoBounds {
        TempoBounds {
            participants: usize::from(self.affected),
            earliest: pass.earliest(),
            ready: self.ready,
        }
    }

    fn tick(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn wants_output(&self) -> bool {
        true
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        Some(&self.worker)
    }
}

fn member() -> (Member, Inbox<LaneProtocol>) {
    let (lane, inbox) = channel(ChannelConfig::builder().targets(1).build());
    (
        Member {
            lane,
            worker: PlayWorker::new(PlayWorkerConfig::builder(pools()).build()),
            ready: true,
            affected: true,
            guards: Vec::new(),
            proposed: None,
        },
        inbox,
    )
}

#[kithara::test]
fn a_second_member_refusal_preserves_the_root_and_first_lane() {
    let (mut state, [mut ai, mut bi]) = pair();
    let at = SessionFrame::new(16_384);
    let before = state.owner.session.timeline.trajectory().anchor_at(at);
    assert_eq!(before.target_beats_per_second(), 2.0);
    let seq = tempo(&mut state, 180.0, When::At(at)).expect("root");
    assert_eq!(
        state.owner.session.timeline.trajectory().anchor_at(at),
        before,
        "an unaccepted request cannot change the Host map"
    );
    let start = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 0,
    };
    ai.prepare_timed(start, |_| Ok(()));
    assert!(ai.has_proposals(), "first lane holds its proposal");
    bi.prepare_timed(start, |_| Err(kithara_audio::TrackFailureKind::Render));
    let answers = state.owner.pass();
    assert_eq!(
        state.owner.session.timeline.trajectory().anchor_at(at),
        before
    );
    let target = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 16_384,
    };
    assert!(ai.next_due(target, 1).is_none());
    assert!(bi.next_due(target, 1).is_none());
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Err(Rejection::Aborted), .. } if *actual == seq)));
    state.owner.each_deck(&mut |_, member, _, _| {
        let receipt = member.lane.receipts().next().expect("custody returned");
        assert!(matches!(receipt.outcome(), Outcome::Rejected(_)));
        assert!(member.lane.receipts().next().is_none());
    });
}

fn pair() -> (TestState<Member>, [Inbox<LaneProtocol>; 2]) {
    let mut state = TestState::<Member>::new(crate::session::offline::mock::start);
    let (a, ai) = member();
    let (b, bi) = member();
    for member in [a, b] {
        state
            .owner
            .register(BeatGridId::allocate().expect("id"), Box::new(member))
            .expect("member");
    }
    state.owner.prepare_offline().expect("route");
    through(&mut state, 0, 128);
    (state, [ai, bi])
}

fn ready(lanes: &mut [Inbox<LaneProtocol>; 2]) -> LaneFrame {
    let start = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 0,
    };
    for lane in lanes.iter_mut() {
        lane.prepare_timed(start, |_| Ok(()));
    }
    let at = lanes[0].next_timed().expect("native candidate").at();
    assert_eq!(lanes[1].next_timed().expect("peer").at(), at);
    at
}

fn applied_tempo(state: &TestState<Member>) -> f64 {
    state.settings.config().tempo().beats_per_minute()
}

fn accepted_target(state: &TestState<Member>, at: SessionFrame) -> f64 {
    let anchor = state.timeline.trajectory().anchor_at(at);
    anchor.target_beats_per_second()
}

fn pass_revision(state: &mut TestState<Member>) -> Option<(SessionEpoch, Seq)> {
    let mut seen = None;
    state.owner.each_deck(&mut |_, _, _, pass| {
        if let Some(held) = seen {
            assert_eq!(pass.tempo_revision, held);
        }
        seen = Some(pass.tempo_revision);
    });
    seen.expect("deck pass")
}

fn tempo(
    state: &mut TestState<Member>,
    bpm: f64,
    when: When<SessionFrame>,
) -> Option<kithara_command::Seq> {
    state
        .owner
        .exec_tempo(Tempo::new(bpm).expect("tempo"), when, &mut ())
        .expect("request admitted")
}

fn through(state: &mut TestState<Member>, from: u64, to: u64) {
    let frames = usize::try_from(to - from).expect("frames");
    let owner = &mut state.owner;
    owner
        .render_offline(from, frames, &mut vec![0.0; frames * 2])
        .expect("render");
    owner.begin_pass();
}

#[kithara::test]
fn accepted_tempo_has_one_frame_and_one_terminal_root_receipt() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let seq = tempo(&mut state, 180.0, When::At(target)).expect("root");
    let at = ready(&mut lanes);
    assert_eq!(at.frame, 16_384);
    state.owner.pass();
    assert_eq!(accepted_target(&state, target), 3.0);
    assert_eq!(applied_tempo(&state), 120.0);
    assert!(state.owner.session.timeline.has_shared_pending());
    let capacity = ChannelConfig::builder().build().values().capacity.get();
    tempo(&mut state, 179.0, When::Next).expect("bounded next intent");
    state.owner.each_deck(&mut |_, member, _, _| {
        assert_eq!(
            member.lane.available(),
            capacity - 1,
            "the next intent cannot stage children before the accepted root answers"
        );
    });
    for lane in &mut lanes {
        let due = lane.next_due(at, 1).expect("shared native frame");
        assert_eq!(due.at(), at);
        due.apply(kithara_render::LaneApplied {
            source_basis: None,
            engine_latency: kithara_signal::FrameCount::new(0),
            ready: None,
        });
    }
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert_eq!(answers.iter().filter(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(frame), .. } if *actual == seq && *frame == target)).count(), 1);
    assert_eq!(applied_tempo(&state), 180.0);
    assert!(!state.owner.session.timeline.has_shared_pending());
    assert!(state.owner.pass().is_empty());
}

#[kithara::test]
fn a_missing_vote_cannot_publish_after_root_expiry() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let seq = tempo(&mut state, 180.0, When::At(target)).expect("root");
    let start = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 0,
    };
    lanes[0].prepare_timed(start, |_| Ok(()));
    let at = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 16_384,
    };
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Err(_), .. } if *actual == seq)));
    assert_eq!(applied_tempo(&state), 120.0);
    assert_eq!(accepted_target(&state, target), 2.0);
    for lane in &mut lanes {
        assert!(lane.next_due(at, 1).is_none());
    }
    assert!(state.owner.pass().is_empty());
}

#[kithara::test]
fn an_expired_earliest_tempo_is_placed_again() {
    let (mut state, mut lanes) = pair();
    let seq = tempo(&mut state, 180.0, When::Next).expect("asap");
    for lane in &mut lanes {
        lane.drain();
    }
    let at = lanes[0].next_timed().expect("placed candidate").at();
    let start = LaneFrame {
        segment: at.segment,
        frame: 0,
    };
    let frontier = at.frame.saturating_add(1);
    assert!(lanes[0].expire_proposals(start, frontier));
    assert!(lanes[1].expire_proposals(start, frontier));
    let answers = state.owner.pass();
    assert!(
        !answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Err(_), .. } if *actual == seq)),
        "an earliest tempo inside the prepared frontier stays open: {answers:?}"
    );
    assert!(state.owner.session.tempo_admission.is_pending());
    let at = ready(&mut lanes);
    state.owner.pass();
    let revision = pass_revision(&mut state).expect("accepted retry");
    assert_ne!(revision.1, seq);
    state.owner.each_deck(&mut |_, member, _, _| {
        assert_eq!(member.proposed, Some(revision));
    });
    for lane in &mut lanes {
        let due = lane.next_due(at, 1).expect("replayed native frame");
        due.apply(kithara_render::LaneApplied {
            source_basis: None,
            engine_latency: kithara_signal::FrameCount::new(0),
            ready: None,
        });
    }
    through(&mut state, 128, at.frame.saturating_add(128).max(256));
    let answers = state.owner.pass();
    assert!(
        answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(_), .. } if *actual == seq)),
        "the replayed earliest tempo applies: {answers:?}"
    );
    assert_eq!(applied_tempo(&state), 180.0);
}

#[kithara::test]
fn unaccepted_earliest_tempo_coalesces_without_projecting_or_staging_lanes() {
    let (mut state, mut lanes) = pair();
    let clock = state.owner.session.iteration_clock.take();
    let noop = tempo(&mut state, 120.0, When::Next).expect("unplaced identity");
    state.owner.session.iteration_clock = clock;
    assert!(
        matches!(state.owner.pass().as_slice(), [crate::HostSettled::Settings { seq, outcome: Err(Rejection::Refused(PlayError::Superseded)), .. }] if *seq == noop)
    );
    assert!(tempo(&mut state, 120.0, When::Next).is_none());
    state.owner.each_deck(&mut |_, member, _, _| {
        member.ready = false;
    });
    let old = tempo(&mut state, 150.0, When::Next).expect("old identity");
    let new = tempo(&mut state, 180.0, When::Next).expect("root");
    assert_ne!(old, new);
    for lane in &mut lanes {
        lane.drain();
        assert!(!lane.has_proposals());
    }
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Refused(PlayError::Superseded)), .. } if *seq == old)));
    state.owner.each_deck(&mut |_, member, _, _| {
        member.ready = true;
    });
    state.owner.pass();
    let at = ready(&mut lanes);
    state.owner.pass();
    let at = SessionFrame::new(i64::try_from(at.frame).expect("at"));
    assert_eq!(accepted_target(&state, at), 3.0);
}

#[kithara::test]
#[case::exact(true)]
#[case::earliest(false)]
fn accepted_restart_keeps_asap_identity_and_refuses_exact_axis(#[case] exact: bool) {
    let (mut state, mut lanes) = pair();
    let when = if exact {
        When::At(SessionFrame::new(16_384))
    } else {
        When::Next
    };
    let seq = tempo(&mut state, 180.0, when).expect("root");
    ready(&mut lanes);
    state.owner.pass();
    let before = state.owner.transport().expect("axis").session_epoch();
    for lane in &mut lanes {
        assert!(
            lane.refuse_proposals(kithara_audio::TrackFailureKind::Render),
            "published children are invalidated with their old source axis"
        );
    }
    state.owner.each_deck(&mut |_, member, _, _| {
        for receipt in member.lane.receipts() {
            assert!(matches!(receipt.outcome(), Outcome::Rejected(_)));
        }
    });
    state
        .owner
        .apply(crate::HostCommand::Restart)
        .expect("restart");
    let mut answers = state.owner.pass();
    through(&mut state, 0, 128);
    answers.extend(state.owner.pass());
    assert!(state.owner.transport().expect("new axis").session_epoch() > before);
    if exact {
        assert_eq!(pass_revision(&mut state), Some((before, seq)));
        assert_eq!(answers.iter().filter(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Err(_), .. } if *actual == seq)).count(), 1);
        assert_eq!(applied_tempo(&state), 120.0);
    } else {
        assert!(!answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, .. } if *actual == seq)));
        let at = ready(&mut lanes);
        state.owner.pass();
        through(&mut state, 128, at.frame + 128);
        answers.extend(state.owner.pass());
        assert_eq!(answers.iter().filter(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(_), .. } if *actual == seq)).count(), 1);
        assert_eq!(applied_tempo(&state), 180.0);
    }
}

#[kithara::test]
fn closing_an_affected_scope_cancels_the_unaccepted_group() {
    let (mut state, mut lanes) = pair();
    let seq = tempo(&mut state, 180.0, When::At(SessionFrame::new(16_384))).expect("root");
    let at = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 16_384,
    };
    let mut id = None;
    state.owner.each_deck(&mut |deck, _, _, _| {
        id.get_or_insert(deck);
    });
    state
        .owner
        .apply(crate::HostCommand::Close(id.expect("member")))
        .expect("close");
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Err(Rejection::Aborted), .. } if *actual == seq)));
    assert_eq!(applied_tempo(&state), 120.0);
    for lane in &mut lanes {
        assert!(lane.next_due(at, 1).is_none());
    }
}

#[kithara::test]
fn a_moved_asap_tempo_yields_to_a_newer_queued_intent() {
    let (mut state, mut lanes) = pair();
    let old = tempo(&mut state, 180.0, When::Next).expect("root");
    ready(&mut lanes);
    state.owner.pass();
    state.owner.each_deck(&mut |_, member, _, _| {
        member.ready = false;
    });
    let new = tempo(&mut state, 179.0, When::Next).expect("queued newer intent");
    for lane in &mut lanes {
        assert!(lane.refuse_proposals(kithara_audio::TrackFailureKind::Render));
    }
    state.owner.each_deck(&mut |_, member, _, _| {
        for receipt in member.lane.receipts() {
            assert!(matches!(receipt.outcome(), Outcome::Rejected(_)));
        }
    });
    state
        .owner
        .apply(crate::HostCommand::Restart)
        .expect("restart");
    let mut answers = state.owner.pass();
    through(&mut state, 0, 128);
    answers.extend(state.owner.pass());
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Refused(PlayError::Superseded)), .. } if *seq == old)));
    assert!(
        !answers.iter().any(
            |answer| matches!(answer, crate::HostSettled::Settings { seq, .. } if *seq == new)
        )
    );
    state.owner.each_deck(&mut |_, member, _, _| {
        member.ready = true;
    });
    state.owner.pass();
    let at = ready(&mut lanes);
    state.owner.pass();
    through(&mut state, 128, at.frame + 128);
    answers.extend(state.owner.pass());
    assert_eq!(answers.iter().filter(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Ok(_), .. } if *seq == new)).count(), 1);
    assert_eq!(applied_tempo(&state), 179.0);
}

#[kithara::test]
fn an_unaffected_tempo_waits_for_the_outstanding_shared_publication() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let shared = tempo(&mut state, 180.0, When::At(target)).expect("root");
    ready(&mut lanes);
    state.owner.pass();
    state.owner.each_deck(&mut |_, member, _, _| {
        member.affected = false;
    });
    let next = tempo(&mut state, 179.0, When::Next).expect("queued intent");
    assert!(state.owner.session.timeline.has_shared_pending());
    assert!(state.owner.session.tempo_admission.is_pending());
    let mut answers = state.owner.pass();
    through(&mut state, 128, 16_512);
    answers.extend(state.owner.pass());
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Ok(frame), .. } if *seq == shared && *frame == target)));
    assert!(!answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(_), .. } if *seq == next)));
}

#[kithara::test]
fn a_moved_asap_tempo_keeps_its_place_before_a_newer_exact_intent() {
    let (mut state, mut lanes) = pair();
    let old = tempo(&mut state, 180.0, When::Next).expect("root");
    ready(&mut lanes);
    state.owner.pass();
    let exact = tempo(&mut state, 150.0, When::At(SessionFrame::new(65_536))).expect("exact");
    state.owner.pass();
    let epoch = state.owner.transport().expect("axis").session_epoch();
    let admission = &mut state.owner.session.tempo_admission;
    assert!(
        !admission.supersedes(old),
        "a later exact change cannot decide now"
    );
    admission.replay(old, Tempo::new(180.0).expect("tempo"), epoch);
    let callers: Vec<_> = admission
        .requests
        .iter()
        .map(|request| request.caller)
        .collect();
    assert_eq!(
        callers,
        [old, exact],
        "the moved change keeps its caller's place"
    );
    assert!(
        admission.requests[1].prepared.is_some(),
        "the newer exact intent stays in flight"
    );
    let newer = tempo(&mut state, 170.0, When::Next).expect("newer earliest intent");
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Refused(PlayError::Superseded)), .. } if *seq == old)));
    let callers: Vec<_> = state
        .owner
        .session
        .tempo_admission
        .requests
        .iter()
        .map(|request| request.caller)
        .collect();
    assert_eq!(callers, [exact, newer], "the exact intent is independent");
}

#[kithara::test]
fn an_unprepared_exact_tempo_is_refused_on_a_new_session_axis() {
    let (mut state, _lanes) = pair();
    state.owner.each_deck(&mut |_, member, _, _| {
        member.ready = false;
    });
    let target = SessionFrame::new(16_384);
    let exact = tempo(&mut state, 180.0, When::At(target)).expect("exact");
    let mut answers = state.owner.pass();
    assert!(state.owner.session.tempo_admission.is_pending());
    state
        .owner
        .apply(crate::HostCommand::Restart)
        .expect("restart");
    answers.extend(state.owner.pass());
    through(&mut state, 0, 128);
    answers.extend(state.owner.pass());
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Stale), .. } if *seq == exact)));
    through(&mut state, 128, 16_512);
    state.owner.pass();
    assert_eq!(applied_tempo(&state), 120.0);
}

#[kithara::test]
fn a_unanimous_decision_executes_without_an_owner_turn() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let seq = tempo(&mut state, 180.0, When::At(target)).expect("root");
    let at = ready(&mut lanes);
    for lane in &mut lanes {
        let due = lane.next_due(at, 1).expect("published by the last vote");
        due.apply(kithara_render::LaneApplied {
            source_basis: None,
            engine_latency: kithara_signal::FrameCount::new(0),
            ready: None,
        });
    }
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(frame), .. } if *actual == seq && *frame == target)));
    assert_eq!(applied_tempo(&state), 180.0);
}

fn apply(lanes: &mut [Inbox<LaneProtocol>; 2], at: LaneFrame) {
    for lane in lanes.iter_mut() {
        lane.next_due(at, 1)
            .expect("published shared frame")
            .apply(kithara_render::LaneApplied {
                source_basis: None,
                engine_latency: kithara_signal::FrameCount::new(0),
                ready: None,
            });
    }
}

#[kithara::test]
fn a_root_applied_after_the_last_poll_settles_as_accepted() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let seq = tempo(&mut state, 180.0, When::At(target)).expect("root");
    let at = ready(&mut lanes);
    apply(&mut lanes, at);
    let frames = 16_384;
    state
        .owner
        .render_offline(128, frames, &mut vec![0.0; frames * 2])
        .expect("render");
    crate::session::queue::settle_root_receipts(&mut state.owner.session);
    assert!(state.owner.session.settled.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(frame), .. } if *actual == seq && *frame == target)));
    assert_eq!(applied_tempo(&state), 180.0);
}

#[kithara::test]
fn a_newer_tempo_after_the_last_vote_replaces_the_published_change_at_its_frame() {
    let (mut state, mut lanes) = pair();
    let old = tempo(&mut state, 180.0, When::Next).expect("root");
    let at = ready(&mut lanes);
    let new = tempo(&mut state, 179.0, When::Next).expect("newer intent");
    vote(&mut lanes, false);
    apply(&mut lanes, at);
    apply(&mut lanes, at);
    through(&mut state, 128, at.frame + 128);
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Refused(PlayError::Superseded)), .. } if *seq == old)));
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Ok(frame), .. } if *seq == new && *frame == SessionFrame::new(i64::try_from(at.frame).expect("frame")))));
    assert_eq!(applied_tempo(&state), 179.0);
}

#[kithara::test]
fn closing_a_member_after_the_last_vote_keeps_the_published_change() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let seq = tempo(&mut state, 180.0, When::At(target)).expect("root");
    let at = ready(&mut lanes);
    let mut id = None;
    state.owner.each_deck(&mut |deck, _, _, _| {
        id.get_or_insert(deck);
    });
    state
        .owner
        .apply(crate::HostCommand::Close(id.expect("member")))
        .expect("close");
    apply(&mut lanes, at);
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(frame), .. } if *actual == seq && *frame == target)));
    assert_eq!(applied_tempo(&state), 180.0);
}

#[kithara::test]
fn a_source_failure_after_acceptance_keeps_the_applied_tempo() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let seq = tempo(&mut state, 180.0, When::At(target)).expect("root");
    let at = ready(&mut lanes);
    state.owner.pass();
    assert!(
        lanes[0].refuse_proposals(kithara_audio::TrackFailureKind::Render),
        "a source failure after acceptance is an execution fault, not an admission refusal"
    );
    lanes[1]
        .next_due(at, 1)
        .expect("the peer keeps its published frame")
        .apply(kithara_render::LaneApplied {
            source_basis: None,
            engine_latency: kithara_signal::FrameCount::new(0),
            ready: None,
        });
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(frame), .. } if *actual == seq && *frame == target)));
    assert!(!answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Err(_), .. } if *actual == seq)));
    assert_eq!(applied_tempo(&state), 180.0);
    let mut refused = 0;
    let mut applied = 0;
    state.owner.each_deck(&mut |_, member, _, _| {
        for receipt in member.lane.receipts() {
            match receipt.outcome() {
                Outcome::Rejected(Rejection::Refused(kithara_audio::TrackFailureKind::Render)) => {
                    refused += 1;
                }
                Outcome::Applied { .. } => applied += 1,
                other @ Outcome::Rejected(_) => panic!("unexpected lane receipt: {other:?}"),
            }
        }
    });
    assert_eq!((refused, applied), (1, 1));
}

fn lane_at(frame: u64) -> LaneFrame {
    LaneFrame {
        frame,
        segment: SegmentId::FIRST,
    }
}

fn vote(lanes: &mut [Inbox<LaneProtocol>; 2], refuse: bool) {
    lanes[0].prepare_timed(lane_at(0), |_| Ok(()));
    lanes[1].prepare_timed(lane_at(0), |_| {
        if refuse {
            Err(kithara_audio::TrackFailureKind::Render)
        } else {
            Ok(())
        }
    });
}

fn settled_ok(answers: &[crate::HostSettled], seq: kithara_command::Seq, at: SessionFrame) -> bool {
    answers.iter().any(|answer| {
        matches!(answer, crate::HostSettled::Settings { seq: actual, outcome: Ok(frame), .. }
            if *actual == seq && *frame == at)
    })
}

#[kithara::test]
fn a_later_shared_tempo_keeps_the_earlier_independent_tempo() {
    let (mut state, mut lanes) = pair();
    let (first_at, second_at) = (SessionFrame::new(16_384), SessionFrame::new(32_768));
    let first = tempo(&mut state, 180.0, When::At(first_at)).expect("first root");
    ready(&mut lanes);
    state.owner.pass();
    state.owner.each_deck(&mut |_, member, _, _| {
        assert!(
            member
                .lane
                .basis(LaneTarget::Speed, When::At(lane_at(32_768)))
                .is_some()
        );
    });
    let second = tempo(&mut state, 150.0, When::At(second_at)).expect("second root");
    vote(&mut lanes, false);
    state.owner.pass();
    assert_eq!(accepted_target(&state, first_at), 3.0);
    assert_eq!(
        accepted_target(&state, second_at),
        2.5,
        "an independent later tempo is admitted while the earlier one is in flight"
    );
    apply(&mut lanes, lane_at(16_384));
    apply(&mut lanes, lane_at(32_768));
    through(&mut state, 128, 32_896);
    let answers = state.owner.pass();
    assert!(settled_ok(&answers, first, first_at));
    assert!(settled_ok(&answers, second, second_at));
    assert_eq!(applied_tempo(&state), 150.0);
}

#[kithara::test]
fn a_refused_replacement_leaves_the_accepted_tempo_live() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let old = tempo(&mut state, 180.0, When::At(target)).expect("accepted root");
    let at = ready(&mut lanes);
    state.owner.pass();
    let new = tempo(&mut state, 150.0, When::At(target)).expect("replacement root");
    vote(&mut lanes, true);
    let mut answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Aborted), .. } if *seq == new)));
    assert_eq!(
        accepted_target(&state, target),
        3.0,
        "a refused replacement does not withdraw the accepted tempo"
    );
    apply(&mut lanes, at);
    through(&mut state, 128, 16_512);
    answers.extend(state.owner.pass());
    assert!(settled_ok(&answers, old, target));
    assert_eq!(applied_tempo(&state), 180.0);
}

#[kithara::test]
fn an_accepted_replacement_supersedes_the_old_tempo_at_its_frame() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let old = tempo(&mut state, 180.0, When::At(target)).expect("accepted root");
    let at = ready(&mut lanes);
    state.owner.pass();
    state.owner.each_deck(&mut |_, member, _, _| {
        assert!(member.lane.basis(LaneTarget::Speed, When::At(at)).is_some());
    });
    let new = tempo(&mut state, 150.0, When::At(target)).expect("replacement root");
    vote(&mut lanes, false);
    state.owner.pass();
    assert_eq!(accepted_target(&state, target), 2.5);
    apply(&mut lanes, at);
    apply(&mut lanes, at);
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Refused(PlayError::Superseded)), .. } if *seq == old)));
    assert!(settled_ok(&answers, new, target));
    assert_eq!(applied_tempo(&state), 150.0);
}

/// The credits each lane still offers: one less for every batch it has not
/// answered.
fn lane_credits(state: &mut TestState<Member>) -> Vec<usize> {
    let mut offered = Vec::new();
    state
        .owner
        .each_deck(&mut |_, member, _, _| offered.push(member.lane.available()));
    offered
}

#[kithara::test]
fn an_earlier_replacement_waits_for_the_independent_later_tempo() {
    let (mut state, mut lanes) = pair();
    let (first_at, second_at) = (SessionFrame::new(16_384), SessionFrame::new(32_768));
    let first = tempo(&mut state, 180.0, When::At(first_at)).expect("first root");
    ready(&mut lanes);
    state.owner.pass();
    let second = tempo(&mut state, 150.0, When::At(second_at)).expect("independent root");
    vote(&mut lanes, false);
    state.owner.pass();
    assert_eq!(accepted_target(&state, first_at), 3.0);
    assert_eq!(accepted_target(&state, second_at), 2.5);

    let capacity = ChannelConfig::builder().build().values().capacity.get();
    let children = vec![capacity - 2; lanes.len()];
    assert_eq!(
        lane_credits(&mut state),
        children,
        "each lane holds its two published children and nothing else"
    );
    let replacement = tempo(&mut state, 170.0, When::At(first_at)).expect("replacement root");
    state.owner.pass();
    assert!(
        state.owner.session.tempo_admission.is_pending(),
        "the replacement waits behind the later shared step"
    );
    assert_eq!(
        lane_credits(&mut state),
        children,
        "nothing was proposed over either child"
    );
    assert_eq!(
        accepted_target(&state, first_at),
        3.0,
        "the waiting replacement revoked nothing"
    );
    assert_eq!(
        accepted_target(&state, second_at),
        2.5,
        "the independent later tempo keeps its frame and value"
    );

    apply(&mut lanes, lane_at(16_384));
    apply(&mut lanes, lane_at(32_768));
    through(&mut state, 128, 32_896);
    let answers = state.owner.pass();
    assert!(settled_ok(&answers, first, first_at));
    assert!(settled_ok(&answers, second, second_at));
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Late), .. } if *seq == replacement)));
    assert_eq!(applied_tempo(&state), 150.0);
    assert_eq!(accepted_target(&state, first_at), 3.0);
    assert_eq!(accepted_target(&state, second_at), 2.5);
    assert!(state.owner.pass().is_empty());
}

#[kithara::test]
fn a_refused_replacement_leaves_a_published_predecessor_accepted() {
    let (mut state, mut lanes) = pair();
    let target = SessionFrame::new(16_384);
    let old = tempo(&mut state, 180.0, When::At(target)).expect("published root");
    let at = ready(&mut lanes);
    let new = tempo(&mut state, 150.0, When::At(target)).expect("replacement root");
    assert_eq!(
        accepted_target(&state, target),
        3.0,
        "a vote-published predecessor is accepted, not revoked, by a replacement"
    );
    let capacity = ChannelConfig::builder().build().values().capacity.get();
    assert_eq!(
        lane_credits(&mut state),
        vec![capacity - 2; lanes.len()],
        "each lane holds the published child and the replacement's proposal"
    );

    vote(&mut lanes, true);
    let answers = state.owner.pass();
    assert!(answers.iter().any(|answer| matches!(answer, crate::HostSettled::Settings { seq, outcome: Err(Rejection::Aborted), .. } if *seq == new)));
    assert!(
        !answers.iter().any(
            |answer| matches!(answer, crate::HostSettled::Settings { seq, .. } if *seq == old)
        )
    );
    assert_eq!(accepted_target(&state, target), 3.0);
    assert_eq!(applied_tempo(&state), 120.0);

    apply(&mut lanes, at);
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert!(settled_ok(&answers, old, target));
    assert_eq!(applied_tempo(&state), 180.0);
}

#[kithara::test]
fn dropping_the_owner_aborts_an_unaccepted_exact_publication() {
    let (mut state, _lanes) = pair();
    let seq = tempo(&mut state, 180.0, When::At(SessionFrame::new(16_384))).expect("exact");
    assert!(state.owner.session.tempo_admission.is_pending());
    let mut guards = Vec::new();
    state.owner.each_deck(&mut |_, member, _, _| {
        guards.extend(member.guards.iter().cloned());
    });
    assert_eq!(guards.len(), 2, "both members retained the shared decision");
    assert!(
        guards
            .iter()
            .all(|guard| guard.state() == PublicationState::Preparing),
        "the exact publication is still preparing: {guards:?}"
    );
    drop(state);
    assert!(
        guards
            .iter()
            .all(|guard| guard.state() == PublicationState::Aborted),
        "dropping the owner aborts the unaccepted publication for {seq:?}: {guards:?}"
    );
}

#[kithara::test]
fn a_new_channel_restarts_caller_order_and_keeps_the_last_revision_until_acceptance() {
    let (mut state, _lanes) = pair();
    let timeline = &mut state.owner.session.timeline;
    let (posts, _inbox) = kithara_command::mailbox::<(), ()>();
    let first = posts.post(()).expect("first caller").seq();
    let later = posts.post(()).expect("later caller").seq();
    let old = SessionEpoch::new(1);
    let new = SessionEpoch::new(2);
    let change = crate::HostSettingsChange::Tempo(Tempo::new(150.0).expect("tempo"));
    let placement = timeline
        .plan(None, change, When::Next, true, Some(old), None)
        .expect("tempo plan")
        .expect("new tempo");
    timeline.accept(None, later, change, true, Some(old), &placement);
    assert!(timeline.settle(later, true).is_some());
    assert_eq!(timeline.proposed_revision(first, new, first), (old, later));
    assert_eq!(timeline.abandon().count(), 0);
    assert_eq!(timeline.tempo_revision(), Some((old, later)));
    assert_eq!(timeline.proposed_revision(first, new, first), (new, first));
    timeline.accept(None, first, change, true, Some(new), &placement);
    assert_eq!(timeline.tempo_revision(), Some((new, first)));
}

#[kithara::test]
fn folding_an_applied_tempo_keeps_the_newer_pass_revision() {
    let (mut state, mut lanes) = pair();
    assert_eq!(pass_revision(&mut state), None);
    let epoch = state.owner.transport().expect("axis").session_epoch();
    let first = SessionFrame::new(16_384);
    let second = SessionFrame::new(65_536);
    let k1 = tempo(&mut state, 180.0, When::At(first)).expect("first root");
    let at = ready(&mut lanes);
    state.owner.pass();
    assert_eq!(pass_revision(&mut state), Some((epoch, k1)));
    let k2 = tempo(&mut state, 150.0, When::At(second)).expect("second root");
    assert_eq!(pass_revision(&mut state), Some((epoch, k1)));
    vote(&mut lanes, false);
    state.owner.pass();
    assert_eq!(accepted_target(&state, second), 2.5);
    assert_eq!(pass_revision(&mut state), Some((epoch, k2)));
    apply(&mut lanes, at);
    through(&mut state, 128, 16_512);
    let answers = state.owner.pass();
    assert!(settled_ok(&answers, k1, first));
    assert_eq!(applied_tempo(&state), 180.0);
    assert_eq!(pass_revision(&mut state), Some((epoch, k2)));
}
