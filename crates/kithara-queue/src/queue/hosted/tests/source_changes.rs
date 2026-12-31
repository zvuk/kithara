use std::num::NonZeroUsize;

use kithara_command::{ChannelConfig, Inbox, Receipt, channel};
use kithara_play::{Position, TrackCommand};
use kithara_render::{
    LaneApplied, LaneCommand, LaneProtocol, LoadRefusal,
    bridge::{DeckProtocol, Fade},
};
use kithara_test_utils::kithara;
use kithara_worker::Worker;

use super::{
    ActionAtItemEnd, DeckPart, FixtureSource, FrameCount, HostedDeck, LaneFrame, Outcome,
    PlayError, Player, PlayingStatus, Queue, QueueCommand, QueueError, QueueEvent, QueueFixture,
    Rejection, Returned, Seq, SessionFrame, TestPools, TrackId, TrackReceipt, TrackStatus, When,
    WorkerOwner, answer_load, empty_queue, lifecycle_restore::tick_live_output, mock, tick_fixture,
    with_outbox, worker_owner,
};
use crate::{
    AdvanceReason, Transition, consts,
    mock::{
        answer_maintenance, answer_open, finish, fixture_chunk, fixture_uri, requested_load,
        selected, selected_load_seq, synthetic_loaded,
    },
    queue::{
        slots::Slots,
        state::tests::{apply, with_outbox as with_pass},
        types::{Continuation, MaterialEntry, Placement},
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
    assert_eq!(queue.control().current_signal_origin(), Some(original));
    refuse_load(&mut queue, &mut rig);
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

fn refuse_load(queue: &mut Queue<TestPools>, rig: &mut mock::DeckRig<TestPools>) {
    answer_maintenance(queue, rig);
    let seq = selected_load_seq(queue);
    let _request = requested_load(rig, seq);
    let due = rig.opens.resume(seq, (), ()).unwrap();
    due.refuse(LoadRefusal::NoRuntime);
    let receipt = rig.dispatcher.receipts().next().unwrap();
    with_outbox(queue, rig, |queue, out| {
        Player::settle(queue, TrackReceipt::Loaded(receipt), out)
    });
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
    finish(&mut queue, &mut rig);
    assert_eq!(queue.control().current().unwrap().id, second);
    drop((queue, rig));
    dir.finish().await;
}

type Command = QueueCommand<TestPools>;

fn is_continuation(part: &DeckPart) -> bool {
    matches!(part, DeckPart::ContinueSource { .. })
}

fn cut_frames() -> FrameCount {
    FrameCount::for_seconds(consts::MATERIAL_CUT_SECONDS, mock::SAMPLE_RATE)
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
    fn answer(&mut self, seek: Option<Position>) {
        self.lane.drain();
        let due = self.lane.next_due(LaneFrame::default(), 1).unwrap();
        let ready = match (seek, due.commands()) {
            (Some(to), [LaneCommand::Segment { id, from, .. }]) if to == *from => *id,
            (None, [LaneCommand::SetHostRate { id, rate }]) if rate.get() == 48_000 => *id,
            _ => panic!("unexpected lane batch {:?}", due.commands()),
        };
        due.apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: Some(ready),
        });
    }

    fn assert_idle(&mut self) {
        self.lane.drain();
        assert!(self.lane.next_due(LaneFrame::default(), 1).is_none());
    }
}

impl Material {
    async fn playing(worker: &Worker, slots: usize) -> Self {
        let (mut queue, mut deck, dir) = empty_queue(worker);
        let capacity = NonZeroUsize::new(3).unwrap();
        (deck.dispatcher, deck.opens) =
            channel(ChannelConfig::builder().capacity(capacity).build());
        queue.active = Slots::new(slots);
        queue.config.action_at_item_end = ActionAtItemEnd::None;
        let first = TrackId::allocate();
        let mut rig = Self {
            queue,
            deck,
            dir,
            first,
        };
        rig.submit(rig.first_entry());
        rig.select(first);
        answer_load(&mut rig.queue, &mut rig.deck, FixtureSource::Synthetic).await;
        finish(&mut rig.queue, &mut rig.deck);
        assert_eq!(rig.queue.current, Some(first));
        rig
    }

    async fn close(self) {
        drop((self.queue, self.deck));
        self.dir.finish().await;
    }

    fn submit(&mut self, command: Command) -> Option<Seq> {
        apply(&mut self.queue, &mut self.deck, command).unwrap()
    }

    fn refuse_cut(&mut self, command: Command) {
        let reply = apply(&mut self.queue, &mut self.deck, command);
        assert!(matches!(reply, Err(PlayError::Full("material"))));
    }

    fn refuse_exact_play(&mut self) {
        let at = When::At(self.queue.earliest().unwrap());
        let play = apply(&mut self.queue, &mut self.deck, Command::Play { at });
        assert!(matches!(play, Err(PlayError::NotReady)));
    }

    fn pause(&mut self) {
        self.submit(Command::Pause { at: When::Next });
        self.attach();
        assert!(!self.queue.control().is_playing());
    }

    fn select(&mut self, id: TrackId) {
        let transition = Transition::None;
        self.submit(Command::Select { id, transition });
    }

    fn deliver_in(&mut self, frames: usize) {
        self.queue.clock = Some((SessionFrame::new(0), FrameCount::new(frames)));
    }

    fn post(&mut self, command: Command) {
        let ticket = self.queue.control().post(command).unwrap();
        with_pass(&mut self.queue, &mut self.deck, HostedDeck::drain);
        let answer = ticket.wait_until(kithara_platform::time::Instant::now());
        assert!(matches!(answer, Ok(Ok(()))));
    }

    fn uri(&self, name: &str) -> String {
        fixture_uri(self.dir.path(), name)
    }

    fn replacement(&self, name: &str) -> Command {
        Command::ReplaceSource {
            id: self.first,
            source: self.uri(name).into(),
        }
    }

    fn entry_at(&self, id: TrackId, name: &str) -> Command {
        Command::ReplaceAt {
            id,
            index: 0,
            source: self.uri(name).into(),
        }
    }

    fn first_entry(&self) -> Command {
        Command::Append {
            id: self.first,
            source: self.uri("entry.wav").into(),
            position: Position::ZERO,
        }
    }

    fn append(&mut self) -> TrackId {
        let id = TrackId::allocate();
        let source = self.uri("entry.wav").into();
        self.queue
            .insert_entry(id, source, Position::ZERO, Placement::Append);
        self.queue.tracks.set_status(id, TrackStatus::Consumed);
        id
    }

    fn seek(&mut self, millis: u64) {
        let to = Position::from_millis(millis);
        assert_eq!(self.submit(Command::Seek { to }), None);
        assert!(self.queue.held_position.is_none());
    }

    fn open(&mut self) -> Opened {
        answer_maintenance(&mut self.queue, &mut self.deck);
        let seq = selected_load_seq(&self.queue);
        let request = requested_load(&mut self.deck, seq);
        let (loaded, _packets) = synthetic_loaded(seq, &self.uri("entry.wav"), fixture_chunk());
        answer_open(&mut self.queue, &mut self.deck, seq, loaded);
        self.attach();
        Opened {
            lane: request.inbox,
            position: request.position,
        }
    }

    fn run(&mut self, wait: usize) -> Vec<Receipt<DeckProtocol>> {
        answer_maintenance(&mut self.queue, &mut self.deck);
        let at = self.queue.clock.unwrap().0 + FrameCount::new(wait);
        self.deck.block(at, 0.0).unwrap()
    }

    fn settle(&mut self, receipts: Vec<Receipt<DeckProtocol>>) {
        for receipt in receipts {
            let seq = receipt.seq();
            let (mut outcome, mut batch) = receipt.into();
            if let Outcome::Applied { at, .. } = &mut outcome
                && let Some(DeckPart::MaterialCut { entry, .. }) = batch.commands.first()
            {
                assert_eq!(*at + cut_frames(), *entry);
                *at = *entry;
                self.queue.clock.as_mut().unwrap().0 = *entry;
            }
            let receipt = TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            };
            with_outbox(&mut self.queue, &mut self.deck, |queue, out| {
                Player::settle(queue, receipt, out)
            });
        }
    }

    fn attach(&mut self) {
        let receipts = self.run(0);
        self.settle(receipts);
        tick_fixture(&mut self.queue, &mut self.deck);
    }

    fn seat(&self) -> Seq {
        let Some(Continuation::Seat(seq)) = self.queue.target.unwrap().continued else {
            panic!("expected a stopped seat");
        };
        seq
    }

    fn handover(&mut self) -> Vec<Receipt<DeckProtocol>> {
        let seq = match self.queue.pending_handover {
            Some(pending) => pending.seq,
            None => self.seat(),
        };
        let mut receipts = Vec::new();
        loop {
            self.deck.ring.publish().expect("publish handover");
            self.deck.inbox.drain();
            let level = self.deck.inbox.scope(self.deck.scope).unwrap();
            let now = self.queue.clock.unwrap().0;
            let wait = level.frames_until_due(now).expect("scheduled handover");
            receipts.extend(self.run(usize::try_from(wait).unwrap()));
            if let Some(receipt) = receipts.iter().find(|receipt| receipt.seq() == seq) {
                assert!(matches!(receipt.outcome(), Outcome::Applied { .. }));
                return receipts;
            }
        }
    }

    fn settle_withdrawal(&mut self, seq: Seq) {
        let replies = self.run(0);
        let outcome = replies.iter().find(|r| r.seq() == seq).unwrap().outcome();
        assert!(matches!(outcome, Outcome::Rejected(Rejection::Stale)));
        self.settle(replies);
    }

    fn enter_cut(&mut self) -> SessionFrame {
        let current = self.queue.active_current_index().unwrap();
        let from = self.queue.active.get(current).unwrap().slot;
        let pending = self.queue.pending_handover.expect("submitted cut");
        let receipts = self.handover();
        let receipt = receipts.iter().find(|r| r.seq() == pending.seq).unwrap();
        let parts = &receipt.batch().commands;
        assert!(
            matches!(parts.first(), Some(DeckPart::MaterialCut { from: cut, .. }) if *cut == from)
        );
        assert!(!parts.iter().any(is_continuation));
        assert!(parts.iter().any(|part| matches!(part,
            DeckPart::Start { slot, fade: Fade::Crossfade(envelope) }
            if *slot == pending.slot && envelope.settings() == consts::MATERIAL_RAMP
        )));
        if !pending.replacement {
            assert!(matches!(
                parts.last(),
                Some(DeckPart::Returned(Returned::Stopped { slot, .. })) if *slot == from
            ));
        }
        let &Outcome::Applied { at, .. } = receipt.outcome() else {
            panic!("cut refused");
        };
        self.settle(receipts);
        at
    }

    fn enter_all(&mut self, steps: &[(TrackId, &str, u64)]) {
        let (start, delivery) = self.queue.clock.unwrap();
        let mut previous: Option<SessionFrame> = None;
        for &(id, name, millis) in steps {
            assert_eq!(self.queue.track_ids(), [id]);
            assert_eq!(self.queue.target.map(|target| target.to), Some(id));
            let (source, _) = self.queue.tracks.load_spec(id).expect("activated source");
            assert_eq!(source.uri(), Some(self.uri(name).as_str()));
            let mut opened = self.open();
            assert_eq!(opened.position, Position::from_millis(millis));
            opened.assert_idle();
            assert!(self.queue.incoming_index(id).is_some());
            if self.queue.current == Some(id) {
                assert_ne!(self.url(), Some(self.uri(name)));
            }
            let marker = self.enter_cut();
            if let Some(previous) = previous {
                assert_eq!(marker, previous + delivery.max(consts::MATERIAL_DWELL));
            }
            let since = marker + cut_frames();
            previous = Some(since);
            assert_eq!(self.queue.clock, Some((since, delivery)));
            assert!(since <= start + self.queue.frames(consts::MATERIAL_HOLD).unwrap());
            let track = self.queue.current_track().unwrap().snapshot();
            assert_eq!(track.status, PlayingStatus::Playing { since });
            assert_eq!(self.queue.current, Some(id));
            assert_eq!(track.item, id);
            if self.queue.current_index().is_some() {
                assert_eq!(self.url(), Some(self.uri(name)));
            }
            assert_eq!(track.position, opened.position);
            self.deck.hold_lane(opened.lane);
        }
    }

    fn enter_continued(&mut self) {
        let receipts = self.handover();
        let mut parts = receipts
            .iter()
            .flat_map(|receipt| &receipt.batch().commands);
        assert!(parts.clone().any(is_continuation));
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
#[case::free_slot(4, false)]
#[case::same_slot(1, false)]
#[case::submitted(4, true)]
#[case::submitted_same_slot(1, true)]
async fn reprepare(#[by_ref] worker_owner: &WorkerOwner, #[case] slots: usize, #[case] sent: bool) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    let to = Position::from_millis(10);
    rig.submit(rig.replacement("b.wav")).unwrap();
    if !sent {
        rig.seek(10);
        assert!(rig.queue.tracks.is_changing_source(rig.first));
        let entry = rig.queue.target.unwrap().material;
        assert_eq!(entry, Some(MaterialEntry::Held(to)));
        assert_eq!(rig.queue.control().position_seconds(), Some(0.01));
        rig.refuse_exact_play();
    }
    let mut opened = rig.open();
    if sent {
        let seq = rig.queue.pending_handover.unwrap().seq;
        rig.seek(10);
        let to = Position::from_millis(20);
        let duplicate = apply(&mut rig.queue, &mut rig.deck, Command::Seek { to });
        assert!(matches!(duplicate, Err(PlayError::Full("material entry"))));
        rig.settle_withdrawal(seq);
    } else {
        let entry = rig.queue.target.unwrap().material;
        assert_eq!(entry, Some(MaterialEntry::Bound(to)));
        assert!(rig.queue.pending_handover.is_none());
        tick_fixture(&mut rig.queue, &mut rig.deck);
        assert!(rig.queue.pending_handover.is_none());
    }
    opened.answer(Some(to));
    rig.attach();
    opened.assert_idle();
    rig.enter_cut();
    assert_eq!(rig.url(), Some(rig.uri("b.wav")));
    assert_eq!(rig.position(), to);
    assert!(rig.queue.control().is_playing());
    rig.close().await;
}

#[kithara::test(tokio)]
async fn play_waits_for_a_retried_seat(#[by_ref] worker_owner: &WorkerOwner) {
    let mut rig = Material::playing(&worker_owner.0, 1).await;
    rig.pause();
    rig.deliver_in(1_024);
    let next = TrackId::allocate();
    rig.submit(rig.entry_at(next, "b.wav"));
    let mut opened = rig.open();
    let seat = rig.seat();
    rig.seek(10);
    assert_eq!(rig.submit(Command::Play { at: When::Next }), None);
    rig.queue.clock.as_mut().unwrap().0 = SessionFrame::new(2_048);
    let late = rig.run(0);
    let outcome = late.iter().find(|r| r.seq() == seat).unwrap().outcome();
    assert!(matches!(outcome, Outcome::Rejected(Rejection::Late)));
    rig.settle(late);
    rig.refuse_exact_play();
    opened.answer(Some(Position::from_millis(10)));
    rig.attach();
    let retry = rig.seat();
    with_outbox(&mut rig.queue, &mut rig.deck, |queue, out| {
        queue.transport(TrackCommand::Supersede, out)
    })
    .unwrap();
    rig.settle_withdrawal(retry);
    assert_ne!(rig.seat(), retry);
    assert!(rig.queue.pending_handover.is_none());
    rig.queue.clock.as_mut().unwrap().0 = SessionFrame::new(3_072);
    rig.attach();
    rig.attach();
    assert_eq!(rig.queue.current, Some(next));
    assert!(rig.queue.control().is_playing());
    rig.close().await;
}

#[kithara::test(tokio)]
async fn late_handover_preserves_seek_and_fifo(#[by_ref] worker_owner: &WorkerOwner) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    rig.submit(rig.replacement("b.wav")).unwrap();
    let mut opened = rig.open();
    let seq = rig.queue.pending_handover.unwrap().seq;
    let replies = rig.run(512);
    let outcome = replies.iter().find(|r| r.seq() == seq).unwrap().outcome();
    assert!(matches!(outcome, Outcome::Rejected(Rejection::Late)));
    rig.seek(10);
    assert_eq!(rig.queue.target.unwrap().stale, Some(seq));
    assert_eq!(rig.submit(rig.replacement("c.wav")), None);
    rig.seek(5);
    rig.settle(replies);
    rig.attach();
    opened.answer(Some(Position::from_millis(10)));
    opened.assert_idle();
    rig.attach();
    rig.enter_cut();
    assert_eq!(rig.url(), Some(rig.uri("b.wav")));
    assert_eq!(rig.position(), Position::from_millis(10));
    rig.enter_all(&[(rig.first, "c.wav", 5)]);
    assert_eq!(rig.url(), Some(rig.uri("c.wav")));
    assert!(rig.queue.target.is_none());
    assert!(rig.queue.material.is_empty());
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::applied_free_slot(4, false, false)]
#[case::applied_same_slot(1, false, false)]
#[case::paused_seat(1, true, false)]
#[case::new_rate_before_ready(1, true, true)]
async fn committed_seek(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] slots: usize,
    #[case] paused: bool,
    #[case] change_rate: bool,
) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    rig.submit(rig.replacement("b.wav")).unwrap();
    let mut old = rig.open();
    rig.enter_continued();
    if paused {
        rig.pause();
    }
    rig.submit(rig.replacement("c.wav")).unwrap();
    let mut incoming = rig.open();
    let applied = (!paused).then(|| rig.handover());
    rig.seek(10);
    let receipts = applied.unwrap_or_else(|| rig.handover());
    rig.settle(receipts);
    old.assert_idle();
    let position = Position::from_millis(10);
    if paused {
        assert!(!rig.queue.control().is_playing());
        rig.submit(Command::Play { at: When::Next });
        assert!(rig.queue.target.is_some());
    }
    if change_rate {
        rig.attach();
        let first = rig.queue.current_track().unwrap().snapshot().segment;
        let mut output = mock::output(None).get();
        output.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
        tick_live_output(&mut rig.queue, &mut rig.deck, &output);
        incoming.answer(Some(position));
        let receipts = rig.run(0);
        rig.settle(receipts);
        tick_live_output(&mut rig.queue, &mut rig.deck, &output);
        assert!(rig.queue.current_track().unwrap().snapshot().segment > first);
        assert!(rig.queue.target.is_some());
        assert!(!rig.queue.control().is_playing());
        incoming.answer(None);
        tick_live_output(&mut rig.queue, &mut rig.deck, &output);
        let receipts = rig.run(0);
        rig.settle(receipts);
    } else {
        incoming.answer(Some(position));
        rig.attach();
        rig.attach();
    }
    incoming.assert_idle();
    let snapshot = rig.queue.control().snapshot();
    assert_eq!(snapshot.requested_position, Some(position));
    assert!(snapshot.track.as_ref().unwrap().consumed_epoch.is_none());
    assert_eq!(rig.url(), Some(rig.uri("c.wav")));
    assert!(rig.queue.control().is_playing());
    assert!(rig.queue.target.is_none());
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::direct(false, 4)]
#[case::hosted(true, 4)]
#[case::same_slot(false, 1)]
async fn burst(#[by_ref] worker_owner: &WorkerOwner, #[case] hosted: bool, #[case] slots: usize) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    rig.deliver_in(64);
    let steps = [("b.wav", 0), ("c.wav", 5), ("d.wav", 10)];
    for (name, millis) in steps {
        let to = Position::from_millis(millis);
        for command in [rig.replacement(name), Command::Seek { to }] {
            if hosted {
                rig.post(command);
            } else {
                rig.submit(command);
            }
        }
    }
    rig.enter_all(&steps.map(|(name, ms)| (rig.first, name, ms)));
    assert!(rig.queue.material.is_empty());
    assert!(rig.queue.target.is_none());
    rig.close().await;
}

#[kithara::test(tokio)]
async fn a_failed_replacement_drops_its_seek(#[by_ref] worker_owner: &WorkerOwner) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    rig.submit(rig.replacement("b.wav")).unwrap();
    rig.seek(10);
    assert_eq!(rig.submit(rig.replacement("c.wav")), None);
    refuse_load(&mut rig.queue, &mut rig.deck);
    assert!(rig.queue.held_position.is_none());
    let entry = rig.queue.target.unwrap().material;
    assert_eq!(entry, Some(MaterialEntry::Unbound));
    let _opened = rig.open();
    rig.enter_continued();
    assert_eq!(rig.url(), Some(rig.uri("c.wav")));
    assert_eq!(rig.position(), Position::ZERO);
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::entry_then_source(true)]
#[case::source_then_entry(false)]
async fn mixed_burst(#[by_ref] worker_owner: &WorkerOwner, #[case] entry_first: bool) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    rig.deliver_in(64);
    let (second, third) = (TrackId::allocate(), TrackId::allocate());
    rig.submit(rig.entry_at(second, "b.wav"));
    rig.seek(0);
    let id = if entry_first { third } else { second };
    let entry = rig.entry_at(third, "c.wav");
    let source = rig.uri("d.wav").into();
    let source = Command::ReplaceSource { id, source };
    let (commands, middle, last) = if entry_first {
        ([entry, source], (third, "c.wav", 5), (third, "d.wav", 10))
    } else {
        ([source, entry], (second, "d.wav", 5), (third, "c.wav", 10))
    };
    for (command, millis) in commands.into_iter().zip([5, 10]) {
        assert_eq!(rig.submit(command), None);
        rig.seek(millis);
    }
    let duplicate = rig.queue.validate_command(&rig.entry_at(third, "e.wav"));
    assert!(matches!(duplicate, Err(QueueError::DuplicateTrackId(id)) if id == third));
    rig.enter_all(&[(second, "b.wav", 0), middle, last]);
    rig.close().await;
}

#[kithara::test(tokio)]
async fn a_queued_entry_replacement_follows_a_failed_one(#[by_ref] worker_owner: &WorkerOwner) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    let (second, third) = (TrackId::allocate(), TrackId::allocate());
    rig.submit(rig.entry_at(second, "b.wav"));
    let id = rig.first;
    let source = rig.uri("entry.wav").into();
    let insert = Command::Insert {
        id,
        source,
        after: None,
    };
    for command in [rig.entry_at(id, "entry.wav"), rig.first_entry(), insert] {
        let result = rig.queue.validate_command(&command);
        assert!(matches!(result, Err(QueueError::DuplicateTrackId(found)) if found == id));
    }
    assert_eq!(rig.submit(rig.entry_at(third, "c.wav")), None);
    let shown = rig.queue.control().snapshot();
    let seek = shown.seek_command(0.005).unwrap();
    let stale = apply(&mut rig.queue, &mut rig.deck, seek);
    assert!(matches!(stale, Err(PlayError::NotReady)));
    rig.seek(10);
    let preview = rig.queue.control().snapshot();
    assert_eq!(preview.requested_position, Some(Position::from_millis(10)));
    assert_eq!(
        preview.track.as_ref().unwrap().position,
        shown.track.as_ref().unwrap().position
    );
    refuse_load(&mut rig.queue, &mut rig.deck);
    rig.enter_all(&[(third, "c.wav", 10)]);
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::same_slot(1, 64, 3)]
#[case::callback_64(4, 64, 3)]
#[case::callback_256(4, 256, 2)]
#[case::callback_512(4, 512, 1)]
#[case::callback_1024(4, 1_024, 0)]
#[case::threaded_delivery(4, 4_851, 0)]
async fn backlog_stays_bounded(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] slots: usize,
    #[case] delivery: usize,
    #[case] count: usize,
) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    rig.deliver_in(delivery);
    let steps = [("b.wav", 0), ("c.wav", 10), ("d.wav", 5)]
        .map(|(name, ms)| (TrackId::allocate(), name, ms));
    let mut id = rig.first;
    for &(next, name, ms) in &steps[..count] {
        let sent = rig.submit(rig.entry_at(next, name));
        assert_eq!(sent.is_some(), id == rig.first);
        rig.seek(ms);
        id = next;
    }
    rig.refuse_cut(rig.entry_at(TrackId::allocate(), "e.wav"));
    if count == 0 {
        let other = rig.append();
        rig.refuse_cut(Command::Remove(id));
        assert_eq!(rig.queue.track_ids(), [id, other]);
        rig.submit(rig.replacement("b.wav")).unwrap();
        rig.refuse_cut(Command::Seek { to: Position::ZERO });
        rig.pause();
        rig.submit(rig.replacement("c.wav")).unwrap();
        rig.seek(10);
        rig.refuse_cut(Command::Play { at: When::Next });
        assert!(!rig.queue.target.unwrap().playing);
    } else {
        let source = rig.uri("e.wav").into();
        rig.refuse_cut(Command::ReplaceSource { id, source });
    }
    rig.enter_all(&steps[..count]);
    assert!(rig.queue.material.is_empty());
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::pause_source(0, false)]
#[case::select_source(1, false)]
#[case::next_source(2, false)]
#[case::previous_source(3, false)]
#[case::remove_source(4, false)]
#[case::pause_entry(0, true)]
#[case::select_entry(1, true)]
async fn transport_and_navigation_drop_queued_replacements(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] command: u8,
    #[case] entries: bool,
) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    let id = rig.append();
    if command == 3 {
        rig.queue.navigation.commit(
            Some(id),
            rig.first,
            AdvanceReason::UserSelect,
            &[rig.first, id],
        );
    }
    let (second, third) = (TrackId::allocate(), TrackId::allocate());
    if entries {
        rig.submit(rig.entry_at(second, "b.wav"));
        assert_eq!(rig.submit(rig.entry_at(third, "c.wav")), None);
    } else {
        rig.submit(rig.replacement("b.wav")).unwrap();
        assert_eq!(rig.submit(rig.replacement("c.wav")), None);
    }
    rig.seek(10);
    let mut listed = rig.queue.track_ids();
    listed.retain(|id| command != 4 || *id != rig.first);
    let at = When::Next;
    let transition = Transition::None;
    rig.submit(match command {
        0 => Command::Pause { at },
        1 => Command::Select { transition, id },
        2 => Command::Next { transition, at },
        3 => Command::Previous(transition),
        _ => Command::Remove(rig.first),
    });
    assert!(rig.queue.material.is_empty());
    assert!(!rig.queue.tracks.is_changing_source(rig.first));
    assert_eq!(rig.queue.track_ids(), listed);
    if !entries && command != 4 {
        assert_eq!(rig.url(), Some(rig.uri("entry.wav")));
    }
    if command == 0 && entries {
        let target = rig.queue.target.unwrap();
        assert_eq!((target.to, target.playing), (second, false));
    } else if command == 0 {
        assert!(rig.queue.target.is_none());
        rig.attach();
        assert!(rig.queue.target.is_none());
        assert_eq!(rig.queue.current, Some(rig.first));
        assert!(!rig.queue.control().is_playing());
    } else {
        let target = rig.queue.target.unwrap();
        assert_eq!((target.to, target.playing), (id, true));
        let _opened = rig.open();
        let receipts = rig.handover();
        rig.settle(receipts);
        assert_eq!(rig.queue.current, Some(id));
        assert!(rig.queue.target.is_none());
    }
    assert_eq!(rig.queue.track_ids(), listed);
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::clear(Command::RemoveAll)]
#[case::close(Command::Close)]
async fn teardown_backlog(#[by_ref] worker_owner: &WorkerOwner, #[case] teardown: Command) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    rig.submit(rig.replacement("b.wav")).unwrap();
    assert_eq!(rig.submit(rig.replacement("c.wav")), None);
    rig.refuse_cut(rig.replacement("d.wav"));
    rig.submit(Command::Tick);
    assert!(!rig.queue.material.is_empty());
    rig.submit(teardown);
    assert!(rig.queue.material.is_empty());
    assert!(rig.queue.target.is_none());
    rig.close().await;
}

#[kithara::test(tokio)]
#[case::same_slot(1, 0)]
#[case::free_slot(4, 0)]
#[case::selected_neighbor(4, 1)]
#[case::auto_neighbor(4, 2)]
#[case::submitted_neighbor(4, 3)]
async fn distinct_material_uses_cut(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] slots: usize,
    #[case] mode: u8,
) {
    let mut rig = Material::playing(&worker_owner.0, slots).await;
    let next = if mode == 0 {
        let next = TrackId::allocate();
        rig.submit(rig.entry_at(next, "b.wav"));
        next
    } else {
        let next = rig.append();
        if mode == 2 {
            with_pass(&mut rig.queue, &mut rig.deck, |queue, pass, out| {
                let reason = AdvanceReason::NaturalEof;
                let output = Some(pass.output);
                queue.next_target(Transition::None, reason, When::Next, true, output, out)
            })
            .unwrap();
        } else {
            rig.select(next);
        }
        if mode != 3 {
            rig.submit(Command::Remove(rig.first));
        }
        next
    };
    let opened = rig.open();
    assert_eq!(opened.position, Position::ZERO);
    if mode == 3 {
        let seq = rig.queue.pending_handover.unwrap().seq;
        rig.submit(Command::Remove(rig.first));
        rig.settle_withdrawal(seq);
    }
    assert!(rig.queue.target.unwrap().needs_cut());
    rig.enter_cut();
    assert_eq!(rig.queue.current, Some(next));
    rig.close().await;
}

#[kithara::test(tokio)]
async fn removal_failure_drops_dependent_material(#[by_ref] worker_owner: &WorkerOwner) {
    let mut rig = Material::playing(&worker_owner.0, 4).await;
    answer_maintenance(&mut rig.queue, &mut rig.deck);
    (rig.deck.dispatcher, rig.deck.opens) =
        channel(ChannelConfig::builder().capacity(NonZeroUsize::MIN).build());
    rig.append();
    rig.submit(rig.replacement("b.wav")).unwrap();
    let queued = rig.entry_at(TrackId::allocate(), "c.wav");
    assert_eq!(rig.submit(queued), None);
    assert!(!rig.queue.material.is_empty());
    let removal = apply(&mut rig.queue, &mut rig.deck, Command::Remove(rig.first));
    assert!(matches!(removal, Err(PlayError::Full(_))));
    assert!(!rig.queue.track_ids().contains(&rig.first));
    assert!(rig.queue.material.is_empty());
    rig.submit(rig.first_entry());
    assert!(rig.queue.track_ids().contains(&rig.first));
    rig.close().await;
}
