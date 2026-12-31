use std::{collections::VecDeque, num::NonZeroU32};

use kithara_audio::{DecodeErrorKind, TrackFailureKind};
use kithara_command::{Batch, ChannelConfig, Outcome, Seq, When, channel};
use kithara_decode::TrackMetadata;
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_play::{
    Bound, DeckEvent, DeckPart, Outbox, PlayError, PlaybackFault, Player, PlayerConfig, SeekBatch,
    Settled, Slot, SourceFailure, SyncObservation, SyncStatus, Track, TrackCommand, TrackFactory,
    TrackReceipt, TrackSettings, TrackSettingsChange, TrackSnapshot,
    TrackStatus as PlayerTrackStatus, WarpControls,
};
use kithara_render::{LaneFrame, bridge::SlotMark};
use kithara_signal::{AudioSpec, FrameCount, SegmentId, SessionEpoch, SessionFrame};
use kithara_test_utils::kithara;

use super::{
    ActionAtItemEnd, DeckMixerConfig, Queue, QueueCommand, QueueError, QueueEvent, Role,
    TrackStatus,
};
use crate::{
    CrossfadeLength::Seconds,
    CrossfadeSettings, ItemEvent, PlaybackOrder, QueueConfig, QueueSettings, TrackSource,
    Transition,
    queue::{
        slots::Active,
        types::{SeekPosition, TargetBound},
    },
    test_pools::TestPools,
    track::TrackRecord,
};

struct SnapshotTrack(
    TrackSnapshot,
    Vec<(TrackSettingsChange, When<SessionFrame>)>,
    Option<usize>,
    VecDeque<Settled<LaneFrame>>,
    /// Lane-pending state observed by the last owner tick.
    Option<bool>,
    /// Test-only: flip to Released after the next successful admit, standing in
    /// for a receipt the real `Track::admit` observes and settles.
    bool,
);

struct SnapshotFactory;

impl TrackFactory for SnapshotFactory {
    type Track = SnapshotTrack;

    fn track(&self, config: PlayerConfig) -> Result<Self::Track, PlayError> {
        Ok(SnapshotTrack(
            TrackSnapshot {
                sync: None,
                consumed_epoch: None,
                segment: SegmentId::FIRST,
                controls: WarpControls::default(),
                output: kithara_play::SlotOutputSnapshot::default(),
                item: config.item,
                slot: config.slot,
                status: PlayerTrackStatus::Loaded,
                speed: 1.0,
                position: Duration::ZERO,
                duration: None,
                cached: Duration::ZERO,
                abr: None,
                metadata: TrackMetadata::default(),
                mark: None,
                engine_latency: FrameCount::new(0),
                ring_depth: FrameCount::new(0),
                lane_room: 0,
                pending_lane: false,
                pending_playing: None,
                attached: true,
                declick: FrameCount::new(0),
            },
            Vec::new(),
            Some(0),
            VecDeque::new(),
            None,
            false,
        ))
    }
}

impl Player for SnapshotTrack {
    type Command = TrackCommand;
    type Snapshot = TrackSnapshot;

    fn apply(
        &mut self,
        command: Self::Command,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        match command {
            TrackCommand::Configure(change, when) => {
                self.admit(change, when, out)?;
                self.1.push((change, when));
                if matches!(change, TrackSettingsChange::Speed(speed) if speed != self.0.speed) {
                    return Ok(Some(fixture_seq()));
                }
            }
            TrackCommand::Pause { .. } => {
                self.0.status = PlayerTrackStatus::Paused { at: Duration::ZERO };
                return Ok(Some(fixture_seq()));
            }
            _ => {}
        }
        Ok(None)
    }

    fn entry(&self, bound: Bound) -> Option<SessionFrame> {
        Some(match bound {
            Bound::AtOrAfter(at) | Bound::AtOrBefore(at) => at,
        })
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, _out: &mut Outbox<'_>) -> Settled {
        if let TrackReceipt::Deck {
            seq,
            outcome: Outcome::Applied { at, .. },
            batch,
        } = receipt
            && batch
                .commands
                .iter()
                .any(|part| matches!(part, DeckPart::Detach { slot } if Some(*slot) == self.0.slot))
        {
            self.0.status = PlayerTrackStatus::Released;
            self.0.attached = false;
            return Settled::Applied { seq, at: *at };
        }
        Settled::Pending
    }

    fn snapshot(&self) -> Self::Snapshot {
        self.0.clone()
    }

    fn tick(&mut self, _now: SessionFrame, _out: &mut Outbox<'_>) {
        self.4 = Some(self.0.pending_lane);
    }
}

impl Track for SnapshotTrack {
    fn admit(
        &mut self,
        _change: TrackSettingsChange,
        at: When<SessionFrame>,
        _out: &Outbox<'_>,
    ) -> Result<Option<usize>, PlayError> {
        if self.0.lane_room == 0 {
            return Err(PlayError::Full("lane"));
        }
        if matches!(at, When::At(_)) && !matches!(self.0.status, PlayerTrackStatus::Playing { .. })
        {
            return Err(PlayError::Untimed);
        }
        if self.5 {
            self.5 = false;
            self.0.status = PlayerTrackStatus::Released;
            self.0.attached = false;
        }
        Ok(self.2)
    }

    fn cue(
        &mut self,
        _position: Duration,
        _speed: kithara_sync::SpeedCurve,
        _out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        panic!("terminal-event fixture does not send cue commands")
    }

    fn finish_group(&mut self, _result: Result<Seq, &mut Vec<DeckPart>>) {
        panic!("terminal-event fixture does not stage attachments")
    }

    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>> {
        let receipt = self.3.pop_front()?;
        self.0.pending_lane = !self.3.is_empty();
        Some(receipt)
    }

    fn planned(
        &self,
        _at: SessionFrame,
        _sample_rate: NonZeroU32,
    ) -> Result<(Duration, f64), PlayError> {
        panic!("terminal-event fixture does not project a render lane")
    }

    fn planned_end(&self, sample_rate: NonZeroU32) -> Result<Option<SessionFrame>, PlayError> {
        let Some(duration) = self.0.duration else {
            return Ok(None);
        };
        let frames = AudioSpec::mono(sample_rate)
            .frames_for(duration)
            .expect("fixture duration fits frames");
        Ok(Some(SessionFrame::new(
            i64::try_from(frames.get()).expect("fixture end fits i64"),
        )))
    }

    fn planned_law(&self, _at: SessionFrame) -> Result<kithara_sync::SpeedCurve, PlayError> {
        panic!("terminal-event fixture does not project a render lane")
    }

    fn prepare_entry(
        &mut self,
        at: SessionFrame,
        _out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        Ok(!self.0.pending_lane && self.entry(Bound::AtOrAfter(at)).is_some())
    }

    fn prepared_speed(&self) -> Option<&kithara_sync::SpeedCurve> {
        None
    }

    fn projected(&self) -> TrackSettings {
        TrackSettings::default()
    }

    fn seek_applied(&mut self, _seq: Seq) -> Option<bool> {
        panic!("terminal-event fixture does not send speed commands")
    }

    fn source_closed(&self) -> bool {
        true
    }

    fn source_request(&self) -> Option<Seq> {
        None
    }

    fn wants_output(&self) -> bool {
        self.0.pending_lane
            || matches!(
                self.0.status,
                PlayerTrackStatus::Loading
                    | PlayerTrackStatus::Playing { .. }
                    | PlayerTrackStatus::Faded { .. }
            )
    }
}

fn fixture_seq() -> Seq {
    let (mut sender, _inbox) =
        channel::<kithara_play::DeckProtocol>(ChannelConfig::builder().build());
    sender
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: Vec::new(),
            },
        )
        .expect("fixture sequence")
}

type TestQueue = Queue<TestPools, SnapshotFactory>;

#[kithara::test]
fn every_queue_turn_drains_active_and_parked_lane_feedback() {
    let (mut queue, _, _) = selected_second();
    let id = TrackId::allocate();
    let track = SnapshotFactory
        .track(PlayerConfig {
            item: id,
            slot: None,
            settings: TrackSettings::default(),
        })
        .expect("parked track");
    queue.active.park(crate::queue::slots::Parked {
        item: id,
        signal_origin: queue.bus.id(),
        track,
        load: None,
    });
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    for turn in 0..64 {
        let seq = fixture_seq();
        for track in queue.active.tracks_mut() {
            track.0.pending_lane = true;
            track.3.push_back(Settled::Applied {
                seq,
                at: LaneFrame {
                    segment: SegmentId::FIRST,
                    frame: turn,
                },
            });
        }
        queue.tick_with_output(
            SessionFrame::new(0),
            None,
            &mut Outbox::new(&mut deck, &mut dispatcher),
        );
        assert_eq!(queue.active.parked_len(), 1);
        assert!(
            queue.active.tracks_mut().all(|track| track.3.is_empty()),
            "feedback cannot accumulate across owner turns"
        );
        for track in queue.active.tracks_mut() {
            assert_eq!(
                track.4,
                Some(false),
                "track transitions must observe readiness admitted in this owner turn"
            );
        }
    }
}

#[kithara::test]
#[case::fade(false)]
#[case::chain(true)]
fn entry_preparation_preserves_the_queue_target_before_any_transition_part(#[case] auto: bool) {
    let (mut queue, incoming, current) = selected_second();
    let receiver = queue.active.get_mut(0).expect("incoming");
    receiver.role = Role::Incoming;
    receiver.track.0.status = PlayerTrackStatus::Loaded;
    receiver.track.0.pending_lane = true;
    queue.target = Some(super::super::super::types::Target {
        to: incoming,
        bound: Some(TargetBound::Flexible(Bound::AtOrBefore(SessionFrame::new(
            512,
        )))),
        settings: CrossfadeSettings {
            duration: Seconds(0.0),
            ..CrossfadeSettings::default()
        },
        transition: Transition::None,
        reason: crate::AdvanceReason::NaturalEof,
        playing: true,
        auto,
        stale: None,
        continued: None,
        repeat: None,
        chained: false,
        material: None,
    });
    let (mut deck, mut inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    assert_eq!(
        queue
            .send_transition(
                0,
                SessionFrame::new(512),
                &mut Outbox::new(&mut deck, &mut dispatcher)
            )
            .expect("preparation wait"),
        None
    );
    assert_eq!(queue.current, Some(current));
    assert_eq!(queue.target.expect("target remains").to, incoming);
    assert_eq!(
        queue.target.expect("target bound remains").bound,
        Some(TargetBound::Flexible(Bound::AtOrBefore(SessionFrame::new(
            512
        ))))
    );
    assert!(queue.pending_handover.is_none());
    inbox.drain();
    assert!(
        inbox.next_due(SessionFrame::new(512), 1).is_none(),
        "neither half of the transition is sent before entry readiness"
    );
}

#[kithara::test]
fn a_track_settings_change_with_one_full_lane_reaches_no_track() {
    let (mut queue, _, _) = selected_second();
    let outgoing = 0;
    let current = 1;
    queue
        .active
        .get_mut(current)
        .expect("current")
        .track
        .0
        .lane_room = 4;
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    let mut out = Outbox::new(&mut deck, &mut dispatcher);
    let error = queue.apply_command(
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), When::Next),
        None,
        &mut out,
    );
    assert!(matches!(
        error,
        Err(QueueError::Play(PlayError::Full("lane")))
    ));
    for index in [outgoing, current] {
        assert!(
            queue
                .active
                .get(index)
                .expect("receiver")
                .track
                .1
                .is_empty()
        );
    }
    assert_eq!(queue.config.track.speed(), 1.0);
    let silent = &mut queue.active.get_mut(outgoing).expect("outgoing").track;
    silent.0.lane_room = 4;
    silent.0.status = PlayerTrackStatus::Loaded;
    let at = When::At(SessionFrame::new(128));
    queue
        .apply_command(
            QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), at),
            None,
            &mut out,
        )
        .expect("all receivers admit");
    assert!(
        matches!(queue.active.get(current).expect("current").track.1.as_slice(),
        [(TrackSettingsChange::Speed(1.5), sent_at)] if *sent_at == at)
    );
    assert!(matches!(
        queue
            .active
            .get(outgoing)
            .expect("silent")
            .track
            .1
            .as_slice(),
        [(TrackSettingsChange::Speed(1.5), When::Next)]
    ));
    assert_eq!(queue.config.track.speed(), 1.5);
    drop(out);

    let (mut queue, _, _) = selected_second();
    for index in [outgoing, current] {
        let track = &mut queue.active.get_mut(index).expect("receiver").track;
        track.0.lane_room = 4;
        track.0.status = PlayerTrackStatus::Loaded;
        track.2 = Some(1);
    }
    let (mut deck, _deck_inbox) = channel(
        ChannelConfig::builder()
            .capacity(std::num::NonZeroUsize::MIN)
            .build(),
    );
    let mut out = Outbox::new(&mut deck, &mut dispatcher);
    let error = queue.apply_command(
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(2.0), When::Next),
        None,
        &mut out,
    );
    assert!(matches!(
        error,
        Err(QueueError::Play(PlayError::Full("deck")))
    ));
    for index in [outgoing, current] {
        assert!(
            queue
                .active
                .get(index)
                .expect("unmodified receiver")
                .track
                .1
                .is_empty()
        );
    }
    assert_eq!(queue.config.track.speed(), 1.0);
}

#[kithara::test]
#[case(true)]
#[case(false)]
fn a_speed_change_on_the_current_track_withdraws_a_sent_automatic_transition(#[case] auto: bool) {
    let (mut queue, incoming, _) = selected_second();
    let batch = fixture_seq();
    let receiver = queue.active.get_mut(0).expect("incoming");
    receiver.role = Role::Incoming;
    receiver.track.0.status = PlayerTrackStatus::Loaded;
    receiver.track.0.lane_room = 4;
    queue.pending_handover = Some(super::super::super::types::PendingHandover {
        seq: batch,
        item: incoming,
        slot: receiver.slot,
        replacement: false,
        reason: crate::AdvanceReason::NaturalEof,
    });
    queue.active.get_mut(1).expect("current").track.0.lane_room = 4;
    queue.target = Some(super::super::super::types::Target {
        to: incoming,
        bound: Some(TargetBound::Flexible(Bound::AtOrBefore(SessionFrame::new(
            512,
        )))),
        settings: CrossfadeSettings::default(),
        transition: Transition::None,
        reason: crate::AdvanceReason::NaturalEof,
        playing: true,
        auto,
        stale: None,
        continued: None,
        repeat: None,
        chained: false,
        material: None,
    });
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue
        .apply_command(
            QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(2.0), When::Next),
            None,
            &mut Outbox::new(&mut deck, &mut dispatcher),
        )
        .expect("broadcast accepted");
    let target = queue.target.expect("transition retained");
    assert_eq!(target.to, incoming);
    assert_eq!(target.stale, auto.then_some(batch));
    assert_eq!(
        matches!(
            queue.active.get(0).expect("incoming").track.0.status,
            PlayerTrackStatus::Paused { .. }
        ),
        auto
    );
    assert_ne!(
        queue
            .tracks
            .records_mut()
            .iter()
            .find(|record| record.id == incoming)
            .expect("incoming row")
            .status,
        TrackStatus::Cancelled
    );
    for index in [0, 1] {
        queue
            .active
            .get_mut(index)
            .expect("receiver")
            .track
            .1
            .clear();
    }
    let quiet = &mut queue.active.get_mut(0).expect("quiet receiver").track;
    quiet.0.status = PlayerTrackStatus::Loaded;
    quiet.2 = Some(1);
    let current = &mut queue.active.get_mut(1).expect("unchanged current").track;
    current.0.speed = 2.0;
    current.2 = None;
    queue.target.as_mut().expect("pending target").stale = None;
    let (mut deck, _deck_inbox) = channel(
        ChannelConfig::builder()
            .capacity(std::num::NonZeroUsize::MIN)
            .build(),
    );
    queue
        .apply_command(
            QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(2.0), When::Next),
            None,
            &mut Outbox::new(&mut deck, &mut dispatcher),
        )
        .expect("one quiet Adopt and no current withdrawal need one credit");
    assert_eq!(queue.target.expect("target retained").stale, None);
    for index in [0, 1] {
        assert!(matches!(
            queue
                .active
                .get(index)
                .expect("receiver")
                .track
                .1
                .as_slice(),
            [(TrackSettingsChange::Speed(2.0), When::Next)]
        ));
    }
}

fn queue_config() -> QueueConfig<TestPools, SnapshotFactory> {
    QueueConfig {
        factory: SnapshotFactory,
        downloader: None,
        mixer: DeckMixerConfig::default(),
        settings: QueueSettings::default(),
        preload_lead: Duration::from_millis(3_500),
        track: TrackSettings::default(),
        prep: None,
        cancel: None,
        store: None,
        max_concurrent_loads: std::num::NonZeroUsize::new(3).expect("default load cap"),
        runtime: None,
        should_autoplay: false,
        max_history_size: 100,
        playback_order: PlaybackOrder::default(),
        action_at_item_end: ActionAtItemEnd::None,
    }
}

fn blank_queue() -> TestQueue {
    Queue::new(queue_config())
}

fn park_track(queue: &mut TestQueue, status: PlayerTrackStatus) {
    let id = TrackId::allocate();
    let mut track = SnapshotFactory
        .track(PlayerConfig {
            item: id,
            slot: None,
            settings: TrackSettings::default(),
        })
        .expect("parked track");
    track.0.status = status;
    track.0.lane_room = 4;
    queue.active.park(crate::queue::slots::Parked {
        item: id,
        signal_origin: queue.bus.id(),
        track,
        load: None,
    });
}

fn selected_second() -> (TestQueue, TrackId, TrackId) {
    let mut queue = blank_queue();
    let first = TrackId::allocate();
    let second = TrackId::allocate();
    for (id, slot, role) in [
        (first, Slot::new(1), Role::Outgoing),
        (second, Slot::new(0), Role::Current),
    ] {
        queue.tracks.records_mut().push(TrackRecord::new(
            id,
            "repeated".to_owned(),
            TrackSource::from("https://example.com/repeated.mp3"),
            kithara_play::Position::ZERO,
        ));
        queue.tracks.set_status(id, TrackStatus::Loaded);
        let mut track = queue
            .config
            .factory
            .track(PlayerConfig {
                item: id,
                slot: Some(slot),
                settings: TrackSettings::default(),
            })
            .expect("snapshot track");
        track.0.status = PlayerTrackStatus::Playing {
            since: SessionFrame::new(0),
        };
        queue.active.push(Active {
            item: id,
            signal_origin: queue.bus.id(),
            slot,
            track,
            role,
            load: None,
        });
    }
    queue.current = Some(second);
    queue.publish();
    (queue, first, second)
}

#[kithara::test]
#[case::older(SegmentId::FIRST, false)]
#[case::matching(SegmentId::FIRST.next(), true)]
#[case::newer(SegmentId::FIRST.next().next(), true)]
fn an_adopted_seek_yields_to_its_or_a_newer_render_mark(
    #[case] observed: SegmentId,
    #[case] released: bool,
) {
    let (mut queue, _, current) = selected_second();
    let control = queue.control();
    queue.held_position = Some(SeekPosition::Pending {
        item: current,
        signal_origin: queue.bus.id(),
        sent: Some(SeekBatch::Deck(fixture_seq())),
        to: Duration::from_secs(2),
        segment: Some(SegmentId::FIRST.next()),
    });
    let index = queue.active_current_index().expect("current track");
    let track = &mut queue.active.get_mut(index).expect("current slot").track.0;
    track.position = Duration::from_millis(2_250);
    track.segment = observed;
    let epoch = SessionEpoch::new(1);
    let sync = SyncObservation {
        requested: true,
        status: SyncStatus::On,
        accepted: Some((epoch, fixture_seq())),
    };
    track.sync = Some(sync);
    track.consumed_epoch = Some(epoch);
    track.mark = Some(SlotMark {
        session: SessionFrame::new(0),
        lane: LaneFrame {
            segment: observed,
            frame: 0,
        },
        position: track.position,
    });
    queue.publish();
    assert_eq!(control.position_seconds(), Some(2.0));
    queue.deck.mixer.epoch = Some(epoch);
    queue.publish();
    let expected = Some(if released { 2.25 } else { 2.0 });
    assert_eq!(control.position_seconds(), expected);
    assert_eq!(control.playback_view().position, expected);
    let snapshot = control.snapshot();
    let target = (!released).then_some(Duration::from_secs(2));
    assert_eq!(snapshot.requested_position, target);
    let shown = snapshot.track.as_ref().expect("shown track");
    assert_eq!(shown.item, current);
    assert_eq!(shown.sync, Some(sync));
    assert_eq!(shown.position, Duration::from_millis(2_250));
    assert_eq!(shown.position, shown.mark.expect("consumed mark").position);
    assert_eq!(shown.consumed_epoch, Some(epoch));
    assert_eq!(control.rate(), 1.0);
    queue.deck.mixer.epoch = Some(SessionEpoch::new(2));
    queue.publish();
    let stale = control.snapshot();
    let track = stale.track.as_ref().expect("same voice");
    assert_eq!(track.mark, None);
    assert_eq!(track.consumed_epoch, None);
    let waiting = track.sync.expect("linked");
    assert!(waiting.requested);
    assert_eq!(waiting.status, SyncStatus::Preparing);
    assert_eq!(waiting.accepted, None);
    assert_eq!(control.rate(), 0.0);
    assert_eq!(shown.sync, Some(sync));
}

#[kithara::test]
#[case::handover(true, false)]
#[case::new_segment(false, false)]
#[case::same_item_new_source(false, true)]
fn an_old_seek_cannot_move_the_replacement_voice(#[case] handover: bool, #[case] replace: bool) {
    let (mut queue, other, current) = selected_second();
    let control = queue.control();
    let index = queue.active_current_index().expect("initial track");
    let selected = queue.active.get_mut(index).expect("current");
    let scheduled = SyncObservation {
        requested: true,
        status: SyncStatus::Scheduled {
            at: SessionFrame::new(128),
        },
        accepted: None,
    };
    selected.track.0.sync = Some(scheduled);
    queue.publish();
    let before = control.snapshot();
    let seek = before.seek_command(1.0).expect("seek");
    if handover {
        queue.active.get_mut(index).expect("current").role = Role::Outgoing;
        queue.active.get_mut(0).expect("outgoing").role = Role::Current;
        queue.current = Some(other);
    } else {
        let active = queue.active.get_mut(index).expect("current");
        if replace {
            active.signal_origin = active.signal_origin.wrapping_add(1);
        } else {
            active.track.0.segment = active.track.0.segment.next();
        }
        active.track.0.sync = None;
    }
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    let mut out = Outbox::new(&mut deck, &mut dispatcher);
    assert!(matches!(
        queue.apply(seek, &mut out),
        Err(PlayError::NotReady)
    ));
    let after = control.snapshot();
    let shown = after.track.as_ref().expect("replacement");
    assert_eq!(shown.item, if handover { other } else { current });
    assert_eq!(shown.sync, None);
    assert_eq!(after.requested_position, None);
    let original = before.track.as_ref().expect("original track");
    assert_eq!(original.sync, Some(scheduled));
}

fn report(queue: &mut TestQueue, event: DeckEvent) {
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue.item_event(event, None, &mut Outbox::new(&mut deck, &mut dispatcher));
    queue.publish();
}

#[kithara::test]
#[case(Role::Current)]
#[case(Role::Outgoing)]
fn natural_end_names_the_track_that_accepted_the_receipt(#[case] role: Role) {
    let (mut queue, first, second) = selected_second();
    let active = queue
        .active
        .iter()
        .find(|active| active.role == role)
        .expect("active role");
    let slot = active.slot;
    let id = active.item;
    let at = SessionFrame::new(1024);
    let mut events = queue.subscribe::<kithara_play::PlayerEvent>();
    report(&mut queue, DeckEvent::Ended { slot, at });
    assert!(
        events.try_recv().is_err(),
        "an unaccepted end must not be published"
    );
    queue
        .active
        .get_mut(if role == Role::Current { 1 } else { 0 })
        .expect("active track")
        .track
        .0
        .status = PlayerTrackStatus::Ended { at };
    report(&mut queue, DeckEvent::Ended { slot, at });
    let kithara_play::PlayerEvent::ItemDidPlayToEnd { item } =
        events.try_recv().expect("accepted natural end").event
    else {
        panic!("natural end must publish ItemDidPlayToEnd");
    };
    assert_eq!(item.id(), id);
    assert_eq!(id, if role == Role::Current { second } else { first });
    assert_eq!(item.track().slot.value(), u64::from(slot.get()));
    assert!(matches!(
        (role, item),
        (Role::Current, kithara_play::ItemRole::Leading(_))
            | (Role::Outgoing, kithara_play::ItemRole::Outgoing(_))
    ));
}

#[kithara::test]
fn an_underrun_on_the_current_track_reports_a_stall_before_its_recovery() {
    let (mut queue, _, item) = selected_second();
    let current = queue.active_current_index().expect("current track");
    let slot = queue.active.get(current).expect("current track").slot;
    let position = Duration::from_millis(730);
    queue
        .active
        .get_mut(current)
        .expect("current track")
        .track
        .0
        .position = position;
    let mut events = queue.subscribe::<ItemEvent>();
    report(
        &mut queue,
        DeckEvent::UnderrunStarted {
            slot,
            item,
            at: SessionFrame::new(128),
            position: Some(position),
        },
    );
    assert!(matches!(
        events.try_recv().expect("stall starts while PCM is missing").event,
        ItemEvent::PlaybackStalled { id, position: actual }
            if id == item && actual == position
    ));
    assert!(events.try_recv().is_err(), "recovery needs a later RT edge");
    report(
        &mut queue,
        DeckEvent::UnderrunEnded {
            slot,
            item,
            at: SessionFrame::new(192),
            position: Some(position),
            frames: 64,
            recovered: true,
        },
    );
    assert!(matches!(
        events.try_recv().expect("PCM recovery").event,
        ItemEvent::PlaybackLikelyToKeepUp { id, position: actual, frames: 64 }
            if id == item && actual == position
    ));
    assert!(events.try_recv().is_err());
}

#[kithara::test]
#[case::outgoing(Slot::new(1))]
#[case::unknown(Slot::new(2))]
#[case::reused_slot(Slot::new(0))]
fn an_underrun_start_on_a_track_that_is_not_current_reports_nothing(#[case] slot: Slot) {
    let (mut queue, first, _) = selected_second();
    let mut events = queue.subscribe::<ItemEvent>();
    report(
        &mut queue,
        DeckEvent::UnderrunStarted {
            slot,
            item: first,
            at: SessionFrame::new(128),
            position: Some(Duration::from_millis(730)),
        },
    );
    assert!(events.try_recv().is_err());
}

#[kithara::test]
#[case::outgoing(Role::Outgoing)]
#[case::leaving(Role::Leaving)]
fn an_underrun_recovery_survives_a_current_track_handover(#[case] role: Role) {
    let (mut queue, successor, item) = selected_second();
    let current = queue.active_current_index().expect("current track");
    let slot = queue.active.get(current).expect("current track").slot;
    let mut events = queue.subscribe::<ItemEvent>();
    report(
        &mut queue,
        DeckEvent::UnderrunStarted {
            slot,
            item,
            at: SessionFrame::new(128),
            position: Some(Duration::from_millis(730)),
        },
    );
    assert!(matches!(events.try_recv().expect("active stall").event,
        ItemEvent::PlaybackStalled { id, .. } if id == item));
    let previous = queue.active.get_mut(current).expect("previous current");
    previous.role = role;
    previous.track.0.position = Duration::from_secs(9);
    queue.active.get_mut(0).expect("successor").role = Role::Current;
    queue.current = Some(successor);
    report(
        &mut queue,
        DeckEvent::UnderrunEnded {
            slot,
            item,
            at: SessionFrame::new(192),
            position: Some(Duration::from_millis(740)),
            frames: 64,
            recovered: true,
        },
    );
    assert!(
        matches!(events.try_recv().expect("original item recovery").event,
        ItemEvent::PlaybackLikelyToKeepUp { id, position, frames: 64 }
            if id == item && position == Duration::from_millis(740))
    );
    assert!(events.try_recv().is_err());
}

#[kithara::test]
fn an_underrun_recovery_survives_a_detach_receipt_and_slot_reuse() {
    let (mut queue, successor, item) = selected_second();
    let slot = queue.active.get(1).expect("current").slot;
    let mut events = queue.subscribe::<ItemEvent>();
    report(
        &mut queue,
        DeckEvent::UnderrunStarted {
            slot,
            item,
            at: SessionFrame::new(128),
            position: Some(Duration::from_millis(730)),
        },
    );
    assert!(matches!(events.try_recv().expect("active stall").event,
        ItemEvent::PlaybackStalled { id, .. } if id == item));
    queue.active.get_mut(1).expect("current").role = Role::Leaving;
    let seq = fixture_seq();
    let outcome = Outcome::Applied {
        at: SessionFrame::new(192),
        data: (),
    };
    let mut batch = Batch {
        basis: vec![(slot, None)],
        commands: vec![DeckPart::Detach { slot }],
    };
    let (mut deck, _inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue.settle_with_output(
        TrackReceipt::Deck {
            seq,
            outcome: &outcome,
            batch: &mut batch,
        },
        None,
        &mut Outbox::new(&mut deck, &mut dispatcher),
    );
    assert!(queue.active.iter().all(|active| active.item != item));
    let replacement = queue.active.get_mut(0).expect("successor retains custody");
    replacement.slot = slot;
    replacement.track.0.slot = Some(slot);
    replacement.track.0.position = Duration::from_secs(9);
    replacement.role = Role::Current;
    queue.current = Some(successor);
    report(
        &mut queue,
        DeckEvent::UnderrunEnded {
            slot,
            item,
            at: SessionFrame::new(192),
            position: Some(Duration::from_millis(740)),
            frames: 64,
            recovered: false,
        },
    );
    assert!(
        matches!(events.try_recv().expect("retired item recovery").event,
        ItemEvent::PlaybackLikelyToKeepUp { id, position, frames: 64 }
            if id == item && position == Duration::from_millis(740))
    );
    assert!(events.try_recv().is_err());
    assert_eq!(queue.current, Some(successor));
}

#[kithara::test]
fn an_untimed_underrun_does_not_invent_a_media_position() {
    let (mut queue, _, item) = selected_second();
    let slot = queue.active.get(1).expect("current").slot;
    let mut events = queue.subscribe::<ItemEvent>();
    for event in [
        DeckEvent::UnderrunStarted {
            slot,
            item,
            at: SessionFrame::new(128),
            position: None,
        },
        DeckEvent::UnderrunEnded {
            slot,
            item,
            at: SessionFrame::new(192),
            position: None,
            frames: 64,
            recovered: false,
        },
    ] {
        report(&mut queue, event);
        assert!(events.try_recv().is_err());
    }
}

fn accepted_failure(queue: &mut TestQueue, id: TrackId, fault: PlaybackFault) -> DeckEvent {
    let active = queue
        .active
        .iter_mut()
        .find(|active| active.item == id)
        .expect("active fixture item");
    let at = SessionFrame::new(7);
    active.track.0.status = PlayerTrackStatus::Failed { at, fault };
    DeckEvent::Failed {
        slot: active.slot,
        at,
        fault,
    }
}

fn decode_fault() -> PlaybackFault {
    PlaybackFault::Source(TrackFailureKind::Decode {
        kind: DecodeErrorKind::InvalidData,
    })
}

#[kithara::test]
fn leading_failure_marks_the_played_entry_when_sources_repeat() {
    let (mut queue, first, second) = selected_second();
    let event = accepted_failure(&mut queue, second, decode_fault());
    report(&mut queue, event);
    assert!(
        !matches!(
            queue.track(first).map(|entry| entry.status),
            Some(TrackStatus::Failed(_))
        ),
        "an event for the second repeated source must not fail the first entry"
    );
    assert!(
        matches!(
            queue.track(second).map(|entry| entry.status),
            Some(TrackStatus::Failed(_))
        ),
        "the entry named by the player event must be failed"
    );
}

#[kithara::test]
#[case::invalid_data(PlaybackFault::Source(TrackFailureKind::Decode { kind: DecodeErrorKind::InvalidData }))]
#[case::unsupported_codec(PlaybackFault::Source(TrackFailureKind::Decode { kind: DecodeErrorKind::UnsupportedCodec }))]
#[case::direct_io(PlaybackFault::Source(TrackFailureKind::Decode { kind: DecodeErrorKind::Io }))]
#[case::output_rate(PlaybackFault::OutputRateMismatch)]
#[case::output_range(PlaybackFault::OutputRangeUnavailable)]
fn a_leading_failure_records_the_fault_the_player_reported(#[case] fault: PlaybackFault) {
    let (mut queue, first, second) = selected_second();
    let mut events = queue.subscribe::<QueueEvent>();
    let event = accepted_failure(&mut queue, second, fault);
    report(&mut queue, event);
    let Some(TrackStatus::Failed(failure)) = queue.track(second).map(|entry| entry.status) else {
        panic!("the entry named by the player event must be failed");
    };
    let published = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|envelope| match envelope.event {
            QueueEvent::TrackLoadFailed {
                id,
                failure,
                auto_skipped,
            } => Some((id, failure, auto_skipped)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(published, [(second, failure.clone(), false)]);
    assert_eq!(
        failure,
        SourceFailure::from(fault),
        "status and event must report the real cause without fabricating an engine failure"
    );
    assert!(
        !matches!(
            queue.track(first).map(|entry| entry.status),
            Some(TrackStatus::Failed(_))
        ),
        "a repeated URI does not make the first entry the failed item"
    );
    report(&mut queue, event);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .all(|envelope| !matches!(envelope.event, QueueEvent::TrackLoadFailed { .. }))
    );
}

#[kithara::test]
#[case::stale(false)]
#[case::paused(true)]
fn a_stale_or_paused_failure_cannot_change_status_or_publish_a_failure(#[case] paused: bool) {
    let (mut queue, first, second) = selected_second();
    let reported = if paused { second } else { first };
    if paused {
        let active = queue
            .active
            .iter_mut()
            .find(|active| active.item == second)
            .expect("setup allocates a player slot");
        assert_eq!(active.role, Role::Current);
        active.track.0.status = PlayerTrackStatus::Paused { at: Duration::ZERO };
        assert!(
            matches!(active.track.0.status, PlayerTrackStatus::Paused { .. }),
            "setup must pause the active player"
        );
        assert_eq!(queue.current().map(|entry| entry.id), Some(second));
    }
    let before = queue
        .track(reported)
        .expect("the reported entry exists")
        .status;
    let mut events = queue.subscribe::<QueueEvent>();
    let slot = queue
        .active
        .iter()
        .find(|active| active.item == reported)
        .expect("reported player slot")
        .slot;
    report(
        &mut queue,
        DeckEvent::Failed {
            slot,
            at: SessionFrame::new(7),
            fault: decode_fault(),
        },
    );
    assert_eq!(queue.current().map(|entry| entry.id), Some(second));
    assert_eq!(
        queue.track(reported).expect("the entry survives").status,
        before
    );
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .all(|envelope| !matches!(envelope.event, QueueEvent::TrackLoadFailed { .. })),
        "an ignored item failure must not publish a queue failure"
    );
}

#[kithara::test]
fn background_end_and_failure_leave_the_current_entry_untouched() {
    let (mut queue, background, current) = selected_second();
    report(
        &mut queue,
        DeckEvent::Ended {
            slot: Slot::new(1),
            at: SessionFrame::new(7),
        },
    );
    let event = accepted_failure(&mut queue, background, decode_fault());
    report(&mut queue, event);
    assert_eq!(queue.current().map(|entry| entry.id), Some(current));
    assert!(
        !matches!(
            queue.track(background).map(|entry| entry.status),
            Some(TrackStatus::Failed(_))
        ),
        "a background failure must not fail its queue entry"
    );
}

#[kithara::test]
fn failed_playback_stopped_notification_carries_the_role() {
    let (mut queue, background, _) = selected_second();
    let event = accepted_failure(&mut queue, background, decode_fault());
    report(&mut queue, event);
    let active = queue
        .active
        .iter()
        .find(|active| active.item == background)
        .expect("outgoing player remains resident");
    assert_eq!(active.role, Role::Outgoing);
    assert!(matches!(
        active.track.snapshot().status,
        PlayerTrackStatus::Failed {
            fault: PlaybackFault::Source(TrackFailureKind::Decode {
                kind: DecodeErrorKind::InvalidData
            }),
            ..
        }
    ));
}

#[kithara::test]
#[case::remaining_equals_crossfade(162.0, 157.0, 5.0, None, true)]
#[case::remaining_below_crossfade(162.0, 160.0, 5.0, None, true)]
#[case::far_from_end(162.0, 100.0, 5.0, None, false)]
#[case::already_armed_for_same_track(162.0, 160.0, 5.0, Some(true), false)]
#[case::armed_for_different_track_still_arms(162.0, 160.0, 5.0, Some(false), true)]
#[case::crossfade_zero_at_tail_no_pre_arm(162.0, 161.9, 0.0, None, false)]
#[case::crossfade_zero_quiet_middle(162.0, 161.0, 0.0, None, false)]
#[case::zero_position_rejected(162.0, 0.0, 5.0, None, false)]
#[case::zero_duration_rejected(0.0, 10.0, 5.0, None, false)]
fn should_arm_crossfade_cases(
    #[case] duration: f64,
    #[case] position: f64,
    #[case] crossfade: f32,
    #[case] armed_for_current: Option<bool>,
    #[case] expected: bool,
) {
    let (mut queue, outgoing, current) = selected_second();
    let rate = NonZeroU32::new(10_000).expect("fixture sample rate");
    let spec = AudioSpec::mono(rate);
    let now = SessionFrame::new(
        i64::try_from(
            spec.frames_for(Duration::from_secs_f64(position))
                .expect("fixture position")
                .get(),
        )
        .expect("fixture clock"),
    );
    queue.deck.mixer.sample_rate = rate.get();
    queue.clock = Some((now, FrameCount::new(0)));
    queue.config.action_at_item_end = ActionAtItemEnd::Advance;
    let settings = CrossfadeSettings {
        duration: Seconds(crossfade),
        ..CrossfadeSettings::default()
    };
    queue.config.settings = QueueSettings::builder().crossfade(settings).build();
    let track = queue
        .active
        .iter_mut()
        .find(|active| active.item == current)
        .expect("current fixture track");
    track.track.0.position = Duration::from_secs_f64(position);
    track.track.0.duration = Some(Duration::from_secs_f64(duration));
    let incoming = TrackId::allocate();
    queue.tracks.records_mut().push(TrackRecord::new(
        incoming,
        "next".to_owned(),
        TrackSource::from("https://example.com/next.mp3"),
        kithara_play::Position::ZERO,
    ));
    let mut track = queue
        .config
        .factory
        .track(PlayerConfig {
            item: incoming,
            slot: Some(Slot::new(2)),
            settings: TrackSettings::default(),
        })
        .expect("pending fixture track");
    track.0.status = PlayerTrackStatus::Loading;
    queue.active.push(Active {
        item: incoming,
        signal_origin: queue.bus.id(),
        slot: Slot::new(2),
        track,
        role: Role::Preloaded,
        load: Some(crate::queue::slots::LoadState::Opening(fixture_seq())),
    });
    queue.current = Some(current);
    if armed_for_current == Some(true) {
        queue.target = Some(crate::queue::types::Target {
            to: incoming,
            bound: Some(
                queue
                    .auto_bound(settings, None)
                    .expect("auto bound")
                    .map(TargetBound::Flexible)
                    .expect("known duration"),
            ),
            settings,
            transition: Transition::Crossfade,
            reason: crate::AdvanceReason::NaturalEof,
            playing: true,
            auto: true,
            stale: None,
            continued: None,
            repeat: None,
            chained: false,
            material: None,
        });
    } else if armed_for_current == Some(false) {
        assert!(
            queue
                .active
                .iter()
                .any(|active| active.item == outgoing && active.role == Role::Outgoing)
        );
    }
    let before = queue.target.map(|target| target.to);
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue
        .tick_deadlines(now, None, &mut Outbox::new(&mut deck, &mut dispatcher))
        .expect("automatic transition admission");
    assert_eq!(before.is_none() && queue.target.is_some(), expected);
    if expected {
        let target = queue.target.expect("one auto transition");
        assert_eq!(target.to, incoming);
        assert!(target.auto);
        let sent = target.bound;
        queue
            .tick_deadlines(now, None, &mut Outbox::new(&mut deck, &mut dispatcher))
            .expect("repeat deadline tick");
        assert_eq!(queue.target.expect("same transition").bound, sent);
    }
}

#[kithara::test]
#[case::failed(Some(decode_fault()))]
#[case::unready(None)]
fn only_a_failed_private_receiver_ends_its_source_change(#[case] fault: Option<PlaybackFault>) {
    let (mut queue, _, current) = selected_second();
    let accepted = queue.control().current().expect("current").url;
    queue
        .tracks
        .stage_source(
            current,
            TrackSource::from("https://example.com/alternate.mp3"),
            kithara_play::Position::ZERO,
        )
        .expect("staged source");
    let slot = Slot::new(2);
    let mut track = queue
        .config
        .factory
        .track(PlayerConfig {
            item: current,
            slot: Some(slot),
            settings: TrackSettings::default(),
        })
        .expect("snapshot track");
    track.0.status = fault.map_or(PlayerTrackStatus::Loading, |fault| {
        PlayerTrackStatus::Failed {
            fault,
            at: SessionFrame::new(7),
        }
    });
    queue.active.push(Active {
        item: current,
        signal_origin: queue.bus.id(),
        slot,
        track,
        role: Role::Incoming,
        load: None,
    });
    queue.target = Some(super::super::super::types::Target {
        to: current,
        bound: None,
        settings: CrossfadeSettings::default(),
        transition: Transition::None,
        reason: crate::AdvanceReason::UserSelect,
        playing: true,
        auto: false,
        stale: None,
        continued: None,
        repeat: None,
        chained: false,
        material: None,
    });
    queue.clock = Some((SessionFrame::new(64), FrameCount::new(128)));
    let mut events = queue.subscribe::<QueueEvent>();
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue
        .transition_loaded(&mut Outbox::new(&mut deck, &mut dispatcher))
        .expect("readiness pass");
    queue.publish();

    let failed = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event.event {
            QueueEvent::TrackLoadFailed {
                id,
                failure,
                auto_skipped: false,
            } if id == current => Some(failure),
            _ => None,
        })
        .collect::<Vec<_>>();
    let after = queue.control().current().expect("current");
    assert_eq!(
        (
            queue.target.is_some(),
            queue.tracks.is_changing_source(current),
            after.source_failed,
            failed,
        ),
        (
            fault.is_none(),
            fault.is_none(),
            fault.is_some(),
            fault
                .iter()
                .copied()
                .map(SourceFailure::from)
                .collect::<Vec<_>>(),
        ),
        "only a terminal receiver ends the change"
    );
    if fault.is_some() {
        assert_eq!((after.id, after.url), (current, accepted));
    }
}

#[kithara::test]
#[case::loaded(None)]
#[case::failed(Some(decode_fault()))]
fn an_applied_seat_hands_the_slot_to_its_replacement(#[case] fault: Option<PlaybackFault>) {
    use super::super::super::types::{Continuation, Target};

    let (mut queue, _, current) = selected_second();
    let alternate = TrackSource::from("https://example.com/alternate.mp3");
    queue
        .tracks
        .stage_source(current, alternate, kithara_play::Position::from_secs(1))
        .expect("staged source");
    let slot = Slot::new(0);
    let mut track = queue
        .config
        .factory
        .track(PlayerConfig {
            item: current,
            slot: Some(slot),
            settings: TrackSettings::default(),
        })
        .expect("snapshot track");
    track.0.status = fault.map_or(PlayerTrackStatus::Loaded, |fault| {
        PlayerTrackStatus::Failed {
            fault,
            at: SessionFrame::new(7),
        }
    });
    queue.active.stage(Active {
        item: current,
        signal_origin: queue.bus.id(),
        slot,
        track,
        role: Role::Incoming,
        load: None,
    });
    let seat = fixture_seq();
    queue.target = Some(Target {
        to: current,
        bound: None,
        settings: CrossfadeSettings::default(),
        transition: Transition::None,
        reason: crate::AdvanceReason::UserSelect,
        playing: false,
        auto: false,
        stale: None,
        continued: Some(Continuation::Seat(seat)),
        repeat: None,
        chained: false,
        material: None,
    });
    queue.clock = Some((SessionFrame::new(8), FrameCount::new(128)));
    queue.deck.mixer.sample_rate = 48_000;
    let replacement = queue.incoming_index(current).expect("staged replacement");
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    let mut out = Outbox::new(&mut deck, &mut dispatcher);

    queue
        .transition_settled(
            replacement,
            &Settled::Applied {
                seq: seat,
                at: SessionFrame::new(8),
            },
            &mut out,
        )
        .expect("seat receipt");
    queue.transition_loaded(&mut out).expect("readiness pass");
    queue.publish();

    let owner = queue
        .active_current_index()
        .and_then(|index| queue.active.get(index))
        .expect("the slot keeps a current owner");
    assert_eq!(
        (
            queue.target.is_none(),
            queue.tracks.is_changing_source(current),
            owner.slot,
            owner.track.snapshot().as_ref().status,
            queue.control().current().and_then(|track| track.url),
        ),
        (
            true,
            false,
            slot,
            fault.map_or(PlayerTrackStatus::Loaded, |fault| {
                PlayerTrackStatus::Failed {
                    at: SessionFrame::new(7),
                    fault,
                }
            }),
            Some("https://example.com/alternate.mp3".to_owned()),
        ),
        "the seated receiver's track owns the slot whatever its status"
    );
}

#[kithara::test]
#[case::submitted_seat(true)]
#[case::unsubmitted(false)]
fn a_seek_binds_to_a_paused_replacement_seat(#[case] submitted: bool) {
    use super::super::super::types::{Continuation, MaterialEntry, Target};

    let (mut queue, first, current) = selected_second();
    for id in [first, current] {
        let index = queue
            .active
            .position(|active| active.item == id)
            .expect("seated");
        queue.active.get_mut(index).expect("seated").track.0.status = PlayerTrackStatus::Paused {
            at: Duration::from_secs(1),
        };
    }
    queue
        .tracks
        .stage_source(
            current,
            TrackSource::from("https://example.com/alternate.mp3"),
            kithara_play::Position::from_secs(1),
        )
        .expect("staged source");
    let slot = Slot::new(0);
    let mut track = queue
        .config
        .factory
        .track(PlayerConfig {
            item: current,
            slot: Some(slot),
            settings: TrackSettings::default(),
        })
        .expect("snapshot track");
    track.0.status = PlayerTrackStatus::Loaded;
    queue.active.stage(Active {
        item: current,
        signal_origin: queue.bus.id(),
        slot,
        track,
        role: Role::Incoming,
        load: None,
    });
    queue.target = Some(Target {
        to: current,
        bound: None,
        settings: CrossfadeSettings::default(),
        transition: Transition::None,
        reason: crate::AdvanceReason::UserSelect,
        playing: false,
        auto: false,
        stale: None,
        continued: submitted.then(|| Continuation::Seat(fixture_seq())),
        repeat: None,
        chained: false,
        material: Some(MaterialEntry::Unbound),
    });
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());

    let result = queue.seek_to(
        Duration::from_secs(5),
        &mut Outbox::new(&mut deck, &mut dispatcher),
    );

    assert!(matches!(result, Ok(None)), "{result:?}");
    assert_eq!(
        (
            queue.target.and_then(|target| target.material),
            queue.tracks.is_changing_source(current),
            queue.incoming_index(current).is_some(),
            queue.held_position.is_none(),
        ),
        (
            Some(MaterialEntry::Held(Duration::from_secs(5))),
            true,
            true,
            true,
        ),
    );
}

#[kithara::test]
#[case::unheld(None, PlayerTrackStatus::Released)]
#[case::another_current_slot(Some(Slot::new(1)), PlayerTrackStatus::Playing { since: SessionFrame::new(0) })]
#[case::same_current_slot(Some(Slot::new(0)), PlayerTrackStatus::Playing { since: SessionFrame::new(0) })]
#[case::ended_current_slot(Some(Slot::new(0)), PlayerTrackStatus::Ended { at: SessionFrame::new(7) })]
#[case::failed_current_slot(Some(Slot::new(0)), PlayerTrackStatus::Failed { at: SessionFrame::new(7), fault: decode_fault() })]
fn a_submitted_paused_seat_only_blocks_cancellation_of_its_current_slot(
    #[case] current_slot: Option<Slot>,
    #[case] current_status: PlayerTrackStatus,
) {
    use super::super::super::types::{Continuation, Target};

    let (mut queue, _, current) = selected_second();
    queue.active.remove(0);
    let active = queue.active.get_mut(0).expect("the current receiver");
    if let Some(slot) = current_slot {
        active.slot = slot;
        active.track.0.slot = Some(slot);
        active.track.0.status = current_status;
    } else {
        active.role = Role::Leaving;
        active.track.0.status = PlayerTrackStatus::Released;
        queue.current = None;
    }
    let incoming = TrackId::allocate();
    let slot = Slot::new(0);
    queue.tracks.records_mut().push(TrackRecord::new(
        incoming,
        "incoming".to_owned(),
        TrackSource::from("https://example.com/incoming.mp3"),
        kithara_play::Position::ZERO,
    ));
    queue.tracks.set_status(incoming, TrackStatus::Loaded);
    let track = queue
        .config
        .factory
        .track(PlayerConfig {
            item: incoming,
            slot: Some(slot),
            settings: TrackSettings::default(),
        })
        .expect("the incoming receiver");
    queue.active.stage(Active {
        item: incoming,
        signal_origin: queue.bus.id(),
        slot,
        track,
        role: Role::Incoming,
        load: None,
    });
    queue.target = Some(Target {
        to: incoming,
        bound: None,
        settings: CrossfadeSettings::default(),
        transition: Transition::None,
        reason: if current_slot.is_some() {
            crate::AdvanceReason::UserSelect
        } else {
            crate::AdvanceReason::InitialLoad
        },
        playing: false,
        auto: false,
        stale: None,
        continued: Some(Continuation::Seat(fixture_seq())),
        repeat: None,
        chained: false,
        material: None,
    });
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    let protected = current_slot == Some(slot);

    let result = queue.remove_entry(incoming, None, &mut Outbox::new(&mut deck, &mut dispatcher));

    if protected {
        assert!(matches!(result, Err(QueueError::NotReady(id)) if id == incoming));
    } else {
        result.expect("a seat that does not replace the current receiver can be retired");
    }
    assert_eq!(queue.current, current_slot.map(|_| current));
    assert_eq!(queue.target.is_some(), protected);
    assert_eq!(
        queue
            .tracks
            .records()
            .iter()
            .any(|record| record.id == incoming),
        protected
    );
    let retained = queue
        .active
        .iter()
        .find(|active| active.item == incoming)
        .expect("the player retains its receiver until its receipt");
    assert_eq!(
        retained.role,
        if protected {
            Role::Incoming
        } else {
            Role::Leaving
        }
    );
}

#[kithara::test]
#[case::attached(false, true)]
#[case::failed_attached(true, true)]
#[case::failed_detached(true, false)]
fn a_replacement_keeps_its_target_until_the_previous_receiver_finishes_leaving(
    #[case] failed: bool,
    #[case] attached: bool,
) {
    use super::super::super::types::Target;
    let (mut queue, _, current) = selected_second();
    let slot = queue.active.get(0).expect("old receiver").slot;
    queue.active.get_mut(0).expect("old receiver").role = Role::Leaving;
    let old = queue.active.get_mut(0).expect("leaving receiver");
    old.track.0.attached = attached;
    if failed {
        old.track.0.status = PlayerTrackStatus::Failed {
            at: SessionFrame::new(7),
            fault: decode_fault(),
        };
    }
    let mut track = queue
        .config
        .factory
        .track(PlayerConfig {
            item: current,
            slot: Some(slot),
            settings: TrackSettings::default(),
        })
        .expect("replacement");
    track.0.status = PlayerTrackStatus::Loaded;
    queue.active.stage(Active {
        item: current,
        signal_origin: queue.bus.id(),
        slot,
        track,
        role: Role::Incoming,
        load: None,
    });
    queue.target = Some(Target {
        to: current,
        bound: None,
        settings: CrossfadeSettings::default(),
        transition: Transition::None,
        reason: crate::AdvanceReason::UserSelect,
        playing: false,
        auto: false,
        stale: None,
        continued: None,
        repeat: None,
        chained: false,
        material: None,
    });
    queue.current = None;
    queue.clock = Some((SessionFrame::new(8), FrameCount::new(128)));
    queue.deck.mixer.sample_rate = 48_000;
    let (mut deck, _inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _loads) = channel(ChannelConfig::builder().build());
    let mut out = Outbox::new(&mut deck, &mut dispatcher);
    if attached {
        assert_eq!(
            queue
                .transition_loaded(&mut out)
                .expect("accepted selection remains pending"),
            None
        );
        assert_eq!(
            queue.target.expect("retain target until release").to,
            current
        );
        assert!(queue.target.expect("target").continued.is_none());
        queue
            .active
            .get_mut(0)
            .expect("release completes")
            .track
            .0
            .status = PlayerTrackStatus::Released;
        queue.reap_released();
        queue
            .transition_loaded(&mut out)
            .expect("the released slot permits its successor");
    } else {
        queue
            .transition_loaded(&mut out)
            .expect("a detached failed receiver cannot hold the slot");
    }
    assert!(
        queue.target.is_none()
            || queue
                .target
                .is_some_and(|target| target.continued.is_some())
    );
}

#[kithara::test]
fn a_released_parked_receiver_is_skipped_while_a_live_one_is_applied() {
    let mut queue = blank_queue();
    park_track(&mut queue, PlayerTrackStatus::Released);
    queue
        .active
        .parked_iter_mut()
        .next()
        .expect("released parked")
        .track
        .0
        .lane_room = 0;
    park_track(&mut queue, PlayerTrackStatus::Loaded);
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue
        .apply_command(
            QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), When::Next),
            None,
            &mut Outbox::new(&mut deck, &mut dispatcher),
        )
        .expect("live parked receiver admits");
    let mut parked = queue.active.parked_iter();
    let released = parked.next().expect("released parked");
    let live = parked.next().expect("live parked");
    assert!(
        released.track.1.is_empty(),
        "a released receiver admits and applies nothing"
    );
    assert!(matches!(
        live.track.1.as_slice(),
        [(TrackSettingsChange::Speed(1.5), When::Next)]
    ));
    assert_eq!(queue.config.track.speed(), 1.5);
}

#[kithara::test]
fn a_parked_receiver_released_by_admit_is_skipped_on_apply() {
    let mut queue = blank_queue();
    park_track(&mut queue, PlayerTrackStatus::Loaded);
    queue
        .active
        .parked_iter_mut()
        .next()
        .expect("parked")
        .track
        .5 = true;
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue
        .apply_command(
            QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), When::Next),
            None,
            &mut Outbox::new(&mut deck, &mut dispatcher),
        )
        .expect("admission succeeds");
    let parked = queue.active.parked_iter().next().expect("parked");
    assert_eq!(
        parked.track.0.status,
        PlayerTrackStatus::Released,
        "admit observed and settled the release receipt"
    );
    assert!(
        parked.track.1.is_empty(),
        "the receiver released by admit is re-read and skipped on apply"
    );
    assert_eq!(queue.config.track.speed(), 1.5);
}

#[kithara::test]
fn a_timed_change_with_no_sounding_receiver_is_untimed_before_admission() {
    let (mut queue, _, _) = selected_second();
    for index in [0, 1] {
        let track = &mut queue.active.get_mut(index).expect("receiver").track;
        track.0.status = PlayerTrackStatus::Loaded;
        track.0.lane_room = 0;
    }
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    let result = queue.apply_command(
        QueueCommand::ConfigureTrack(
            TrackSettingsChange::Speed(1.5),
            When::At(SessionFrame::new(128)),
        ),
        None,
        &mut Outbox::new(&mut deck, &mut dispatcher),
    );
    assert!(matches!(result, Err(QueueError::Play(PlayError::Untimed))));
    for index in [0, 1] {
        assert!(
            queue
                .active
                .get(index)
                .expect("receiver")
                .track
                .1
                .is_empty(),
            "no receiver admits or applies before the timed check"
        );
    }
    assert_eq!(queue.config.track.speed(), 1.0);
}

#[kithara::test]
fn a_sounding_outgoing_receiver_keeps_its_timing_when_no_current_is_sounding() {
    let (mut queue, _, _) = selected_second();
    for index in [0, 1] {
        queue
            .active
            .get_mut(index)
            .expect("receiver")
            .track
            .0
            .lane_room = 4;
    }
    // The outgoing receiver stays sounding (Playing); the current goes silent.
    queue.active.get_mut(1).expect("current").track.0.status = PlayerTrackStatus::Loaded;
    let at = When::At(SessionFrame::new(128));
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    queue
        .apply_command(
            QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), at),
            None,
            &mut Outbox::new(&mut deck, &mut dispatcher),
        )
        .expect("sounding outgoing admits");
    assert!(matches!(
        queue.active.get(0).expect("outgoing").track.1.as_slice(),
        [(TrackSettingsChange::Speed(1.5), sent_at)] if *sent_at == at
    ));
    assert!(matches!(
        queue.active.get(1).expect("current").track.1.as_slice(),
        [(TrackSettingsChange::Speed(1.5), When::Next)]
    ));
}

#[kithara::test]
fn a_late_admission_refusal_keeps_earlier_receipt_effects_without_applying() {
    let (mut queue, _, _) = selected_second();
    let receiver = queue.active.get_mut(0).expect("outgoing");
    receiver.track.0.lane_room = 4;
    receiver.track.5 = true;
    queue.active.get_mut(1).expect("current").track.0.lane_room = 0;
    let (mut deck, _deck_inbox) = channel(ChannelConfig::builder().build());
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    let result = queue.apply_command(
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), When::Next),
        None,
        &mut Outbox::new(&mut deck, &mut dispatcher),
    );
    assert!(matches!(
        result,
        Err(QueueError::Play(PlayError::Full("lane")))
    ));
    assert_eq!(
        queue.active.get(0).expect("outgoing").track.0.status,
        PlayerTrackStatus::Released,
        "the earlier admission's receipt effect is retained"
    );
    for index in [0, 1] {
        assert!(
            queue
                .active
                .get(index)
                .expect("receiver")
                .track
                .1
                .is_empty(),
            "a refused admission applies nothing"
        );
    }
    assert_eq!(queue.config.track.speed(), 1.0);
}

#[kithara::test]
fn a_current_zero_cost_move_still_consumes_the_withdrawal_slot() {
    let (mut queue, incoming, _) = selected_second();
    let batch = fixture_seq();
    let receiver = queue.active.get_mut(0).expect("incoming");
    receiver.role = Role::Incoming;
    receiver.track.0.status = PlayerTrackStatus::Loaded;
    receiver.track.0.lane_room = 4;
    receiver.track.2 = Some(1);
    queue.pending_handover = Some(super::super::super::types::PendingHandover {
        seq: batch,
        item: incoming,
        slot: receiver.slot,
        replacement: false,
        reason: crate::AdvanceReason::NaturalEof,
    });
    let current = queue.active.get_mut(1).expect("current");
    current.track.0.lane_room = 4;
    // Zero-cost admission still reserves the pending auto-withdrawal credit.
    // Capacity is checked before any settings are applied.
    current.track.2 = Some(0);
    queue.target = Some(super::super::super::types::Target {
        to: incoming,
        bound: Some(TargetBound::Flexible(Bound::AtOrBefore(SessionFrame::new(
            512,
        )))),
        settings: CrossfadeSettings::default(),
        transition: Transition::None,
        reason: crate::AdvanceReason::NaturalEof,
        playing: true,
        auto: true,
        stale: None,
        continued: None,
        repeat: None,
        chained: false,
        material: None,
    });
    let (mut deck, _deck_inbox) = channel(
        ChannelConfig::builder()
            .capacity(std::num::NonZeroUsize::MIN)
            .build(),
    );
    let (mut dispatcher, _dispatcher_inbox) = channel(ChannelConfig::builder().build());
    let result = queue.apply_command(
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(2.0), When::Next),
        None,
        &mut Outbox::new(&mut deck, &mut dispatcher),
    );
    assert!(matches!(
        result,
        Err(QueueError::Play(PlayError::Full("deck")))
    ));
    assert_eq!(queue.config.track.speed(), 1.0);
    for index in [0, 1] {
        assert!(
            queue
                .active
                .get(index)
                .expect("receiver")
                .track
                .1
                .is_empty()
        );
    }
}
