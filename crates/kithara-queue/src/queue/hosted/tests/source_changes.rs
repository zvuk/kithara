use kithara_command::{Inbox, Receipt};
use kithara_play::Position;
use kithara_render::{
    LaneApplied, LaneCommand, LaneProtocol, LoadRefusal,
    bridge::{DeckProtocol, Fade, Slot},
};
use kithara_test_utils::kithara;
use kithara_worker::Worker;

use super::{
    ActionAtItemEnd, DeckPart, FixtureSource, FrameCount, HostedDeck, LaneFrame, Outcome,
    PlayError, Player, Queue, QueueCommand, QueueEvent, QueueFixture, Returned, SeekPosition, Seq,
    SessionFrame, TestPools, TrackId, TrackReceipt, WorkerOwner, answer_load, empty_queue, mock,
    tick_fixture, with_outbox, worker_owner,
};
use crate::{
    CrossfadeCurve, CrossfadeLength, Transition, consts,
    mock::{
        answer_open, finish, fixture_chunk, fixture_uri, requested_load, selected,
        selected_load_seq, synthetic_loaded,
    },
    queue::{
        slots::Slots,
        state::tests::{apply, with_outbox as with_pass},
        types::MaterialEntry,
    },
};

#[kithara::test(tokio)]
async fn a_refused_or_stale_source_keeps_the_accepted_resource(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, first, second, mut rig, dir) =
        selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let before = queue.control().current().unwrap();
    for id in [first, second, TrackId::allocate()] {
        assert!(
            apply(
                &mut queue,
                &mut rig,
                QueueCommand::ReplaceSource {
                    id,
                    source: "not a URL".into()
                },
            )
            .is_err()
        );
        let after = queue.control().current().unwrap();
        assert_eq!(
            (after.id, after.url, after.status),
            (first, before.url.clone(), before.status.clone())
        );
        assert!(queue.control().is_playing());
        assert!(queue.target.is_none());
        assert!(!queue.tracks.is_changing_source(first));
    }
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn a_failed_replacement_load_preserves_the_playing_source(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, first, _, mut rig, dir) =
        selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let before = queue.control().current().unwrap();
    let original = queue
        .control()
        .current_signal_origin()
        .expect("playing source");
    let mut events = queue.control().subscribe::<QueueEvent>();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ReplaceSource {
            id: first,
            source: fixture_uri(dir.path(), "unavailable.wav").into(),
        },
    )
    .unwrap();
    let seq = selected_load_seq(&queue);
    assert_eq!(queue.control().current_signal_origin(), Some(original));
    let _request = requested_load(&mut rig, seq);
    rig.opens
        .resume(seq, (), ())
        .unwrap()
        .refuse(LoadRefusal::NoRuntime);
    let receipt = rig.dispatcher.receipts().next().unwrap();
    with_outbox(&mut queue, &mut rig, |queue, out| {
        Player::settle(queue, TrackReceipt::Loaded(receipt), out)
    });
    let after = queue.control().current().unwrap();
    assert_eq!(
        (after.id, after.url, after.status),
        (first, before.url, before.status)
    );
    assert!(!after.source_changing);
    assert!(after.source_failed);
    assert_eq!(queue.control().current_signal_origin(), Some(original));
    assert!(queue.control().is_playing());
    assert!(queue.target.is_none());
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event.event, QueueEvent::TrackLoadFailed { id, auto_skipped: false, .. } if id == first
        ))
    );
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn navigation_cancels_an_uncommitted_source_change(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, first, second, mut rig, dir) =
        selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let before = queue.control().current().unwrap();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ReplaceSource {
            id: first,
            source: fixture_uri(dir.path(), "new-quality.wav").into(),
        },
    )
    .unwrap();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: second,
            transition: Transition::None,
        },
    )
    .unwrap();

    assert_eq!(queue.control().tracks()[0].url, before.url);
    assert!(!queue.tracks.is_changing_source(first));
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.control().current().unwrap().id, second);
    drop((queue, rig));
    dir.finish().await;
}

struct Material {
    queue: Queue<TestPools>,
    deck: mock::DeckRig<TestPools>,
    dir: QueueFixture,
    first: TrackId,
}

struct Opened {
    lane: Inbox<LaneProtocol>,
    position: Position,
}

impl Opened {
    fn answer_seek(&mut self, expected: Position) {
        self.lane.drain();
        let due = self
            .lane
            .next_due(LaneFrame::default(), 1)
            .expect("the incoming lane holds a seek");
        let [LaneCommand::Segment { id, from, .. }] = due.commands() else {
            panic!("one segment seek: {:?}", due.commands());
        };
        assert_eq!(*from, expected);
        let segment = *id;
        due.apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: Some(segment),
        });
        self.assert_idle();
    }

    fn assert_idle(&mut self) {
        self.lane.drain();
        assert!(self.lane.next_due(LaneFrame::default(), 1).is_none());
    }
}

impl Material {
    async fn playing(worker: &Worker, slots: usize) -> Self {
        let (mut queue, mut deck, dir) = empty_queue(worker);
        queue.active = Slots::new(slots);
        queue.config.action_at_item_end = ActionAtItemEnd::None;
        let first = TrackId::allocate();
        let source = fixture_uri(dir.path(), "entry.wav").into();
        apply(
            &mut queue,
            &mut deck,
            QueueCommand::Append {
                id: first,
                source,
                position: Position::ZERO,
            },
        )
        .unwrap();
        apply(
            &mut queue,
            &mut deck,
            QueueCommand::Select {
                id: first,
                transition: Transition::None,
            },
        )
        .unwrap();
        answer_load(&mut queue, &mut deck, FixtureSource::Synthetic).await;
        finish(&mut queue, &mut deck);
        assert_eq!(queue.current, Some(first));
        Self {
            queue,
            deck,
            dir,
            first,
        }
    }

    async fn close(self) {
        drop((self.queue, self.deck));
        self.dir.finish().await;
    }

    fn apply(&mut self, command: QueueCommand<TestPools>) -> Result<Option<Seq>, PlayError> {
        apply(&mut self.queue, &mut self.deck, command)
    }

    fn post(&mut self, command: QueueCommand<TestPools>) {
        let ticket = self.queue.control().post(command).unwrap();
        with_pass(&mut self.queue, &mut self.deck, |queue, pass, out| {
            HostedDeck::drain(queue, pass, out);
        });
        assert!(matches!(
            ticket.wait_until(kithara_platform::time::Instant::now()),
            Ok(Ok(()))
        ));
    }

    fn uri(&self, name: &str) -> String {
        fixture_uri(self.dir.path(), name)
    }

    fn replacement(&self, name: &str) -> QueueCommand<TestPools> {
        QueueCommand::ReplaceSource {
            id: self.first,
            source: self.uri(name).into(),
        }
    }

    fn replace(&mut self, name: &str) -> Option<Seq> {
        self.apply(self.replacement(name)).unwrap()
    }

    fn replace_at(&mut self, id: TrackId, name: &str) -> Option<Seq> {
        let source = self.uri(name).into();
        self.apply(QueueCommand::ReplaceAt {
            index: 0,
            id,
            source,
        })
        .unwrap()
    }

    fn seek(&mut self, millis: u64) {
        assert_eq!(
            self.apply(QueueCommand::Seek {
                to: Position::from_millis(millis)
            })
            .unwrap(),
            None
        );
        assert!(self.queue.held_position.is_none());
    }

    fn open(&mut self) -> Opened {
        let seq = selected_load_seq(&self.queue);
        let request = requested_load(&mut self.deck, seq);
        let (loaded, _packets) = synthetic_loaded(seq, &self.uri("entry.wav"), fixture_chunk());
        answer_open(&mut self.queue, &mut self.deck, seq, loaded);
        Opened {
            lane: request.inbox,
            position: request.position,
        }
    }

    fn refuse(&mut self) {
        let seq = selected_load_seq(&self.queue);
        let _request = requested_load(&mut self.deck, seq);
        self.deck
            .opens
            .resume(seq, (), ())
            .unwrap()
            .refuse(LoadRefusal::NoRuntime);
        let receipt = self.deck.dispatcher.receipts().next().unwrap();
        with_outbox(&mut self.queue, &mut self.deck, |queue, out| {
            Player::settle(queue, TrackReceipt::Loaded(receipt), out)
        });
    }

    fn run(&mut self, at: i64) -> Vec<Receipt<DeckProtocol>> {
        self.deck.block(SessionFrame::new(at), 0.0).unwrap()
    }

    fn settle(&mut self, receipts: Vec<Receipt<DeckProtocol>>) {
        for receipt in receipts {
            let seq = receipt.seq();
            let (outcome, mut batch) = receipt.into();
            with_outbox(&mut self.queue, &mut self.deck, |queue, out| {
                Player::settle(
                    queue,
                    TrackReceipt::Deck {
                        seq,
                        outcome: &outcome,
                        batch: &mut batch,
                    },
                    out,
                )
            });
        }
    }

    fn attach(&mut self) {
        let receipts = self.run(0);
        self.settle(receipts);
        tick_fixture(&mut self.queue, &mut self.deck);
    }

    fn entry(&self) -> Option<MaterialEntry> {
        self.queue.target.and_then(|target| target.material)
    }

    fn slot(&self) -> Slot {
        let index = self.queue.active_current_index().unwrap();
        self.queue.active.get(index).unwrap().slot
    }

    fn handover(&mut self) -> (SessionFrame, Vec<Receipt<DeckProtocol>>) {
        let seq = self.queue.pending_handover.expect("submitted entry").seq;
        let receipts = self.run(4_096);
        let receipt = receipts
            .iter()
            .find(|receipt| receipt.seq() == seq)
            .expect("entry receipt");
        let Outcome::Applied { at, .. } = receipt.outcome() else {
            panic!("the entry applies");
        };
        (*at, receipts)
    }

    fn enter(&mut self) -> SessionFrame {
        let (at, receipts) = self.handover();
        self.settle(receipts);
        at
    }

    fn enter_cut(&mut self) -> SessionFrame {
        let from = self.slot();
        let pending = self.queue.pending_handover.expect("submitted cut");
        let (at, receipts) = self.handover();
        let parts = &receipts
            .iter()
            .find(|receipt| receipt.seq() == pending.seq)
            .unwrap()
            .batch()
            .commands;
        assert!(matches!(parts.first(), Some(DeckPart::MaterialCut { from: cut }) if *cut == from));
        assert!(
            !parts
                .iter()
                .any(|part| matches!(part, DeckPart::ContinueSource { .. }))
        );
        let settings = parts
            .iter()
            .find_map(|part| match part {
                DeckPart::Start {
                    slot,
                    fade: Fade::Crossfade(envelope),
                } if *slot == pending.slot => Some(envelope.settings()),
                _ => None,
            })
            .expect("the incoming track starts");
        assert_eq!(settings.duration, CrossfadeLength::Seconds(0.004));
        assert_eq!(settings.curve, CrossfadeCurve::Linear);
        if !pending.replacement {
            assert!(matches!(
                parts.last(),
                Some(DeckPart::Returned(Returned::Stopped { slot, .. })) if *slot == from
            ));
        }
        self.settle(receipts);
        at
    }

    fn enter_continued(&mut self) {
        let (_, receipts) = self.handover();
        let mut parts = receipts
            .iter()
            .flat_map(|receipt| &receipt.batch().commands);
        assert!(
            parts
                .clone()
                .any(|part| matches!(part, DeckPart::ContinueSource { .. }))
        );
        assert!(!parts.any(|part| matches!(part, DeckPart::MaterialCut { .. })));
        self.settle(receipts);
    }

    fn url(&self) -> Option<String> {
        self.queue.control().current().unwrap().url
    }

    fn position(&self) -> Position {
        self.queue.current_track().unwrap().snapshot().position
    }
}

#[kithara::test(tokio)]
#[case::free_slot(4)]
#[case::same_slot(1)]
async fn a_seek_during_preparation_sets_the_replacement_entry(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] slots: usize,
) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    let to = Position::from_millis(10);
    rig.replace("b.wav").unwrap();
    rig.seek(10);
    assert!(rig.queue.tracks.is_changing_source(rig.first));
    assert_eq!(rig.entry(), Some(MaterialEntry::Held(to)));
    assert_eq!(rig.queue.control().position_seconds(), Some(0.01));

    let mut opened = rig.open();
    rig.attach();
    assert_eq!(rig.entry(), Some(MaterialEntry::Bound(to)));
    assert!(rig.queue.pending_handover.is_none());
    tick_fixture(&mut rig.queue, &mut rig.deck);
    assert!(rig.queue.pending_handover.is_none());

    opened.answer_seek(to);
    tick_fixture(&mut rig.queue, &mut rig.deck);
    opened.assert_idle();
    rig.enter_cut();
    assert_eq!(rig.url(), Some(rig.uri("b.wav")));
    assert_eq!(rig.position(), to);
    assert!(rig.queue.control().is_playing());
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::direct(false, 4)]
#[case::hosted(true, 4)]
#[case::same_slot(false, 1)]
async fn a_burst_of_replacements_enters_in_order_with_its_own_seek(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] hosted: bool,
    #[case] slots: usize,
) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    for (name, millis) in [("b.wav", 0), ("c.wav", 5), ("d.wav", 10)] {
        let commands = [
            rig.replacement(name),
            QueueCommand::Seek {
                to: Position::from_millis(millis),
            },
        ];
        for command in commands {
            if hosted {
                rig.post(command);
            } else {
                rig.apply(command).unwrap();
            }
        }
    }
    let mut previous = None;
    for (name, millis) in [("b.wav", 0), ("c.wav", 5), ("d.wav", 10)] {
        let to = Position::from_millis(millis);
        let mut opened = rig.open();
        assert_eq!(opened.position, to);
        rig.attach();
        opened.assert_idle();
        let (at, receipts) = rig.handover();
        assert_ne!(rig.url(), Some(rig.uri(name)));
        assert!(rig.queue.incoming_index(rig.first).is_some());
        if let Some(previous) = previous {
            assert_eq!(at, previous + consts::MATERIAL_DWELL);
        }
        previous = Some(at);
        rig.settle(receipts);
        assert_eq!(rig.url(), Some(rig.uri(name)));
        assert_eq!(rig.position(), to);
    }
    assert!(!rig.queue.material.is_waiting());
    assert!(rig.queue.target.is_none());
    rig.close().await;
}

#[kithara::test(tokio)]
async fn a_failed_replacement_drops_its_seek(#[by_ref] worker_owner: &WorkerOwner) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    rig.replace("b.wav").unwrap();
    rig.seek(10);
    assert_eq!(rig.replace("c.wav"), None);
    rig.refuse();
    assert!(rig.queue.held_position.is_none());
    assert_eq!(rig.entry(), Some(MaterialEntry::Unbound));
    let _opened = rig.open();
    rig.attach();
    rig.enter_continued();
    assert_eq!(rig.url(), Some(rig.uri("c.wav")));
    assert_eq!(rig.position(), Position::ZERO);
    rig.close().await;
}

#[kithara::test(tokio)]
async fn a_seek_after_submission_reaches_the_entered_replacement(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    let to = Position::from_millis(10);
    rig.replace("b.wav").unwrap();
    let mut opened = rig.open();
    rig.attach();
    let submitted = rig.queue.pending_handover.unwrap().seq;
    rig.seek(10);
    assert_eq!(rig.replace("c.wav"), None);
    assert_eq!(rig.queue.pending_handover.unwrap().seq, submitted);
    opened.assert_idle();

    rig.enter_continued();
    assert_eq!(rig.url(), Some(rig.uri("b.wav")));
    assert!(rig.queue.target.is_none());
    assert!(matches!(
        rig.queue.held_position,
        Some(SeekPosition::Pending { to: held, .. }) if held == to
    ));
    opened.answer_seek(to);
    rig.attach();
    let next = rig.open();
    assert_eq!(next.position, to);
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::free_slot(4)]
#[case::same_slot(1)]
async fn entry_replacements_keep_their_seeks_in_order(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] slots: usize,
) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    let (second, third) = (TrackId::allocate(), TrackId::allocate());
    rig.replace_at(second, "b.wav").unwrap();
    rig.seek(0);
    assert_eq!(rig.replace_at(third, "c.wav"), None);
    rig.seek(10);
    assert_eq!(rig.queue.track_ids(), [third]);
    assert_eq!(rig.queue.target.map(|target| target.to), Some(second));

    let _second = rig.open();
    rig.attach();
    rig.enter_cut();
    assert_eq!(rig.queue.current, Some(second));
    let opened = rig.open();
    assert_eq!(opened.position, Position::from_millis(10));
    rig.attach();
    rig.enter_cut();
    assert_eq!(rig.queue.current, Some(third));
    rig.close().await;
}

#[kithara::test(tokio)]
async fn a_queued_entry_replacement_follows_a_failed_one(#[by_ref] worker_owner: &WorkerOwner) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    let (second, third) = (TrackId::allocate(), TrackId::allocate());
    rig.replace_at(second, "b.wav").unwrap();
    assert_eq!(rig.replace_at(third, "c.wav"), None);
    rig.seek(10);
    rig.refuse();
    assert_eq!(rig.queue.target.map(|target| target.to), Some(third));
    let opened = rig.open();
    assert_eq!(opened.position, Position::from_millis(10));
    rig.attach();
    rig.enter_cut();
    assert_eq!(rig.queue.current, Some(third));
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::clear(false)]
#[case::close(true)]
async fn a_full_backlog_refuses_and_teardown_drops_it(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] close: bool,
) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    rig.replace("b.wav").unwrap();
    for _ in 0..consts::MATERIAL_BACKLOG {
        assert_eq!(rig.replace("c.wav"), None);
    }
    assert!(matches!(
        rig.apply(rig.replacement("d.wav")),
        Err(PlayError::Full("material"))
    ));
    rig.apply(QueueCommand::Tick).unwrap();
    rig.apply(if close {
        QueueCommand::Close
    } else {
        QueueCommand::RemoveAll
    })
    .unwrap();
    assert!(!rig.queue.material.is_waiting());
    assert!(rig.queue.target.is_none());
    rig.close().await;
}
