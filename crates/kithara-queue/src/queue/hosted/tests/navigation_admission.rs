//! Navigation and retirement while a queue track holds a shared tempo child.
//! Every command reaches the track's admission seam, and a refusal leaves the
//! identities and the transition it found.

use std::num::NonZeroUsize;

use kithara_command::{Inbox, Publication, PublicationState};
use kithara_events::TrackId;
use kithara_play::{CrossfadeSettings, Position, Track, TrackCommand};
use kithara_render::{
    LaneApplied, LaneProtocol,
    bridge::{DeckEvent, Fade, Slot, SlotMark},
};
use kithara_signal::{FrameCount, SegmentId, SessionFrame};
use kithara_sync::SpeedCurve;
use kithara_worker::Worker;

use super::*;
use crate::{
    AdvanceReason,
    CrossfadeLength::Seconds,
    Transition,
    mock::{
        answer_loaded, answer_open, finish, fixture_chunk, fixture_uri, load_seq,
        pending_selection, requested_load, selected_load_seq, synthetic_loaded, synthetic_request,
        tick_fixture,
    },
    queue::types::TargetBound,
};

/// The session frame of a shared tempo child: far enough ahead that its lane
/// holds the custody until the test applies it.
const CUSTODY: i64 = 1_000_000;

fn lane_at(frame: i64) -> LaneFrame {
    LaneFrame {
        segment: SegmentId::FIRST,
        frame: u64::try_from(frame).expect("a lane frame on the session axis"),
    }
}

/// The lane of the sounding track, idle here where a worker would run it.
struct HeldLane(Inbox<LaneProtocol>);

impl HeldLane {
    /// Applies the next batch the lane holds at its frame, answering the
    /// track's lane: a published child, or the batch a command left for the
    /// next block.
    fn apply(&mut self, at: i64) {
        self.0
            .next_due(lane_at(at), 1)
            .expect("the batch the lane holds")
            .apply(LaneApplied {
                source_basis: None,
                engine_latency: FrameCount::new(0),
                ready: None,
            });
    }

    /// Lets the lane judge its proposals, as a worker does before a block.
    fn judge(&mut self) -> bool {
        self.0.prepare_timed(lane_at(0), |_| Ok(()))
    }
}

/// A queue whose first fixture track sounds; the test holds that track's lane.
struct Custody {
    queue: Queue<TestPools>,
    deck: mock::DeckRig<TestPools>,
    lane: HeldLane,
    first: TrackId,
    second: TrackId,
    directory: QueueFixture,
}

impl Custody {
    fn apply(&mut self, command: QueueCommand<TestPools>) -> Result<Option<Seq>, PlayError> {
        self.pass(|queue, out| Player::apply(queue, command, out))
    }

    async fn finish(self) {
        let Self {
            queue,
            deck,
            lane,
            directory,
            ..
        } = self;
        drop((queue, deck, lane));
        directory.finish().await;
    }

    /// Batches the track's lane still takes.
    fn lane_room(&mut self, id: TrackId) -> usize {
        self.with_track(id, |track, _| track.snapshot().as_ref().lane_room)
    }

    fn pass<Value>(
        &mut self,
        run: impl FnOnce(&mut Queue<TestPools>, &mut Outbox<'_>) -> Value,
    ) -> Value {
        let output = mock::output(None).get();
        let deck = self.queue.deck.mixer.clone();
        let pass = DeckPass {
            mix: self.queue.deck.mix,
            suspended: false,
            now: SessionFrame::new(0),
            delivery: FrameCount::new(128),
            deck_delivery: FrameCount::new(128),
            output: &output,
            deck: &deck,
            planned_tempo: &mock::planned_tempo(),
        };
        let mut scope = self.deck.ring.scope(self.deck.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut self.deck.dispatcher).in_pass(pass);
        self.queue.clock = out.pass().map(|pass| (pass.now, pass.delivery));
        run(&mut self.queue, &mut out)
    }

    /// Loads the successor until it holds its media on the deck, ahead of the
    /// current track.
    fn preload(&mut self) {
        let second = self.second;
        self.preload_id(second);
        self.pass(|queue, _| {
            let held = queue
                .active
                .position(|active| active.item == second)
                .expect("the successor is on the deck");
            let active = queue.active.get(held).expect("the loaded successor");
            assert_eq!(
                (active.role, active.load.is_none()),
                (Role::Preloaded, true),
                "the successor waits with its media and no open load"
            );
        });
    }

    /// Loads `id` until it holds its media on the deck.
    fn preload_id(&mut self, id: TrackId) {
        let output = mock::output(None).get();
        self.pass(|queue, out| queue.load_track(id, Role::Preloaded, Some(&output), out))
            .expect("the track loads ahead");
        let seq = load_seq(&self.queue, id);
        let (loaded, _packets) =
            synthetic_request(&self.queue, &mut self.deck, seq, fixture_chunk());
        answer_open(&mut self.queue, &mut self.deck, seq, loaded);
        finish(&mut self.queue, &mut self.deck);
    }

    /// The speed a track built now inherits: an accepted child shows here
    /// before its lane applies it.
    fn projected_speed(&mut self, id: TrackId) -> f32 {
        self.with_track(id, |track, _| track.projected().speed())
    }

    /// Proposes the Host's shared tempo child on the sounding track, as its
    /// deck does for a root tempo.
    fn propose(&mut self) -> (Publication, Seq) {
        let (owner, mut votes) = Publication::new(NonZeroUsize::MIN);
        let participant = votes.pop().expect("the track's lane vote");
        let seq = self
            .with_track(self.first, |track, out| {
                track.apply(
                    TrackCommand::ProposeSpeed {
                        speed: SpeedCurve::Constant(2.0),
                        at: SessionFrame::new(CUSTODY),
                        participant,
                    },
                    out,
                )
            })
            .expect("the sounding track takes one proposal")
            .expect("the proposal's native identity");
        (owner, seq)
    }

    /// The lane votes and the operation owner publishes: the track holds its
    /// child until the lane's receipt.
    fn publish(&mut self, owner: &mut Publication) {
        assert!(self.lane.judge(), "the lane voted");
        assert_eq!(owner.state(), PublicationState::Ready);
        owner.publish().expect("the vote published the child");
        self.tick(self.first);
        assert_eq!(self.projected_speed(self.first), 2.0);
    }

    /// The lane votes and the operation owner publishes, without the sounding
    /// track's next turn: the published child stands until that turn accepts it.
    fn publish_before_turn(&mut self, owner: &mut Publication) {
        assert!(self.lane.judge(), "the lane voted");
        assert_eq!(owner.state(), PublicationState::Ready);
        owner.publish().expect("the vote published the child");
    }

    /// The lane applies the child on its frame and the track takes the receipt.
    fn release(&mut self) {
        self.lane.apply(CUSTODY);
        self.tick(self.first);
    }

    fn slot(&self, id: TrackId) -> Slot {
        self.queue
            .active
            .iter()
            .find(|active| active.item == id)
            .expect("the track holds a deck slot")
            .slot
    }

    async fn sounding(worker: &Worker) -> Self {
        let (mut queue, first, second, mut deck, directory) = pending_selection(worker);
        let seq = selected_load_seq(&queue);
        let request = requested_load(&mut deck, seq);
        let (loaded, _packets) = synthetic_loaded(
            seq,
            &fixture_uri(directory.path(), "entry.wav"),
            fixture_chunk(),
        );
        let lane = HeldLane(request.inbox);
        answer_loaded(&mut queue, &mut deck, loaded);
        finish(&mut queue, &mut deck);
        assert_eq!(queue.current, Some(first));
        let mut custody = Self {
            queue,
            deck,
            lane,
            first,
            second,
            directory,
        };
        let slot = custody.slot(custody.first);
        custody.queue.deck.mixer.slots[usize::from(slot.get())].mark = Some(SlotMark {
            session: SessionFrame::new(0),
            lane: lane_at(0),
            position: Position::ZERO,
        });
        custody.tick(custody.first);
        custody
    }

    fn tick(&mut self, id: TrackId) {
        self.with_track(id, |track, out| track.tick(SessionFrame::new(0), out));
    }

    fn with_track<Value>(
        &mut self,
        id: TrackId,
        run: impl FnOnce(&mut kithara_play::PlayerImpl, &mut Outbox<'_>) -> Value,
    ) -> Value {
        self.pass(|queue, out| {
            let track = queue
                .tracks_mut()
                .find(|track| track.snapshot().as_ref().item == id)
                .expect("the queue holds this track");
            run(track, out)
        })
    }

    /// Admits an exact crossfade of the preloaded successor. No tempo child is
    /// published. The returned handover is that fade.
    fn arm_exact_crossfade(&mut self, frame: SessionFrame) -> Seq {
        let entered = self
            .apply(QueueCommand::Next {
                transition: Transition::Crossfade,
                at: When::At(frame),
            })
            .expect("the future crossfade is admitted")
            .expect("the native fade");
        self.expect_pending_crossfade(frame, entered);
        let successor = self.second;
        self.pass(move |queue, _| {
            let target = queue.target.expect("the crossfade is armed");
            assert!(
                target.transition == Transition::Crossfade && !target.settings.duration.is_zero(),
                "the armed handover of {successor} is a crossfade"
            );
        });
        entered
    }

    /// The manual exact crossfade `fade` is still the pending handover.
    fn expect_pending_crossfade(&mut self, frame: SessionFrame, fade: Seq) {
        let successor = self.second;
        self.pass(move |queue, _| {
            let target = queue.target.expect("the crossfade stays armed");
            assert_eq!(
                (
                    target.to,
                    target.auto,
                    target.bound,
                    target.stale,
                    target.transition,
                    queue.pending_handover.map(|pending| pending.seq),
                ),
                (
                    successor,
                    false,
                    Some(TargetBound::At(frame)),
                    None,
                    Transition::Crossfade,
                    Some(fade),
                )
            );
        });
    }
}

/// How a request reaches a held successor.
#[derive(Clone, Copy, Debug)]
enum Press {
    Next,
    Select,
}

impl Press {
    fn command(self, successor: TrackId) -> QueueCommand<TestPools> {
        match self {
            Self::Next => QueueCommand::Next {
                transition: Transition::None,
                at: When::Next,
            },
            Self::Select => QueueCommand::Select {
                id: successor,
                transition: Transition::None,
            },
        }
    }
}

#[kithara::test(tokio)]
#[case::next(Press::Next)]
#[case::select(Press::Select)]
async fn a_held_successor_waits_for_the_published_speed_of_the_current_track(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] press: Press,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    assert!(
        matches!(custody.apply(press.command(second)), Ok(None)),
        "the request is accepted; the handover waits for the outstanding publication"
    );
    custody.pass(|queue, _| {
        assert_eq!(queue.target.map(|target| target.to), Some(second));
        assert!(
            queue.pending_handover.is_none(),
            "nothing entered over the track's held child"
        );
        assert_eq!(
            queue.tracks.status(second),
            Some(&TrackStatus::Loaded),
            "the successor keeps its identity"
        );
        let held = queue
            .active
            .position(|active| active.item == second)
            .expect("the successor stays on the deck");
        assert_eq!(
            queue.active.get(held).expect("successor").role,
            Role::Incoming
        );
    });
    assert!(
        matches!(
            custody.apply(QueueCommand::Seek {
                to: Position::from_millis(10),
            }),
            Err(PlayError::NotReady)
        ),
        "the current track still holds its child"
    );
    tick_fixture(&mut custody.queue, &mut custody.deck);
    custody.pass(|queue, _| {
        assert!(
            queue.pending_handover.is_none(),
            "an owner turn does not force the entry"
        );
    });

    custody.release();
    tick_fixture(&mut custody.queue, &mut custody.deck);
    custody.pass(|queue, _| {
        assert_eq!(
            queue.pending_handover.map(|pending| pending.item),
            Some(second),
            "the first owner turn after the receipt enters the successor"
        );
    });
    finish(&mut custody.queue, &mut custody.deck);
    assert_eq!(custody.queue.current, Some(second));
    custody.finish().await;
}

#[derive(Clone, Copy, Debug)]
enum Conflict {
    Next,
    Seek,
    Pause,
}

#[kithara::test(tokio)]
#[case::handover(Conflict::Next)]
#[case::seek(Conflict::Seek)]
#[case::pause(Conflict::Pause)]
async fn navigation_cancels_an_unpublished_tempo_child(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] conflict: Conflict,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let room = custody.lane_room(custody.first);
    let (owner, _child) = custody.propose();
    let reserved = custody.lane_room(custody.first);
    assert!(reserved < room, "the proposal holds a lane credit");
    assert_eq!(
        custody.projected_speed(custody.first),
        1.0,
        "an unpublished child changes no accepted setting"
    );

    let command = match conflict {
        Conflict::Next => QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        },
        Conflict::Seek => QueueCommand::Seek {
            to: Position::from_millis(10),
        },
        Conflict::Pause => QueueCommand::Pause { at: When::Next },
    };
    assert!(
        custody
            .apply(command)
            .expect("the command is admitted")
            .is_some(),
        "the command reached an executor"
    );
    assert_eq!(
        owner.state(),
        PublicationState::Aborted,
        "the conflicting command returned the operation its vote"
    );
    // A Seek posts its own segment batch on the sounding track's lane, and
    // that batch holds a credit until the lane takes it.
    let posted = usize::from(matches!(conflict, Conflict::Seek));
    assert_eq!(
        custody.lane_room(custody.first),
        reserved - posted,
        "the withdrawn proposal holds its credit until the lane answers it"
    );
    assert!(
        custody.lane.judge(),
        "the lane answers its withdrawn proposal"
    );
    custody.tick(custody.first);
    assert_eq!(
        custody.lane_room(custody.first),
        reserved + 1 - posted,
        "the vote's credit returns to the lane"
    );
    if let Conflict::Seek = conflict {
        custody.lane.apply(0);
        custody.tick(custody.first);
        assert_eq!(
            custody.lane_room(custody.first),
            room,
            "the Seek's own batch returns its credit once the lane takes it"
        );
    }
    if let Conflict::Next = conflict {
        custody.pass(|queue, _| {
            assert_eq!(
                queue.pending_handover.map(|pending| pending.item),
                Some(second),
                "the handover entered at once"
            );
        });
    }
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn transport_refused_by_a_published_speed_leaves_the_armed_transition(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    let (first, second) = (custody.first, custody.second);
    custody
        .apply(QueueCommand::Select {
            id: second,
            transition: Transition::None,
        })
        .expect("the successor is armed while its source opens");
    assert_eq!(
        custody
            .queue
            .target
            .map(|target| (target.to, target.playing)),
        Some((second, true))
    );
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    assert!(matches!(
        custody.apply(QueueCommand::Pause { at: When::Next }),
        Err(PlayError::NotReady)
    ));
    assert!(matches!(
        custody.apply(QueueCommand::Seek {
            to: Position::from_millis(10),
        }),
        Err(PlayError::NotReady)
    ));
    assert!(
        matches!(
            custody.apply(QueueCommand::Select {
                id: first,
                transition: Transition::None,
            }),
            Err(PlayError::NotReady)
        ),
        "resuming the sounding item waits for its child too"
    );
    custody.pass(|queue, _| {
        assert_eq!(
            queue.target.map(|target| (target.to, target.playing)),
            Some((second, true)),
            "three refused commands leave the armed transition as it was"
        );
    });

    custody.release();
    custody
        .apply(QueueCommand::Pause { at: When::Next })
        .expect("the pause follows the receipt")
        .expect("the native stop");
    custody.pass(|queue, _| {
        assert_eq!(
            queue.target.map(|target| (target.to, target.playing)),
            Some((second, false)),
            "the admitted pause reaches the armed transition"
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn removing_the_sounding_item_waits_for_its_published_speed(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let (first, second) = (custody.first, custody.second);
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    custody
        .apply(QueueCommand::Remove(first))
        .expect("the item leaves the queue");
    custody.pass(|queue, _| {
        assert!(
            queue
                .tracks
                .records()
                .iter()
                .all(|record| record.id != first),
            "the removal completed"
        );
        assert_eq!(queue.target.map(|target| target.to), Some(second));
        assert_eq!(
            queue.tracks.status(second),
            Some(&TrackStatus::Loaded),
            "the neighbour keeps its identity"
        );
        assert!(queue.pending_handover.is_none());
    });

    custody.release();
    tick_fixture(&mut custody.queue, &mut custody.deck);
    finish(&mut custody.queue, &mut custody.deck);
    assert_eq!(custody.queue.current, Some(second));
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn clearing_the_queue_returns_an_unpublished_tempo_vote(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    let first = custody.first;
    let room = custody.lane_room(first);
    let (owner, _child) = custody.propose();
    assert_eq!(owner.state(), PublicationState::Preparing);

    custody
        .apply(QueueCommand::RemoveAll)
        .expect("every track is released");
    assert_eq!(
        owner.state(),
        PublicationState::Aborted,
        "retirement returns the operation its vote"
    );
    assert!(
        custody.lane.judge(),
        "the lane answers its withdrawn proposal"
    );
    custody.tick(first);
    assert_eq!(custody.lane_room(first), room);
    custody.pass(|queue, _| assert!(queue.tracks.records().is_empty()));
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn a_timed_next_is_refused_while_the_current_track_holds_its_published_speed(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);
    let frame = SessionFrame::new(4_096);

    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused, not deferred"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.target.is_none(),
            "the refusal queues no future target"
        );
        assert!(queue.pending_handover.is_none());
        let held = queue
            .active
            .position(|active| active.item == second)
            .expect("the successor stays on the deck");
        assert_eq!(
            (
                queue.active.get(held).expect("successor").role,
                queue.tracks.status(second),
            ),
            (Role::Preloaded, Some(&TrackStatus::Loaded)),
            "the successor waits where and as it did"
        );
    });

    custody.release();
    let entered = custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(frame),
        })
        .expect("the exact entry follows the receipt")
        .expect("the native handover");
    custody.pass(move |queue, _| {
        assert_eq!(
            queue.target.map(|target| target.bound),
            Some(Some(TargetBound::At(frame))),
            "the admitted entry keeps its requested frame"
        );
        assert_eq!(
            queue.pending_handover.map(|pending| pending.seq),
            Some(entered)
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_unready_timed_next_is_refused_and_keeps_its_successor(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    let (first, second) = (custody.first, custody.second);
    let before = custody.queue.tracks.status(second).cloned();
    assert!(matches!(
        custody.apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::Deferred,
        }),
        Err(PlayError::Untimed)
    ));
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(SessionFrame::new(4_096)),
            }),
            Err(PlayError::NotReady)
        ),
        "no successor holds its entry on that frame"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.target.is_none(),
            "a refused timed Next queues no future target"
        );
        assert_eq!(queue.current, Some(first));
        assert_eq!(queue.tracks.status(second), before.as_ref());
        assert_eq!(queue.selectable_ids(), [first, second]);
    });
    assert_eq!(custody.queue.control().current_index(), Some(0));

    custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        })
        .expect("the untimed Next contract is unchanged");
    assert_eq!(custody.queue.target.map(|target| target.to), Some(second));
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_refuses_over_an_armed_automatic(#[by_ref] worker_owner: &WorkerOwner) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    // The automatic end-of-track transition is armed for the successor and
    // cannot enter over the published child. Its crossfade keeps it from
    // chaining onto the successor, which never reaches the sounding track.
    let output = mock::output(None).get();
    custody
        .pass(|queue, out| {
            queue.next_target(
                Transition::CrossfadeWith {
                    settings: CrossfadeSettings {
                        duration: Seconds(0.01),
                        ..CrossfadeSettings::default()
                    },
                },
                AdvanceReason::NaturalEof,
                When::Next,
                true,
                Some(&output),
                out,
            )
        })
        .expect("the automatic transition is admitted");
    custody.pass(|queue, _| {
        assert!(
            queue
                .target
                .is_some_and(|target| target.auto && target.to == second),
            "the automatic transition is armed for the successor"
        );
        assert!(queue.pending_handover.is_none());
    });

    let frame = SessionFrame::new(4_096);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused over the armed automatic"
    );
    custody.pass(|queue, _| {
        let target = queue.target.expect("the automatic transition stays armed");
        assert!(target.auto, "the refusal restores the target as it stood");
        assert_ne!(target.bound, Some(TargetBound::At(frame)));
        assert!(queue.pending_handover.is_none());
        let held = queue
            .active
            .position(|active| active.item == second)
            .expect("the successor stays on the deck");
        assert_eq!(
            queue.active.get(held).expect("successor").role,
            Role::Incoming,
            "the armed automatic keeps its successor as it promoted it"
        );
    });

    custody.release();
    let entered = custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(frame),
        })
        .expect("the exact entry follows the receipt")
        .expect("the native handover");
    custody.pass(move |queue, _| {
        assert_eq!(
            queue.target.map(|target| (target.bound, target.auto)),
            Some((Some(TargetBound::At(frame)), false)),
            "the admitted entry keeps its requested frame"
        );
        assert_eq!(
            queue.pending_handover.map(|pending| pending.seq),
            Some(entered)
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_refuses_before_it_releases_an_idle_preload(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let third = TrackId::allocate();
    let third_source = fixture_uri(custody.directory.path(), "third.wav");
    custody
        .apply(QueueCommand::Append {
            id: third,
            source: third_source.into(),
            position: Position::ZERO,
        })
        .expect("the third item is queued");
    custody.preload_id(third);
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    let frame = SessionFrame::new(4_096);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused before it releases the idle preload"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.target.is_none(),
            "the refusal queues no future target"
        );
        assert!(queue.pending_handover.is_none());
        let held = queue
            .active
            .position(|active| active.item == second)
            .expect("the successor stays on the deck");
        assert_eq!(
            queue.active.get(held).expect("successor").role,
            Role::Preloaded,
            "the successor waits where and as it did"
        );
        let idle = queue
            .active
            .position(|active| active.item == third)
            .expect("the idle preload stays on the deck");
        assert_eq!(
            (
                queue.active.get(idle).expect("idle preload").role,
                queue.tracks.status(third),
            ),
            (Role::Preloaded, Some(&TrackStatus::Loaded)),
            "and so does the idle preload"
        );
    });

    custody.release();
    let entered = custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(frame),
        })
        .expect("the exact entry follows the receipt")
        .expect("the native handover");
    custody.pass(move |queue, _| {
        assert_eq!(
            queue.target.map(|target| (target.to, target.bound)),
            Some((second, Some(TargetBound::At(frame)))),
            "the admitted entry keeps its requested frame"
        );
        assert_eq!(
            queue.pending_handover.map(|pending| pending.seq),
            Some(entered)
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_refuses_a_parked_successor_without_seating_it(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let third = TrackId::allocate();
    let third_source = fixture_uri(custody.directory.path(), "third.wav");
    custody
        .apply(QueueCommand::Append {
            id: third,
            source: third_source.into(),
            position: Position::ZERO,
        })
        .expect("the third item is queued");
    let seq = load_seq(&custody.queue, third);
    let (loaded, _packets) =
        synthetic_request(&custody.queue, &mut custody.deck, seq, fixture_chunk());
    answer_open(&mut custody.queue, &mut custody.deck, seq, loaded);
    finish(&mut custody.queue, &mut custody.deck);
    custody
        .apply(QueueCommand::Remove(second))
        .expect("the parked successor is next");
    custody.pass(|queue, _| {
        assert!(
            queue
                .active
                .parked_iter()
                .any(|parked| parked.item == third),
            "the successor waits off the deck"
        );
    });
    // The sounding track holds a published child, so the exact entry over the
    // parked successor is refused before it takes a seat.
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    let frame = SessionFrame::new(4_096);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused before the parked successor can take its frame"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.target.is_none(),
            "the refusal queues no future target"
        );
        assert!(queue.pending_handover.is_none());
        assert!(
            queue
                .active
                .parked_iter()
                .any(|parked| parked.item == third),
            "the successor waits off the deck as it did"
        );
        assert!(queue.incoming_index(third).is_none(), "and is not seated");
    });

    custody.release();
    custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        })
        .expect("the untimed entry seats the parked successor");
    custody.pass(|queue, _| {
        assert_eq!(queue.target.map(|target| target.to), Some(third));
        assert!(queue.incoming_index(third).is_some());
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_is_refused_before_the_sounding_track_takes_its_turn(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let third = TrackId::allocate();
    let third_source = fixture_uri(custody.directory.path(), "third.wav");
    custody
        .apply(QueueCommand::Append {
            id: third,
            source: third_source.into(),
            position: Position::ZERO,
        })
        .expect("the third item is queued");
    let seq = load_seq(&custody.queue, third);
    let (loaded, _packets) =
        synthetic_request(&custody.queue, &mut custody.deck, seq, fixture_chunk());
    answer_open(&mut custody.queue, &mut custody.deck, seq, loaded);
    finish(&mut custody.queue, &mut custody.deck);
    custody
        .apply(QueueCommand::Remove(second))
        .expect("the parked successor is next");
    // The votes published the child and the sounding track has not taken its
    // turn to accept it: its custody stands all the same.
    let (mut owner, _child) = custody.propose();
    custody.publish_before_turn(&mut owner);

    let frame = SessionFrame::new(4_096);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused before the sounding track takes its turn"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.target.is_none(),
            "the refusal queues no future target"
        );
        assert!(queue.pending_handover.is_none());
        assert!(
            queue
                .active
                .parked_iter()
                .any(|parked| parked.item == third),
            "the successor waits off the deck as it did"
        );
        assert!(queue.incoming_index(third).is_none(), "and is not seated");
    });

    custody.tick(custody.first);
    custody.release();
    custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(frame),
        })
        .expect("the exact entry follows the receipt");
    custody.pass(|queue, _| {
        assert_eq!(
            queue.target.map(|target| (target.to, target.bound)),
            Some((third, Some(TargetBound::At(frame)))),
            "the admitted entry keeps its requested frame"
        );
        assert!(
            queue.incoming_index(third).is_some(),
            "and seats the successor"
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_withdraws_an_unpublished_child_before_it_commits(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let third = TrackId::allocate();
    let third_source = fixture_uri(custody.directory.path(), "third.wav");
    custody
        .apply(QueueCommand::Append {
            id: third,
            source: third_source.into(),
            position: Position::ZERO,
        })
        .expect("the third item is queued");
    let seq = load_seq(&custody.queue, third);
    let (loaded, _packets) =
        synthetic_request(&custody.queue, &mut custody.deck, seq, fixture_chunk());
    answer_open(&mut custody.queue, &mut custody.deck, seq, loaded);
    finish(&mut custody.queue, &mut custody.deck);
    custody
        .apply(QueueCommand::Remove(second))
        .expect("the parked successor is next");
    // The proposal stands unpublished: its lane has not voted yet.
    let (mut owner, _child) = custody.propose();

    let frame = SessionFrame::new(4_096);
    custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(frame),
        })
        .expect("the entry withdraws the unpublished child and commits");

    // The lane votes after the entry committed: the decision the entry
    // withdrew can no longer publish behind it.
    let _ = custody.lane.judge();
    assert_eq!(
        owner.state(),
        PublicationState::Aborted,
        "the entry returned the operation its vote"
    );
    assert!(
        owner.publish().is_err(),
        "the withdrawn child cannot publish after the entry"
    );
    custody.pass(|queue, _| {
        assert_eq!(
            queue.target.map(|target| (target.to, target.bound)),
            Some((third, Some(TargetBound::At(frame)))),
            "the entry kept its requested frame"
        );
        assert!(
            queue.incoming_index(third).is_some(),
            "and seated the successor"
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_refuses_a_successor_that_cannot_enter(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    // No published child stands in the way here: the ended successor is the
    // only reason the exact entry cannot proceed.
    custody
        .apply(QueueCommand::SetActionAtItemEnd(ActionAtItemEnd::None))
        .expect("the queue holds the ended successor");
    let slot = custody.slot(second);
    custody
        .deck
        .mixer
        .report(DeckEvent::Ended {
            slot,
            at: SessionFrame::new(1_024),
        })
        .expect("the deck reports the successor's end");
    tick_fixture(&mut custody.queue, &mut custody.deck);
    let before = custody.queue.tracks.status(second).cloned();

    let frame = SessionFrame::new(4_096);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused while the successor cannot enter"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.target.is_none(),
            "the refusal queues no future target"
        );
        assert!(queue.pending_handover.is_none());
        assert_eq!(queue.tracks.status(second), before.as_ref());
        assert!(queue.incoming_index(second).is_none());
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_refuses_over_a_waiting_standing_transition(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let third = TrackId::allocate();
    let third_source = fixture_uri(custody.directory.path(), "third.wav");
    custody
        .apply(QueueCommand::Append {
            id: third,
            source: third_source.into(),
            position: Position::ZERO,
        })
        .expect("the third item is queued");
    // The sounding track holds a published child, so the pressed Next is
    // accepted and waits: it stands as the transition an exact entry meets.
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::Next,
            }),
            Ok(None)
        ),
        "the untimed request waits for the outstanding publication"
    );
    custody.preload_id(third);
    custody.pass(|queue, _| {
        let target = queue.target.expect("the standing transition stays armed");
        assert_eq!((target.to, target.auto), (second, false));
        assert!(queue.pending_handover.is_none());
    });

    let frame = SessionFrame::new(4_096);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused over the standing transition"
    );
    custody.pass(|queue, _| {
        let target = queue.target.expect("the standing transition stays armed");
        assert_eq!((target.to, target.auto), (second, false));
        assert_ne!(target.bound, Some(TargetBound::At(frame)));
        assert!(queue.pending_handover.is_none());
        let standing = queue
            .active
            .position(|active| active.item == second)
            .expect("the standing successor stays on the deck");
        assert_eq!(
            queue.active.get(standing).expect("successor").role,
            Role::Incoming,
            "the standing transition keeps its successor as it promoted it"
        );
        let asked = queue
            .active
            .position(|active| active.item == third)
            .expect("the successor of the request stays on the deck");
        assert_eq!(
            queue.active.get(asked).expect("successor").role,
            Role::Preloaded,
            "and the refused entry seated nothing"
        );
    });

    custody.release();
    let entered = custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(frame),
        })
        .expect("the exact entry follows the receipt")
        .expect("the native handover");
    custody.pass(move |queue, _| {
        assert_eq!(
            queue.target.map(|target| (target.to, target.bound)),
            Some((third, Some(TargetBound::At(frame)))),
            "the admitted entry keeps its requested frame"
        );
        assert_eq!(
            queue.pending_handover.map(|pending| pending.seq),
            Some(entered)
        );
        assert!(
            queue.incoming_index(second).is_none(),
            "the standing transition is retired"
        );
        assert_eq!(
            queue.tracks.status(second),
            Some(&TrackStatus::Cancelled),
            "and its item leaves the deck with it"
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_entry_is_refused_over_a_chained_automatic_it_would_withdraw(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;

    // The automatic end-of-track transition chains onto the successor and
    // enters at once, so its handover stands in flight.
    let output = mock::output(None).get();
    custody
        .pass(|queue, out| {
            queue.next_target(
                Transition::None,
                AdvanceReason::NaturalEof,
                When::Next,
                true,
                Some(&output),
                out,
            )
        })
        .expect("the automatic transition is admitted");
    custody.pass(|queue, _| {
        let target = queue.target.expect("the automatic transition stays armed");
        assert!(
            target.auto && target.chained,
            "the automatic chained onto the successor"
        );
        assert_eq!(
            queue.pending_handover.map(|pending| pending.item),
            Some(second)
        );
    });

    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    let frame = SessionFrame::new(4_096);
    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry is refused over the chained automatic"
    );
    custody.pass(|queue, _| {
        let target = queue.target.expect("the chained automatic stays armed");
        assert!(
            target.auto && target.chained,
            "the refusal withdrew nothing"
        );
        assert_ne!(target.bound, Some(TargetBound::At(frame)));
        assert_eq!(
            queue.pending_handover.map(|pending| pending.item),
            Some(second),
            "and the handover it submitted stands"
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn a_refused_pause_or_seek_keeps_a_staged_source_change(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    let first = custody.first;
    custody
        .apply(QueueCommand::ReplaceSource {
            id: first,
            source: fixture_uri(custody.directory.path(), "replacement.wav").into(),
        })
        .expect("the source change is staged");
    custody.pass(|queue, _| {
        assert!(queue.tracks.is_changing_source(first));
        assert_eq!(queue.target.map(|target| target.to), Some(first));
    });
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);

    assert!(
        matches!(
            custody.apply(QueueCommand::Pause { at: When::Next }),
            Err(PlayError::NotReady)
        ),
        "the sounding track refuses the stop"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.tracks.is_changing_source(first),
            "the refused stop keeps the staged change"
        );
        assert_eq!(queue.target.map(|target| target.to), Some(first));
    });
    assert!(
        matches!(
            custody.apply(QueueCommand::Seek {
                to: Position::from_millis(10),
            }),
            Err(PlayError::NotReady)
        ),
        "the sounding track refuses the seek"
    );
    custody.pass(|queue, _| {
        assert!(
            queue.tracks.is_changing_source(first),
            "the refused seek keeps the staged change"
        );
        assert_eq!(queue.target.map(|target| target.to), Some(first));
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn a_same_frame_hard_cut_replaces_a_pending_manual_crossfade(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    // Two items and no published tempo child. The exact crossfade is the
    // manual handover of the successor. A hard cut at that same frame replaces
    // it: the fade is answered stale, then the hard cut enters on that frame.
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let frame = SessionFrame::new(4_096);
    let fade = custody.arm_exact_crossfade(frame);
    let fade_profile = custody
        .pass(|queue, _| queue.target.expect("the armed crossfade").settings)
        .admit(frame, Some(&mock::planned_tempo()))
        .expect("the crossfade profile");

    custody
        .apply(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(frame),
        })
        .expect("the same-frame hard cut replaces the pending crossfade");
    let hard_profile = custody
        .pass(|queue, _| {
            let target = queue.target.expect("the successor stays the target");
            assert_eq!(
                (target.to, target.bound, target.stale, target.transition),
                (
                    second,
                    Some(TargetBound::At(frame)),
                    Some(fade),
                    Transition::None,
                )
            );
            assert!(target.settings.duration.is_zero());
            assert_eq!(
                queue.pending_handover.map(|pending| pending.seq),
                Some(fade),
                "the fade stays pending until the deck answers it"
            );
            target.settings
        })
        .admit(frame, Some(&mock::planned_tempo()))
        .expect("the hard cut profile");

    let withdrawn = custody
        .deck
        .block(SessionFrame::new(512), 0.0)
        .expect("the withdrawal block");
    assert!(
        withdrawn.iter().any(|receipt| {
            receipt.seq() == fade
                && matches!(receipt.outcome(), Outcome::Rejected(Rejection::Stale))
                && receipt.batch().commands.iter().any(|part| match part {
                    DeckPart::Start {
                        fade: Fade::Crossfade(envelope),
                        ..
                    }
                    | DeckPart::Fade { envelope, .. } => envelope == &fade_profile,
                    _ => false,
                })
        }),
        "the armed crossfade is answered stale"
    );
    for receipt in withdrawn {
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        with_outbox(&mut custody.queue, &mut custody.deck, |queue, out| {
            Player::settle(
                queue,
                TrackReceipt::Deck {
                    seq,
                    outcome: &outcome,
                    batch: &mut batch,
                },
                out,
            );
        });
    }

    let hard_cut = custody.pass(|queue, _| {
        let target = queue.target.expect("the hard cut stays on its frame");
        assert_eq!(
            (target.to, target.bound, target.transition, target.stale),
            (second, Some(TargetBound::At(frame)), Transition::None, None)
        );
        let pending = queue
            .pending_handover
            .expect("the hard cut is submitted after the fade goes stale");
        assert_eq!(pending.item, second);
        assert_ne!(pending.seq, fade);
        pending.seq
    });
    let entered = custody.deck.block(frame, 0.0).expect("the hard cut block");
    assert!(
        entered.iter().any(|receipt| {
            receipt.seq() == hard_cut
                && matches!(receipt.outcome(), Outcome::Applied { at, .. } if *at == frame)
                && receipt.batch().commands.iter().any(|part| {
                    matches!(
                        part,
                        DeckPart::Start {
                            fade: Fade::Crossfade(envelope),
                            ..
                        } if envelope == &hard_profile
                    )
                })
        }),
        "the replacement is a hard cut on the requested frame"
    );
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn a_different_frame_or_untimed_next_leaves_a_pending_manual_crossfade(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let frame = SessionFrame::new(4_096);
    let fade = custody.arm_exact_crossfade(frame);

    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(SessionFrame::new(8_192)),
            }),
            Err(PlayError::NotReady)
        ),
        "another frame does not replace the pending crossfade"
    );
    custody.expect_pending_crossfade(frame, fade);

    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::Next,
            }),
            Ok(None)
        ),
        "an untimed next does not replace the pending crossfade"
    );
    custody.expect_pending_crossfade(frame, fade);
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn a_different_item_exact_next_leaves_a_pending_manual_crossfade(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let third = TrackId::allocate();
    let third_source = fixture_uri(custody.directory.path(), "third.wav");
    custody
        .apply(QueueCommand::Append {
            id: third,
            source: third_source.into(),
            position: Position::ZERO,
        })
        .expect("the third item is queued");
    custody.preload_id(third);
    let frame = SessionFrame::new(4_096);
    let fade = custody.arm_exact_crossfade(frame);
    let third_role = custody.pass(|queue, _| {
        let held = queue
            .active
            .position(|active| active.item == third)
            .expect("the other item is on the deck");
        queue.active.get(held).expect("the other item").role
    });

    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry of another prepared item stays refused"
    );
    custody.expect_pending_crossfade(frame, fade);
    custody.pass(|queue, _| {
        let held = queue
            .active
            .position(|active| active.item == third)
            .expect("the other item stays on the deck");
        assert_eq!(
            queue.active.get(held).expect("the other item").role,
            third_role,
            "the other item keeps the role it held"
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_unprepared_exact_next_leaves_a_pending_manual_crossfade(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let third = TrackId::allocate();
    let third_source = fixture_uri(custody.directory.path(), "third.wav");
    custody
        .apply(QueueCommand::Append {
            id: third,
            source: third_source.into(),
            position: Position::ZERO,
        })
        .expect("the third item is queued");
    let frame = SessionFrame::new(4_096);
    let fade = custody.arm_exact_crossfade(frame);

    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact entry of an unprepared item stays refused"
    );
    custody.expect_pending_crossfade(frame, fade);
    custody.pass(|queue, _| {
        assert!(queue.incoming_index(third).is_none());
        assert!(
            queue
                .active
                .position(|active| active.item == third)
                .is_none(),
            "the unprepared item is not seated"
        );
    });
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn a_late_exact_next_leaves_a_pending_manual_crossfade(#[by_ref] worker_owner: &WorkerOwner) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let frame = SessionFrame::new(4_096);
    let fade = custody.arm_exact_crossfade(frame);

    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::None,
                at: When::At(SessionFrame::new(0)),
            }),
            Err(PlayError::Late)
        ),
        "a frame already passed stays late"
    );
    custody.expect_pending_crossfade(frame, fade);
    custody.finish().await;
}

#[kithara::test(tokio)]
async fn an_exact_manual_crossfade_stays_refused_while_published_tempo_custody_stands(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut custody = Custody::sounding(&worker_owner.0).await;
    custody.preload();
    let second = custody.second;
    let (mut owner, _child) = custody.propose();
    custody.publish(&mut owner);
    let frame = SessionFrame::new(4_096);

    assert!(
        matches!(
            custody.apply(QueueCommand::Next {
                transition: Transition::Crossfade,
                at: When::At(frame),
            }),
            Err(PlayError::NotReady)
        ),
        "an exact crossfade stays refused while the tempo child is published"
    );
    custody.pass(|queue, _| {
        assert!(queue.target.is_none());
        assert!(queue.pending_handover.is_none());
        let held = queue
            .active
            .position(|active| active.item == second)
            .expect("the successor stays on the deck");
        assert_eq!(
            queue.active.get(held).expect("successor").role,
            Role::Preloaded
        );
    });
    custody.finish().await;
}
