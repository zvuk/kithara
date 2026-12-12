use std::task::{Context, Poll};

use futures::channel::oneshot;
use kithara_command::{
    ChannelConfig, Inbox, Outcome, Publication, PublicationState, Rejection, channel,
};
use kithara_platform::sync::mpsc;
use kithara_signal::FrameCount;

use super::{
    admission::{Node, at, capture, native::native_node, samples, speed},
    *,
};
use crate::{
    LaneFrame, LaneTask, LoadRefusal, PcmReceiver, PlayWorker, PlayWorkerConfig,
    dispatcher::{DispatcherCommand, DispatcherProtocol, LaneStart, LoadRequest, Open, OpenResult},
};

#[derive(derive_more::Debug)]
#[debug("Gated")]
struct Gated {
    node: Node,
    reached: Option<oneshot::Sender<LaneFrame>>,
    release: mpsc::Receiver<()>,
    ticked: Option<oneshot::Sender<LaneFrame>>,
}

impl Open for Gated {
    type Lane = Self;
    type Opened = ();

    async fn open(self, _: Duration, _: LaneStart, _: Inbox<LaneProtocol>) -> OpenResult<(), Self> {
        Ok(((), self, FrameCount::new(0)))
    }
}

impl LaneTask for Gated {
    delegate::delegate! {
        to self.node {
            fn set_priority(&mut self, class: crate::ServiceClass);
            fn poll_commands(&mut self, cx: &mut Context<'_>) -> Poll<()>;
            fn preload_status(&mut self) -> Result<bool, LoadRefusal>;
        }
    }
}

impl Task for Gated {
    fn recycle(&mut self) {
        self.node.recycle();
        if let Some(reached) = self.reached.take() {
            reached
                .send(self.node.source.cursor())
                .expect("report maintenance");
            self.release.recv().expect("release real dispatcher tick");
        }
    }

    fn tick(&mut self) -> TickResult {
        let result = self.node.tick();
        if let Some(ticked) = self.ticked.take() {
            ticked.send(self.node.source.cursor()).expect("report tick");
            self.release.recv().expect("release dispatcher after tick");
        }
        result
    }

    delegate::delegate! {
        to self.node {
            fn priority(&self) -> Option<kithara_worker::Priority>;
        }
    }
}

fn backpressured_node() -> (Node, PcmReceiver, Sender<LaneProtocol>) {
    let (mut node, receiver, lane) = native_node();
    for _ in 0..64 {
        if node.pending.is_some() && node.source.is_preloaded() {
            break;
        }
        assert!(matches!(
            node.tick(),
            TickResult::Progress | TickResult::Backpressured
        ));
    }
    assert!(node.pending.is_some());
    assert!(node.source.is_preloaded());
    (node, receiver, lane)
}

#[kithara::test(tokio)]
async fn worker_shutdown_aborts_ready_admission_and_keeps_peer_pcm() {
    let (node, mut closing_rx, mut closing_lane) = backpressured_node();
    let (mut peer, mut peer_rx, mut peer_lane) = backpressured_node();
    let cursor = node.source.cursor();
    assert_eq!(peer.source.cursor(), cursor);
    let latency = u64::try_from(node.engine_latency().get()).expect("native latency");
    let target = at(cursor.frame + latency + 2048);
    let credits = (closing_lane.available(), peer_lane.available());
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [closing, surviving] = participants.try_into().expect("unique votes");
    let closing_seq = closing_lane
        .propose(target, speed(0.8), closing)
        .expect("closing vote");
    let peer_seq = peer_lane
        .propose(target, speed(0.8), surviving)
        .expect("surviving vote");
    peer.synchronize()
        .expect("peer prepares without changing PCM");
    assert_eq!(owner.state(), PublicationState::Preparing);
    let (ticked, tick) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let (mut loads, inbox) = channel::<DispatcherProtocol<Gated>>(ChannelConfig::builder().build());
    loads
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![DispatcherCommand::Load(Box::new(LoadRequest {
                    item: Gated {
                        node,
                        reached: None,
                        release: released,
                        ticked: Some(ticked),
                    },
                    class: crate::ServiceClass::Warm,
                    position: Duration::ZERO,
                    start: LaneStart::default(),
                    inbox: worker.lane_channel().1,
                }))],
            },
        )
        .expect("load real worker lane");
    let dispatcher = worker.start_dispatcher(inbox).expect("dispatcher");
    assert_eq!(tick.await.expect("real dispatcher tick"), cursor);
    assert_eq!(owner.state(), PublicationState::Ready);
    assert!(closing_lane.receipts().next().is_none());
    release
        .send(())
        .expect("worker continues behind its full PCM port");
    drop(dispatcher);
    kithara_platform::tokio::task::spawn_sync(move || {
        worker.shutdown_and_join().expect("worker shutdown");
    })
    .await
    .expect("join outside async poll");
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    peer.synchronize().expect("peer observes shutdown refusal");
    let receipt = closing_lane
        .receipts()
        .next()
        .expect("shutdown returns custody");
    assert_eq!(receipt.seq(), closing_seq);
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Unanswered)
    ));
    drop(receipt);
    let receipt = peer_lane
        .receipts()
        .next()
        .expect("peer receives one refusal");
    assert_eq!(receipt.seq(), peer_seq);
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Aborted)
    ));
    drop(receipt);
    assert_eq!((closing_lane.available(), peer_lane.available()), credits);
    assert!(closing_lane.receipts().next().is_none());
    assert!(peer_lane.receipts().next().is_none());
    assert!(matches!(closing_rx.pop(), Some(PcmPacket::Chunk(_))));
    let through = target.frame + 1024;
    let output = capture(&mut peer, &mut peer_rx, through);
    let (mut control, mut control_rx, _control_lane) = native_node();
    let control = capture(&mut control, &mut control_rx, through);
    assert_eq!(samples(&output, through), samples(&control, through));
    let mut end = 0;
    for chunk in output {
        assert_eq!(chunk.meta.lane_frame, end, "uninterrupted peer coverage");
        end += u64::from(chunk.meta.frames);
        assert_eq!(chunk.meta.render_revision, 0);
    }
    assert!(end >= through);
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
}

#[kithara::test(tokio)]
#[case::valid(0)]
#[case::late(1)]
#[case::stale(2)]
#[case::invalid_law(3)]
async fn real_play_worker_preserves_unprepared_arrivals_until_tick(#[case] kind: u8) {
    let (mut node, mut receiver, mut lane) = backpressured_node();
    let cursor = node.source.cursor();
    let lead = u64::try_from(node.engine_latency().get()).expect("latency") + 64;
    let target = at(if kind == 1 {
        cursor.frame - 1
    } else {
        cursor.frame + lead
    });
    let (owner, mut votes) = Publication::new(NonZeroUsize::MIN);
    let mut batch = speed(if kind == 3 { f32::NAN } else { 0.8 });
    if kind == 2 {
        let original = lane
            .send(
                When::Next,
                Batch {
                    basis: vec![(crate::LaneTarget::Speed, None)],
                    commands: Vec::new(),
                },
            )
            .expect("basis shift");
        node.synchronize().expect("apply basis shift");
        assert_eq!(
            lane.receipts().next().expect("basis receipt").seq(),
            original
        );
        batch.basis.push((crate::LaneTarget::Speed, None));
    }
    let seq = lane
        .propose(target, batch, votes.pop().expect("vote"))
        .expect("proposal");
    let (reached, maintenance) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let (ticked, tick) = oneshot::channel();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let (mut loads, inbox) = channel::<DispatcherProtocol<Gated>>(ChannelConfig::builder().build());
    loads
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![DispatcherCommand::Load(Box::new(LoadRequest {
                    item: Gated {
                        node,
                        reached: Some(reached),
                        release: released,
                        ticked: Some(ticked),
                    },
                    class: crate::ServiceClass::Warm,
                    position: Duration::ZERO,
                    start: LaneStart::default(),
                    inbox: worker.lane_channel().1,
                }))],
            },
        )
        .expect("load real decoder");
    let dispatcher = worker.start_dispatcher(inbox).expect("real worker");
    assert_eq!(
        maintenance
            .await
            .expect("poll_commands then recycle completed"),
        cursor
    );
    let before_tick = owner.state();
    let early_receipt = lane.receipts().next().map(|receipt| receipt.seq());
    release.send(()).expect("run actual dispatcher tick");
    assert_eq!(tick.await.expect("tick completed"), cursor);
    let state = owner.state();
    let outcome = lane.receipts().next().map(|receipt| {
        assert_eq!(receipt.seq(), seq);
        let (outcome, _): (Outcome<LaneProtocol>, Batch<LaneProtocol>) = receipt.into();
        outcome
    });
    release.send(()).expect("continue dispatcher");
    drop(dispatcher);
    kithara_platform::tokio::task::spawn_sync(move || {
        worker.shutdown_and_join().expect("worker stopped");
    })
    .await
    .expect("join outside async poll");
    assert!(receiver.pop().is_some(), "old PCM remains available");
    assert_eq!(
        before_tick,
        PublicationState::Preparing,
        "recycle only plans input before admission"
    );
    assert!(
        early_receipt.is_none(),
        "maintenance does not misclassify arrivals"
    );
    if kind == 0 {
        assert_eq!(
            state,
            PublicationState::Ready,
            "maintenance must not expire an unrendered window"
        );
        assert!(outcome.is_none());
    } else {
        assert_eq!(state, PublicationState::Aborted);
        assert!(matches!(outcome, Some(Outcome::Rejected(Rejection::Late))) == (kind == 1));
        assert!(matches!(outcome, Some(Outcome::Rejected(Rejection::Stale))) == (kind == 2));
        assert!(
            matches!(
                outcome,
                Some(Outcome::Rejected(Rejection::Refused(
                    TrackFailureKind::Render
                )))
            ) == (kind == 3)
        );
    }
}

#[kithara::test(tokio, tracing("kithara_render=debug,kithara_warp=debug"))]
async fn rejected_conflict_never_enters_the_real_workers_speed_law() {
    let (mut node, mut receiver, mut lane) = backpressured_node();
    let cursor = node.source.cursor();
    let latency = u64::try_from(node.engine_latency().get()).expect("latency");
    let target = at(cursor.frame + latency + 256);
    let (mut owner, mut votes) = Publication::new(NonZeroUsize::MIN);
    let mut proposal = speed(0.8);
    proposal.commands = vec![LaneCommand::SetSpeed(kithara_sync::SpeedCurve::Ramp {
        to: 0.8,
        frames: std::num::NonZeroU64::new(64).expect("ramp"),
    })];
    lane.propose(target, proposal, votes.pop().expect("vote"))
        .expect("proposal");
    node.synchronize()
        .expect("prepare while PCM is backpressured");
    owner.publish().expect("accepted future");
    let conflict = lane
        .send(When::At(at(target.frame - 64)), speed(0.9))
        .expect("conflicting arrival");
    let (reached, maintenance) = oneshot::channel();
    let (ticked, tick) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let (mut loads, inbox) = channel::<DispatcherProtocol<Gated>>(ChannelConfig::builder().build());
    loads
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![DispatcherCommand::Load(Box::new(LoadRequest {
                    item: Gated {
                        node,
                        reached: Some(reached),
                        release: released,
                        ticked: Some(ticked),
                    },
                    class: crate::ServiceClass::Warm,
                    position: Duration::ZERO,
                    start: LaneStart::default(),
                    inbox: worker.lane_channel().1,
                }))],
            },
        )
        .expect("load real decoder");
    let dispatcher = worker.start_dispatcher(inbox).expect("real worker");
    maintenance.await.expect("maintenance before tick");
    release.send(()).expect("run tick");
    tick.await.expect("tick filtered conflict");
    let receipt = lane.receipts().next().expect("conflict receipt");
    let refused = receipt.seq() == conflict
        && matches!(receipt.outcome(), Outcome::Rejected(Rejection::Aborted));
    release.send(()).expect("continue rendering");
    let mut output = Vec::new();
    for _ in 0..64 {
        kithara_test_utils::wait_until(Duration::from_millis(100), "dispatcher PCM", || {
            worker.wake();
            receiver.next_chunk_info().is_some() || receiver.is_closed()
        })
        .await
        .expect("worker responds to consumer wake");
        let packet = receiver.pop();
        let Some(PcmPacket::Chunk(chunk)) = packet else {
            panic!("real PCM: {packet:?}");
        };
        let end = chunk.meta.lane_frame + u64::from(chunk.meta.frames);
        output.push(chunk.meta);
        if end >= target.frame {
            break;
        }
    }
    assert!(
        output
            .last()
            .is_some_and(|meta| meta.lane_frame + u64::from(meta.frames) >= target.frame)
    );
    drop(dispatcher);
    kithara_platform::tokio::task::spawn_sync(move || {
        worker.shutdown_and_join().expect("worker stopped");
    })
    .await
    .expect("join outside async poll");
    assert!(refused);
    for meta in output {
        let span = meta.source_span.expect("source law");
        for offset in 0..=u64::from(meta.frames) {
            let frame = meta.lane_frame + offset;
            if frame > target.frame {
                break;
            }
            let (n, d) = span.source_ratio_at(offset).expect("source position");
            let position = num_traits::ToPrimitive::to_f64(&n).expect("numerator")
                / num_traits::ToPrimitive::to_f64(&d.get()).expect("denominator");
            let expected =
                num_traits::ToPrimitive::to_f64(&frame).expect("frame") * f64::from(0.6_f32);
            assert!(
                (position - expected).abs() <= 1e-6,
                "rejected command changed source phase at {frame}: {position} vs {expected}"
            );
        }
    }
}
