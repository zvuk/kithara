pub(super) use kithara_assets::AssetStore;
pub(super) use kithara_audio::AudioObserverSlot;
pub(super) use kithara_command::{ChannelConfig, Inbox, Port, channel};
pub(super) use kithara_platform::sync::Arc;
pub(super) use kithara_render::{
    DispatcherCommand, LaneFrame, LoadRefusal, Loaded,
    bridge::{DeckEvent, DeckMixSettings, SlotSnapshot},
    rt::DeckMixerConfig,
};
pub(super) use kithara_signal::{AudioChunkInfo, AudioSpec};
pub(super) use kithara_sync::SpeedCurve;
pub(super) use kithara_test_utils::{TestTempDir, kithara};
pub(super) use kithara_warp::{Pitch, StretchKind};
use kithara_warp::{WarpControls, WarpControlsChange};

use super::*;
use crate::CrossfadeLength::Seconds;
pub(super) use crate::{
    Player, ResourceConfig, ResourceSrc,
    mock::{self, DeckRig},
    player::factory::Track as _,
    test_pools::{TestPools, pools},
};

pub(super) const A: Slot = Slot::new(0);
pub(super) const B: Slot = Slot::new(1);

pub(super) fn retain_projection_source(track: &mut Track, rate: NonZeroU32) {
    let mark = track.mark.expect("observed fixture mark");
    let spec = AudioSpec::stereo(rate);
    let source = AudioChunkInfo {
        spec,
        timestamp: mark.position,
        end_timestamp: mark.position + spec.duration_for(1).expect("one native frame"),
        frames: 1,
        frame_offset: spec.frame_at(mark.position).expect("native source offset"),
        segment: mark.lane.segment,
        lane_frame: mark.lane.frame,
        media_origin: track.extent.media_origin,
        media_end: track.extent.duration,
        ..AudioChunkInfo::default()
    };
    track.source_basis = Some(source);
    track.observed_source = Some(source);
}

#[kithara::test]
#[case::remaining_equals_window(157.0, 162.0, 1.0, 5.0, true)]
#[case::remaining_below_window(160.0, 162.0, 1.0, 5.0, true)]
#[case::far_from_end(100.0, 162.0, 1.0, 5.0, false)]
#[case::double_speed_halves_the_session_time_left(152.0, 162.0, 2.0, 5.0, true)]
#[case::double_speed_media_tail_is_not_yet_due(150.0, 162.0, 2.0, 5.0, false)]
#[case::half_speed_media_tail_is_too_long(158.0, 162.0, 0.5, 5.0, false)]
#[case::stopped_track_never_ends(161.0, 162.0, 0.0, 5.0, false)]
#[case::zero_window_only_at_the_end(161.9, 162.0, 1.0, 0.0, false)]
#[case::zero_position_rejected(0.0, 162.0, 1.0, 5.0, false)]
#[case::zero_duration_rejected(10.0, 0.0, 1.0, 5.0, false)]
fn ends_within_cases(
    #[case] pos: f64,
    #[case] dur: f64,
    #[case] rate: f64,
    #[case] window: f32,
    #[case] expected: bool,
) {
    let mut track = track(A);
    track.extent.duration = (dur > 0.0).then(|| Duration::from_secs_f64(dur));
    track.segment.speed = rate.to_f32().expect("fixture speed fits f32");
    track.status = if rate == 0.0 {
        TrackStatus::Paused {
            at: Duration::from_secs_f64(pos),
        }
    } else {
        TrackStatus::Playing { since: frame(0) }
    };
    track.mark = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: SegmentId::FIRST,
            frame: 0,
        },
        position: Duration::from_secs_f64(pos),
    });
    retain_projection_source(&mut track, mock::SAMPLE_RATE);
    let window_end = frame(
        (f64::from(window) * f64::from(mock::SAMPLE_RATE.get()))
            .to_i64()
            .expect("fixture window fits the session timeline"),
    );
    assert_eq!(
        track
            .planned_end(mock::SAMPLE_RATE)
            .expect("timed track end")
            .is_some_and(|end| end <= window_end),
        expected
    );
}

#[derive(derive_more::Deref, derive_more::DerefMut)]
pub(super) struct Rig {
    #[deref]
    #[deref_mut]
    deck: DeckRig<TestPools>,
    sources: Vec<TestTempDir>,
    worker: std::cell::OnceCell<crate::PlayWorker<TestPools>>,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct Answer {
    pub(super) seq: Seq,
    pub(super) outcome: Outcome<DeckProtocol>,
    #[field(get, vis = "")]
    pub(super) batch: Batch<DeckProtocol>,
}

impl From<Receipt<DeckProtocol>> for Answer {
    fn from(receipt: Receipt<DeckProtocol>) -> Self {
        let seq = receipt.seq();
        let (outcome, batch) = receipt.into();
        Self {
            seq,
            outcome,
            batch,
        }
    }
}

impl Rig {
    pub(super) fn block(&mut self, at: SessionFrame, stopped_at: f64) -> Vec<Answer> {
        self.deck
            .block(at, stopped_at)
            .expect("mock deck block")
            .into_iter()
            .map(Answer::from)
            .collect()
    }

    pub(super) fn end(&mut self, slot: Slot, at: SessionFrame) -> Vec<Answer> {
        self.deck
            .end(slot, at)
            .expect("mock deck end")
            .into_iter()
            .map(Answer::from)
            .collect()
    }

    fn worker(&self) -> &crate::PlayWorker<TestPools> {
        self.worker.get_or_init(|| {
            crate::PlayWorker::new(crate::PlayWorkerConfig::builder(pools()).build())
        })
    }
}

pub(super) type Track = PlayerImpl;

pub(super) fn rig() -> Rig {
    Rig {
        deck: DeckRig::new(DeckMixerConfig::default()).expect("deck scope opens"),
        sources: Vec::new(),
        worker: std::cell::OnceCell::new(),
    }
}

pub(super) fn frame(value: i64) -> SessionFrame {
    SessionFrame::new(value)
}

pub(super) fn track(slot: Slot) -> Track {
    let mut track = PlayerImpl::new(PlayerConfig {
        item: TrackId::allocate(),
        slot: Some(slot),
        settings: TrackSettings::default(),
    })
    .expect("unity speed is a valid track speed");
    track.extent.media_origin = Some(Duration::ZERO);
    track
}

pub(super) fn seated(slot: Slot) -> Seat {
    let (mut sender, _inbox) = channel::<DeckProtocol>(ChannelConfig::builder().build());
    let seq = sender
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: Vec::new(),
            },
        )
        .expect("fixture attachment sequence");
    Seat::Attached {
        slot,
        seq,
        at: frame(0),
        releasing: false,
    }
}

fn unseated_track() -> Track {
    let mut held = track(A);
    held.seat = Seat::Unseated;
    held
}

pub(super) fn item() -> ResourceLoad {
    let worker = crate::PlayWorker::new(crate::PlayWorkerConfig::builder(pools()).build());
    let src = ResourceSrc::parse("https://example.com/song.mp3").expect("valid test source");
    let config = ResourceConfig::<TestPools>::for_src(src)
        .store(AssetStore::builder(pools()).build())
        .host_sample_rate(mock::SAMPLE_RATE)
        .build();
    crate::ResourcePrep::builder()
        .worker(worker)
        .build()
        .prepare(
            config,
            &mock::output(None).get(),
            Box::new(AudioObserverSlot::default().relay()),
        )
        .expect("prepared source load")
        .1
}

pub(super) fn lane() -> (Sender<LaneProtocol>, Inbox<LaneProtocol>) {
    channel(ChannelConfig::builder().targets(1).build())
}

pub(super) fn replace_lane_sender(lane: &mut Lane, sender: Sender<LaneProtocol>) {
    match lane {
        Lane::None => *lane = Lane::Opening(sender),
        Lane::Opening(current)
        | Lane::Registered {
            sender: current, ..
        }
        | Lane::RetiringOpen(current)
        | Lane::Retiring {
            sender: current, ..
        } => *current = sender,
    }
}

pub(super) fn answer_next(rig: &mut Rig, answer: Result<(), DeckRefusal>) -> Receipt<DeckProtocol> {
    rig.deck
        .ring
        .publish()
        .expect("the deck publication succeeds");
    rig.deck.inbox.drain();
    {
        let mut level = rig
            .deck
            .inbox
            .scope(rig.deck.scope)
            .expect("live deck scope");
        if let Some(due) = level.next_due(frame(0), 1) {
            match answer {
                Ok(()) => due.apply(()),
                Err(refusal) => due.refuse(refusal),
            }
        }
    }
    match rig.deck.ring.receipt().expect("one terminal deck receipt") {
        kithara_command::ScopedReceipt::Scope(scope, receipt) => {
            assert_eq!(scope, rig.deck.scope);
            receipt
        }
        receipt => panic!("unexpected scope receipt: {receipt:?}"),
    }
}

pub(super) fn answer_track(
    track: &mut Track,
    rig: &mut Rig,
    receipt: Receipt<DeckProtocol>,
) -> Settled {
    let seq = receipt.seq();
    let (outcome, mut batch) = receipt.into();
    rig.with_outbox(|out| {
        track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            out,
        )
    })
    .expect("live deck scope")
}

pub(super) fn prepared_track() -> (Track, Inbox<LaneProtocol>) {
    let (sender, inbox) = lane();
    let mut track = track(A);
    replace_lane_sender(&mut track.lane, sender);
    track.status = TrackStatus::Loaded;
    track.seat = seated(A);
    track.segment.ready = true;
    track.segment.origin = Some(Position::ZERO);
    (track, inbox)
}

pub(super) fn playing_prepared(position: Duration) -> (Track, Inbox<LaneProtocol>) {
    let (mut track, inbox) = prepared_track();
    arm_playing(&mut track, position);
    (track, inbox)
}

pub(super) fn arm_playing(track: &mut Track, position: Duration) {
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(playing_mark(track.segment.id, position));
}

pub(super) fn playing_mark(segment: SegmentId, position: Duration) -> SlotMark {
    SlotMark {
        position,
        session: frame(0),
        lane: LaneFrame { segment, frame: 0 },
    }
}

/// A lane receipt with zero engine latency.
pub(super) fn lane_applied(
    source_basis: Option<AudioChunkInfo>,
    ready: Option<SegmentId>,
) -> kithara_render::LaneApplied {
    kithara_render::LaneApplied {
        source_basis,
        ready,
        engine_latency: FrameCount::new(0),
    }
}

pub(super) fn in_pass<R>(
    rig: &mut Rig,
    now: SessionFrame,
    run: impl FnOnce(&mut Outbox<'_>) -> R,
) -> R {
    let deck = crate::DeckSnapshot::default();
    in_deck_pass(rig, now, &deck, run)
}

pub(super) fn in_deck_pass<R>(
    rig: &mut Rig,
    now: SessionFrame,
    deck: &crate::DeckSnapshot,
    run: impl FnOnce(&mut Outbox<'_>) -> R,
) -> R {
    let output = mock::output(None).get();
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now,
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig
        .deck
        .ring
        .scope(rig.deck.scope)
        .expect("live deck scope");
    let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
    run(&mut out)
}

pub(super) fn command_at_zero(
    track: &mut Track,
    rig: &mut Rig,
    command: TrackCommand,
) -> Option<Seq> {
    in_pass(rig, frame(0), |out| track.apply(command, out)).expect("admitted owner command")
}

#[kithara::test]
fn a_consumed_epoch_requires_the_current_slot_and_source_geometry() {
    let mut prepared = super::gain::prepared_outputs();
    let mut deck = prepared.mixer.ends.snapshot.read().clone();
    let epoch = deck.epoch.expect("mixer epoch");
    let track = &mut prepared.tracks[1];
    let current = deck.slots[1];
    let TrackStatus::Playing { since } = track.status else {
        panic!("prepared start");
    };
    let mut foreign = deck.slots[0];
    let mut higher = current.mark.expect("consumed frame");
    higher.lane.segment = higher.lane.segment.next();
    foreign.mark = Some(higher);
    let mut rig = rig();
    let mut observe = |slot| {
        deck.slots[1] = slot;
        in_deck_pass(&mut rig, deck.at, &deck, |out| track.observe(out));
        track.snapshot()
    };
    assert_eq!(observe(current).consumed_epoch, Some(epoch));
    let stale = observe(foreign);
    assert_eq!(stale.mark, None);
    assert_eq!(stale.consumed_epoch, None);
    let mut invalid = current;
    invalid.mark.as_mut().expect("current mark").lane.frame += 512;
    assert_eq!(observe(invalid).consumed_epoch, None);
    let mut stopped = current;
    stopped.state = SlotState::Stopped;
    stopped.mark.as_mut().expect("peek mark").session = since;
    let mut start = current;
    start.mark = Some(playing_mark(SegmentId::FIRST, Duration::ZERO));
    let mut unmarked = current;
    unmarked.mark = None;
    let mut unbound = current;
    unbound.binding = None;
    let mut unknown = current;
    unknown.source = None;
    for slot in [stopped, start, unmarked, unbound, unknown] {
        assert_eq!(observe(slot).consumed_epoch, None);
    }
    assert_eq!(observe(current).consumed_epoch, Some(epoch));
}

#[kithara::test]
fn a_deferred_repeat_keeps_the_consumed_segment_and_its_speed_until_eof() {
    use super::gain::{ORIGIN, PreparedOutputs, prepared_outputs};

    let PreparedOutputs {
        mut mixer,
        mut dispatcher,
        mut tracks,
        _lanes,
        ..
    } = prepared_outputs();
    let track = &mut tracks[1];
    let epoch = mixer.ends.snapshot.read().epoch.expect("mixer epoch");
    let original = track.segment.id;
    track.segment.speed = 1.25;
    let at = LaneFrame {
        segment: original,
        frame: 32,
    };
    let speed = track
        .send_lane(
            LaneCommand::SetSpeed(SpeedCurve::Constant(0.75)),
            When::At(at),
        )
        .expect("tail speed");
    assert_eq!(track.lane_commands.applied(speed, at).count(), 1);
    with_mixer(&mut mixer, &mut dispatcher, frame(ORIGIN + 2), |out| {
        track.apply(TrackCommand::PlayAfter { track: B }, out)
    })
    .expect("repeat")
    .expect("deferred adoption");
    assert_ne!(track.segment.id, original);
    let armed = track.snapshot();
    assert_eq!(armed.segment, original);
    assert_eq!(armed.consumed_epoch, Some(epoch));
    assert_eq!(armed.speed, 1.25);

    mixer
        .block_frames(frame(ORIGIN + 2), [&mut [0.0; 64], &mut [0.0; 64]])
        .expect("original tail");
    with_mixer(&mut mixer, &mut dispatcher, frame(ORIGIN + 66), |out| {
        track.tick(frame(ORIGIN + 66), out);
    });
    let tail = track.snapshot();
    assert_eq!(tail.segment, original);
    assert_eq!(tail.consumed_epoch, Some(epoch));
    assert_eq!(tail.speed, 0.75);
    assert!(tail.mark.expect("tail").lane.frame > armed.mark.expect("start").lane.frame);
    assert!(tail.position > armed.position);
}

#[kithara::test]
fn an_idle_player_does_not_require_a_pool_schema() {
    let config = PlayerConfig::builder()
        .item(TrackId::allocate())
        .settings(TrackSettings::default())
        .build();
    let player = PlayerImpl::new(config).expect("valid idle player");
    assert_eq!(player.snapshot().status, TrackStatus::Idle);
    assert_eq!(player.snapshot().sync, None);
}

#[kithara::test]
#[case::applied(true)]
#[case::rejected(false)]
fn a_repeated_receipt_is_a_duplicate_and_changes_nothing(#[case] applied: bool) {
    let mut rig = rig();
    let (mut track, _inbox) = prepared_track();
    let seq = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("scheduled start");
    let receipt = answer_next(
        &mut rig,
        if applied {
            Ok(())
        } else {
            Err(DeckRefusal::Outdated { slot: A })
        },
    );
    let (outcome, mut batch) = receipt.into();
    rig.with_outbox(|out| {
        track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            out,
        )
    })
    .expect("live scope");
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Pause {
            at: When::At(frame(0)),
        },
    );
    let before = track.snapshot();
    let pending = track.playback_commands.len();

    let replay = rig
        .with_outbox(|out| {
            track.settle(
                TrackReceipt::Deck {
                    seq,
                    outcome: &outcome,
                    batch: &mut batch,
                },
                out,
            )
        })
        .expect("live scope");

    assert!(matches!(replay, Settled::Pending));
    assert_eq!(track.snapshot().status, before.status);
    assert_eq!(track.snapshot().speed, before.speed);
    assert_eq!(track.snapshot().position, before.position);
    assert_eq!(track.playback_commands.len(), pending);
    assert_eq!(pending, 1);
}

#[kithara::test]
fn a_receipt_skipping_a_phase_is_refused() {
    let mut rig = rig();
    let (mut track, _inbox) = prepared_track();
    track.segment.ready = false;
    assert_eq!(
        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Play {
                at: When::At(frame(0))
            }
        ),
        None
    );
    let pending = track.play;
    rig.with_outbox(|out| {
        out.deck(
            When::Next,
            vec![DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            }],
        )
    })
    .expect("live scope")
    .expect("foreign batch admitted");
    let receipt = answer_next(&mut rig, Ok(()));

    assert!(matches!(
        answer_track(&mut track, &mut rig, receipt),
        Settled::Pending
    ));
    assert_eq!(track.status, TrackStatus::Loaded);
    assert_eq!(track.play, pending);
    assert_eq!(pending, Some(When::At(frame(0))));
    assert!(track.playback_commands.is_empty());
}

#[kithara::test]
fn entering_arms_the_member_that_reached_presentation() {
    let mut rig = rig();
    let (mut track, _inbox) = prepared_track();
    assert_eq!(track.status, TrackStatus::Loaded, "Ready alone is silent");
    let seq = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("scheduled start");
    assert_eq!(
        track.status,
        TrackStatus::Loaded,
        "sending Start cannot promote Playing"
    );
    let receipt = answer_next(&mut rig, Ok(()));
    assert_eq!(receipt.seq(), seq);
    assert!(
        matches!(answer_track(&mut track, &mut rig, receipt), Settled::Applied { seq: answered, at } if answered == seq && at == frame(0))
    );
    let TrackStatus::Playing { since } = track.status else {
        panic!("matching Applied starts the track")
    };
    assert!(i64::from(since).abs() < 1);
    assert_eq!(track.play, None);
    assert!(track.playback_commands.is_empty());
}

#[kithara::test]
#[kithara::hang_watchdog(ctx = String)]
async fn a_rejected_launch_leaves_the_member_silent() {
    let _io = kithara_platform::flash::real_io();
    let mut rig = rig();
    let (mut track, _inbox) = prepared_track();
    let pools = pools();
    let dir = TestTempDir::new();
    let path = dir.path().join("rejected.wav");
    std::fs::write(
        &path,
        kithara_test_fixtures::assets::fixed_constant_wav_cd_half_4096().bytes(),
    )
    .expect("audible source fixture");
    let worker = rig.worker().clone();
    let prep = crate::ResourcePrep::builder()
        .worker(worker.clone())
        .build();
    let (_, load) = prep
        .prepare(
            ResourceConfig::<TestPools>::for_src(ResourceSrc::Path(path))
                .store(
                    AssetStore::builder(pools.clone())
                        .backend(kithara_assets::StorageBackend::Memory)
                        .build(),
                )
                .build(),
            &mock::output(None).get(),
            Box::new(AudioObserverSlot::default().relay()),
        )
        .expect("prepared source");
    hang_tick!("rejected launch: opening audible fixture".to_owned());
    let opened = rig
        .deck
        .load_fixture(&worker, load, Position::ZERO)
        .await
        .expect("dispatcher prepares the audible source")
        .opened;
    hang_reset!();
    let shape = kithara_render::rt::StreamShape::new(
        NonZeroU32::new(128).expect("block frames"),
        mock::SAMPLE_RATE,
    );
    let mut mixer =
        mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools).expect("offline mixer");
    mixer
        .send(
            When::Next,
            DeckPart::Attach {
                item_id: TrackId::allocate(),
                slot: A,
                pcm: opened.pcm,
                segment: SegmentId::FIRST,
            },
        )
        .expect("attach audible lane");
    let mut pcm = [[0.0; 128]; 2];
    let [left, right] = &mut pcm;
    mixer
        .block(frame(0), [left, right])
        .expect("loaded host block");
    assert!(mixer.ring.receipt().is_some());
    let output = mock::output(Some(shape)).get();
    let snapshot = crate::DeckSnapshot::default();
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(128),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &snapshot,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let seq = {
        let mut scope = mixer.ring.scope(mixer.scope).expect("live scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        let seq = track
            .apply(
                TrackCommand::Play {
                    at: When::At(frame(256)),
                },
                &mut out,
            )
            .expect("scheduled start")
            .expect("start sequence");
        out.deck(
            When::At(frame(192)),
            vec![DeckPart::Stop {
                slot: A,
                fade: Fade::Declick,
            }],
        )
        .expect("intervening slot operation");
        seq
    };
    let [left, right] = &mut pcm;
    mixer
        .block(frame(128), [left, right])
        .expect("slot basis changes before launch");
    assert!(pcm.iter().flatten().all(|sample| *sample == 0.0));
    let [left, right] = &mut pcm;
    mixer
        .block(frame(256), [left, right])
        .expect("rejected launch host block");
    let _ = mixer.ring.receipt().expect("stop applied");
    let kithara_command::ScopedReceipt::Scope(_, receipt) =
        mixer.ring.receipt().expect("start rejected")
    else {
        panic!("deck reply");
    };
    assert_eq!(receipt.seq(), seq);
    let (outcome, mut batch) = receipt.into();
    assert!(matches!(outcome, Outcome::Rejected(Rejection::Stale)));
    let settled = {
        let mut scope = mixer.ring.scope(mixer.scope).expect("live scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher);
        track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            &mut out,
        )
    };
    assert!(matches!(settled, Settled::Rejected { seq: answered, .. } if answered == seq));
    assert_eq!(track.status, TrackStatus::Loaded);
    assert_eq!(track.play, None);
    assert!(track.playback_commands.is_empty());
    assert_eq!(rig.deck.mixer.held(A), None);
    assert!(pcm.iter().flatten().all(|sample| *sample == 0.0));
    assert_eq!(
        mixer.ends.snapshot.read().slots[0].state,
        SlotState::Stopped
    );
    mixer
        .send(
            When::Next,
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
        )
        .expect("valid launch");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(384), [left, right])
        .expect("audible control block");
    assert!(pcm.iter().flatten().any(|sample| *sample != 0.0));
}

#[kithara::test]
async fn an_installed_lane_the_owner_refuses_is_dropped_and_reported_cancelled() {
    let mut rig = rig();
    let mut track = track(A);
    let load = load(&mut track, &mut rig, Position::ZERO);
    let opened = opened_fixture(&mut rig, "track").await;
    let lane = opened.lane;
    let receipt = rig.open(Ok(opened)).expect("one opened source");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live scope");
    let receipt = answer_next(&mut rig, Err(DeckRefusal::Outdated { slot: A }));
    let seq = receipt.seq();
    let (outcome, mut batch) = receipt.into();

    assert!(
        matches!(rig.with_outbox(|out| track.settle(TrackReceipt::Deck {
        seq, outcome: &outcome, batch: &mut batch,
    }, out)).expect("live scope"), Settled::Rejected { seq: answered, .. } if answered == load)
    );
    assert_eq!(track.status(), TrackStatus::Released);
    assert!(track.loading.is_none());
    assert!(track.seat.attaching().is_none());
    assert!(track.play.is_none());
    assert!(!track.segment.ready);
    assert!(
        batch.commands.is_empty(),
        "the refused consumer is returned to its owner"
    );
    rig.deck.opens.drain();
    let due = rig.deck.opens.next_due((), 1).expect("one lane release");
    assert!(
        matches!(due.commands(), [DispatcherCommand::Release(released)]
        if *released == lane)
    );
    due.apply(Dispatched::Released);
    assert!(rig.deck.opens.next_due((), 1).is_none());
    let receipt = rig
        .deck
        .dispatcher
        .receipts()
        .next()
        .expect("release answer");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live scope");
    assert!(track.lane.sender().is_none());
    assert!(track.lane.resident().is_none());
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("live scope");
    assert!(matches!(
        rig.with_outbox(|out| track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &Outcome::Applied {
                    at: frame(0),
                    data: ()
                },
                batch: &mut batch,
            },
            out
        ))
        .expect("live scope"),
        Settled::Pending
    ));
    assert_eq!(track.status(), TrackStatus::Released);
    rig.deck.ring.publish().expect("publish empty scope");
    rig.deck.inbox.drain();
    let mut scope = rig.deck.inbox.scope(rig.deck.scope).expect("live scope");
    assert!(scope.next_due(frame(0), 1).is_none());
}

#[kithara::test]
#[case::slot(0)]
#[case::sequence(1)]
#[case::basis(2)]
#[case::segment(3)]
#[case::load(4)]
async fn installed_free_receipt_is_consumed_once(#[case] foreign: u8) {
    let mut rig = rig();
    let (mut track, _inbox) = prepared_track();
    let seq = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("scheduled start");
    let receipt = answer_next(&mut rig, Ok(()));
    let (outcome, mut batch) = receipt.into();
    let other_seq = rig
        .with_outbox(|out| {
            out.deck(
                When::Next,
                vec![DeckPart::Start {
                    slot: B,
                    fade: Fade::Declick,
                }],
            )
        })
        .expect("live scope")
        .expect("foreign operation admitted")
        .expect("foreign sequence");
    let original_basis = batch.basis.clone();
    let original_segment = track.segment;
    let foreign_seq = if matches!(foreign, 1 | 4) {
        other_seq
    } else {
        seq
    };
    match foreign {
        0 => batch.basis = vec![(B, None)],
        2 => batch.basis = vec![(A, Some(other_seq))],
        3 => {
            track.select_segment(Segment::issued(
                track.segment.id.next(),
                track.segment.origin,
                track.segment.speed,
            ));
        }
        _ => {}
    }
    let before = track.snapshot();

    if foreign == 3 {
        assert!(matches!(rig.with_outbox(|out| track.settle(
            TrackReceipt::Deck { seq, outcome: &outcome, batch: &mut batch }, out
        )).expect("live scope"), Settled::Applied { seq: answered, .. } if answered == seq));
        assert!(matches!(track.status(), TrackStatus::Playing { since } if since == frame(0)));
        assert!(track.playback_commands.is_empty());
        assert!(matches!(
            rig.with_outbox(|out| track.settle(
                TrackReceipt::Deck {
                    seq,
                    outcome: &outcome,
                    batch: &mut batch
                },
                out
            ))
            .expect("live scope"),
            Settled::Pending
        ));
        return;
    }

    if foreign == 4 {
        let mut first = self::track(B);
        let _ = load(&mut first, &mut rig, Position::ZERO);
        let mut other = self::track(B);
        let foreign_load = load(&mut other, &mut rig, Position::ZERO);
        assert_ne!(foreign_load, seq);
        let _ = rig
            .open(Err(LoadRefusal::Cancelled))
            .expect("first dispatcher reply");
        let opened = opened_fixture(&mut rig, "foreign").await;
        let receipt = rig
            .open(Ok(opened))
            .expect("independent foreign load reply");
        assert_eq!(receipt.seq(), foreign_load);
        assert!(matches!(
            rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
                .expect("live scope"),
            Settled::Pending
        ));
    }

    assert!(matches!(
        rig.with_outbox(|out| track.settle(
            TrackReceipt::Deck {
                seq: foreign_seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            out
        ))
        .expect("live scope"),
        Settled::Pending
    ));
    assert_eq!(track.snapshot().status, before.status);
    assert_eq!(track.snapshot().position, before.position);
    assert_eq!(track.snapshot().speed, before.speed);
    assert_eq!(track.playback_commands.len(), 1);
    batch.basis = original_basis;
    track.select_segment(original_segment);
    assert!(
        matches!(rig.with_outbox(|out| track.settle(TrackReceipt::Deck {
        seq, outcome: &outcome, batch: &mut batch,
    }, out)).expect("live scope"), Settled::Applied { seq: answered, .. } if answered == seq)
    );
    assert!(track.playback_commands.is_empty());
    assert!(matches!(
        rig.with_outbox(|out| track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            out
        ))
        .expect("live scope"),
        Settled::Pending
    ));
}

#[kithara::test]
fn pause_from_idle_is_noop() {
    let mut rig = rig();
    let mut track = track(A);
    assert_eq!(track.status(), TrackStatus::Idle);

    assert_eq!(
        command_at_zero(&mut track, &mut rig, TrackCommand::Pause { at: When::Next }),
        None
    );

    assert_eq!(
        track.status(),
        TrackStatus::Idle,
        "pause from Idle must not leak a phase transition"
    );
    assert_eq!(track.snapshot().position, Position::ZERO);
    assert!(matches!(
        track.planned(frame(0), mock::SAMPLE_RATE),
        Err(PlayError::Untimed)
    ));
    assert!(track.play.is_none());
    assert!(track.playback_commands.is_empty());
    assert!(rig.block(frame(0), 0.0).is_empty());
    assert_eq!(rig.deck.mixer.held(A), None);
}

#[kithara::test]
#[case::loaded(TrackStatus::Loaded)]
#[case::paused(TrackStatus::Paused { at: Position::ZERO })]
#[case::ended(TrackStatus::Ended { at: frame(128) })]
async fn a_next_pause_of_an_attached_track_settles_only_its_native_stop(
    #[case] initial: TrackStatus,
) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "next-pause").await;
    match initial {
        TrackStatus::Loaded => {}
        TrackStatus::Paused { .. } => {
            command_at_zero(
                &mut track,
                &mut rig,
                TrackCommand::Pause {
                    at: When::At(frame(0)),
                },
            )
            .expect("initial native Stop");
            let mut stopped = rig.block(frame(0), 0.0);
            settle(&mut track, &mut rig, &mut stopped);
        }
        TrackStatus::Ended { at } => {
            command_at_zero(
                &mut track,
                &mut rig,
                TrackCommand::Play {
                    at: When::At(frame(0)),
                },
            )
            .expect("initial native Start");
            let mut started = rig.block(frame(0), 0.0);
            settle(&mut track, &mut rig, &mut started);
            rig.with_outbox(|out| {
                track.settle(TrackReceipt::Event(DeckEvent::Ended { slot: A, at }), out)
            })
            .expect("live deck scope");
        }
        _ => panic!("the fixture starts loaded, paused, or ended"),
    }
    assert_eq!(track.snapshot().status, initial);
    assert!(track.attached());
    assert!(track.playback_commands.is_empty());
    let position = track.snapshot().position;
    let resume = track.resume;
    let seq = in_pass(&mut rig, frame(128), |out| {
        track.apply(TrackCommand::Pause { at: When::Next }, out)
    })
    .expect("native Stop admitted")
    .expect("an attached pause submits a Stop sequence");
    assert_eq!(track.snapshot().status, initial);
    assert_eq!(track.snapshot().position, position);
    assert_eq!(track.resume, resume);
    assert!(matches!(
        track.playback_commands.as_slice(),
        [PlaybackOperation { seq: Some(sent), action: Some(PlaybackAction::Stop), .. }]
            if *sent == seq
    ));

    let stopped_mark = SlotMark {
        session: frame(128),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 3 * u64::from(mock::SAMPLE_RATE.get()),
        },
        position: Position::from_secs(3),
    };
    let mut stopped = rig.block(frame(128), 3.0);
    assert!(matches!(
        stopped.as_slice(),
        [answer] if answer.seq == seq
            && matches!(answer.outcome, Outcome::Applied { at, .. } if at == frame(128))
            && matches!(answer.batch.commands.as_slice(),
                [DeckPart::Returned(Returned::Stopped { slot, resume: Some(mark) })]
                    if *slot == A && *mark == stopped_mark)
    ));
    assert_eq!(track.snapshot().status, initial);
    assert_eq!(track.resume, resume);

    let settled = settle(&mut track, &mut rig, &mut stopped);
    assert!(matches!(
        settled.as_slice(),
        [Settled::Applied { seq: answered, at }] if *answered == seq && *at == frame(128)
    ));
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Paused {
            at: stopped_mark.position
        }
    );
    assert_eq!(track.snapshot().position, stopped_mark.position);
    assert_eq!(track.resume, Some(stopped_mark));
    assert!(track.playback_commands.is_empty());
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
}

#[kithara::test]
#[case::loaded_at_entry(0, false, 0)]
#[case::loaded_at_entry_primed(0, false, 1_024)]
#[case::paused_at_entry(0, true, 0)]
#[case::paused_at_entry_primed(0, true, 1_024)]
#[case::loaded_after_progress(1, false, 0)]
#[case::loaded_after_progress_primed(1, false, 1_024)]
#[case::paused_after_progress(1, true, 0)]
#[case::paused_after_progress_primed(1, true, 1_024)]
async fn a_zero_frame_observation_retains_the_exact_commanded_cue(
    #[case] consumed: u64,
    #[case] paused: bool,
    #[case] origin_frames: u64,
) {
    let mut rig = rig();
    let (mut track, _inbox) = loaded(&mut rig, A, "exact cue observation").await;
    let cue = Duration::from_nanos(43_636_354_167);
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("sample rate"));
    let origin = spec.duration_for(origin_frames).expect("media origin");
    let raw = origin + cue + spec.duration_for(consumed).expect("consumed frame time");
    track.position = cue;
    track.status = if paused {
        TrackStatus::Paused { at: cue }
    } else {
        TrackStatus::Loaded
    };
    let source = AudioChunkInfo {
        segment: track.segment.id,
        spec,
        media_origin: Some(origin),
        ..AudioChunkInfo::default()
    };
    let mark = SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: consumed,
        },
        position: raw,
    };
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            source: Some(source),
            mark: Some(mark),
            position: raw.as_secs_f64(),
            ..SlotSnapshot::default()
        }],
        ..crate::DeckSnapshot::default()
    };
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    for _ in 0..2 {
        let mut scope = rig.deck.ring.scope(rig.deck.scope).expect("live scope");
        let out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        track.observe(&out);
    }
    let expected = if consumed == 0 {
        cue
    } else {
        spec.elapsed_since(origin, raw)
    };
    assert_eq!(track.position, expected);
    assert_eq!(track.mark, Some(mark));
    assert_eq!(track.observed_source, Some(source));
}

#[kithara::test]
#[case::before_progress(0, 0)]
#[case::before_progress_primed(0, 1_024)]
#[case::after_progress(1, 0)]
#[case::after_progress_primed(1, 1_024)]
async fn a_zero_frame_stop_retains_the_exact_commanded_cue(
    #[case] consumed: u64,
    #[case] origin_frames: u64,
) {
    let mut rig = rig();
    let (mut track, _inbox) = loaded(&mut rig, A, "exact cue stop").await;
    command_at_zero(&mut track, &mut rig, TrackCommand::Pause { at: When::Next })
        .expect("native Stop");
    let cue = Duration::from_nanos(43_636_354_167);
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("sample rate"));
    let origin = spec.duration_for(origin_frames).expect("media origin");
    let raw = origin + cue + spec.duration_for(consumed).expect("consumed frame time");
    track.position = cue;
    track.extent.media_origin = Some(origin);
    track.observed_source = Some(AudioChunkInfo {
        spec,
        ..AudioChunkInfo::default()
    });
    let mark = SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: consumed,
        },
        position: raw,
    };
    rig.deck.ring.publish().expect("publish Stop");
    rig.deck.inbox.drain();
    {
        let mut scope = rig.deck.inbox.scope(rig.deck.scope).expect("live scope");
        let mut due = scope.next_due(frame(0), 1).expect("admitted Stop");
        *due.commands_mut() = vec![DeckPart::Returned(Returned::Stopped {
            slot: A,
            resume: Some(mark),
        })];
        due.apply(());
    }
    let kithara_command::ScopedReceipt::Scope(_, receipt) =
        rig.deck.ring.receipt().expect("Stop receipt")
    else {
        panic!("scoped Stop")
    };
    answer_track(&mut track, &mut rig, receipt);
    let expected = if consumed == 0 {
        cue
    } else {
        spec.elapsed_since(origin, raw)
    };
    assert_eq!(track.position, expected);
    assert_eq!(track.status, TrackStatus::Paused { at: expected });
    assert_eq!(track.resume, Some(mark));
}

#[kithara::test]
#[case::mapped(true)]
#[case::without_mark(false)]
async fn processor_set_paused_updates_playback(#[case] mapped: bool) {
    let mut rig = rig();
    let (mut track, _inbox) = loaded(&mut rig, A, "pause observation").await;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    );
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut started);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) }
    );
    assert!(matches!(
        track.snapshot().status,
        TrackStatus::Playing { .. }
    ));

    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Pause {
            at: When::At(frame(0)),
        },
    );
    let mut previous = rig.block(frame(0), 1.0);
    settle(&mut track, &mut rig, &mut previous);
    let previous_mark = SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: u64::from(mock::SAMPLE_RATE.get()),
        },
        position: Position::from_secs(1),
    };
    assert_eq!(track.resume, Some(previous_mark));
    assert_eq!(track.snapshot().position, previous_mark.position);

    let observed = Position::from_secs(3);
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            source: Some(AudioChunkInfo {
                segment: track.segment.id,
                media_origin: Some(Duration::ZERO),
                ..AudioChunkInfo::default()
            }),
            position: observed.as_secs_f64(),
            mark: Some(SlotMark {
                session: frame(0),
                lane: LaneFrame {
                    segment: track.segment.id,
                    frame: 3 * u64::from(mock::SAMPLE_RATE.get()),
                },
                position: observed,
            }),
            ..SlotSnapshot::default()
        }],
        ..crate::DeckSnapshot::default()
    };
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    {
        let mut scope = rig.deck.ring.scope(rig.deck.scope).expect("live scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        track
            .apply(
                TrackCommand::Pause {
                    at: When::At(frame(0)),
                },
                &mut out,
            )
            .expect("scheduled pause")
            .expect("one Stop sequence");
    }
    assert_eq!(
        track.snapshot().position,
        observed,
        "Pause observes the owning deck snapshot"
    );
    assert_eq!(
        track.resume,
        Some(previous_mark),
        "a new Stop has not answered yet"
    );

    let stopped_mark = SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 5 * u64::from(mock::SAMPLE_RATE.get()),
        },
        position: Position::from_secs(5),
    };
    rig.deck.ring.publish().expect("publish Stop");
    rig.deck.inbox.drain();
    {
        let mut scope = rig.deck.inbox.scope(rig.deck.scope).expect("live scope");
        let mut due = scope.next_due(frame(0), 1).expect("admitted Stop");
        *due.commands_mut() = vec![DeckPart::Returned(Returned::Stopped {
            slot: A,
            resume: mapped.then_some(stopped_mark),
        })];
        due.apply(());
    }
    let kithara_command::ScopedReceipt::Scope(_, receipt) =
        rig.deck.ring.receipt().expect("Stop receipt")
    else {
        panic!("scoped Stop")
    };
    answer_track(&mut track, &mut rig, receipt);
    let position = if mapped {
        stopped_mark.position
    } else {
        observed
    };
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Paused { at: position }
    );
    assert_eq!(track.snapshot().position, position);
    assert!(!matches!(
        track.snapshot().status,
        TrackStatus::Playing { .. }
    ));
    assert_eq!(track.resume, mapped.then_some(stopped_mark));
}

#[kithara::test]
async fn player_phase_kind_exhaustive() {
    use kithara_audio::TrackFailureKind;

    let mut rig = rig();
    let mut track = track(A);
    assert_eq!(track.snapshot().status, TrackStatus::Idle);
    load(&mut track, &mut rig, Position::ZERO);
    assert_eq!(track.snapshot().status, TrackStatus::Loading);
    let opened = opened_fixture(&mut rig, "track").await;
    let receipt = rig.open(Ok(opened)).expect("one opened source");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live scope");
    let (sender, mut inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(track.snapshot().status, TrackStatus::Loaded);
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    );
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) }
    );
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Pause {
            at: When::At(frame(0)),
        },
    );
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Paused { at: Position::ZERO }
    );
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    );
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) }
    );
    let fault = PlaybackFault::Source(TrackFailureKind::SourceCancelled);
    for (event, expected) in [
        (
            DeckEvent::Faded {
                slot: A,
                at: frame(0),
            },
            TrackStatus::Faded { at: frame(0) },
        ),
        (
            DeckEvent::Ended {
                slot: A,
                at: frame(0),
            },
            TrackStatus::Ended { at: frame(0) },
        ),
        (
            DeckEvent::Failed {
                slot: A,
                at: frame(0),
                fault,
            },
            TrackStatus::Failed {
                at: frame(0),
                fault,
            },
        ),
    ] {
        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Play {
                at: When::At(frame(0)),
            },
        );
        inbox.drain();
        while let Some(due) = inbox.next_due(
            LaneFrame {
                segment: track.segment.id,
                frame: 0,
            },
            1,
        ) {
            due.apply(lane_applied(None, Some(track.segment.id)));
        }
        let mut receipts = rig.block(frame(0), 0.0);
        settle(&mut track, &mut rig, &mut receipts);
        in_pass(&mut rig, frame(0), |out| track.tick(frame(0), out));
        let mut receipts = rig.block(frame(0), 0.0);
        settle(&mut track, &mut rig, &mut receipts);
        assert_eq!(track.status(), TrackStatus::Playing { since: frame(0) });
        rig.with_outbox(|out| track.settle(TrackReceipt::Event(event), out))
            .expect("live scope");
        assert_eq!(track.snapshot().status, expected);
    }
    command_at_zero(&mut track, &mut rig, TrackCommand::Release);
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(track.snapshot().status, TrackStatus::Released);
}

#[kithara::test]
#[case::silent(0)]
#[case::absent_mark(1)]
#[case::foreign_segment(2)]
fn a_relocation_is_refused_off_the_applied_lane(#[case] invalid: u8) {
    let mut rig = rig();
    let (mut track, mut inbox) = prepared_track();
    track.status = if invalid == 0 {
        TrackStatus::Loaded
    } else {
        TrackStatus::Playing { since: frame(0) }
    };
    track.mark = (invalid != 1).then_some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: if invalid == 2 {
                SegmentId::FIRST.next()
            } else {
                SegmentId::FIRST
            },
            frame: 0,
        },
        position: Position::ZERO,
    });
    let before = track.snapshot();
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot::default();
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let refused = {
        let mut scope = rig
            .deck
            .ring
            .scope(rig.deck.scope)
            .expect("live deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        track.apply(
            TrackCommand::Jump {
                to: Position::from_secs(1),
                at: frame(96_000),
            },
            &mut out,
        )
    };

    assert!(matches!(refused, Err(PlayError::Untimed)));
    assert!(lane_commands(&mut inbox).is_empty());
    assert_eq!(track.snapshot().position, before.position);
    assert_eq!(track.snapshot().speed, before.speed);
    assert_eq!(track.snapshot().status, before.status);
    assert_eq!(track.snapshot().mark, before.mark);
    assert!(track.lane_commands.operations().is_empty());
    assert!(track.playback_commands.is_empty());
}

#[kithara::test]
fn an_audible_member_under_a_map_the_group_never_applied_is_refused() {
    let mut rig = rig();
    let (mut track, mut inbox) = prepared_track();
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: SegmentId::FIRST.next(),
            frame: 0,
        },
        position: Position::from_secs(1),
    });
    let before = track.snapshot();
    let rate = NonZeroU32::new(48_000).expect("sample rate");

    assert!(matches!(
        track.planned(frame(96_000), rate),
        Err(PlayError::Untimed)
    ));
    assert_eq!(track.snapshot().position, before.position);
    assert_eq!(track.snapshot().speed, before.speed);
    assert_eq!(track.projected(), TrackSettings::default());
    assert_eq!(track.snapshot().mark, before.mark);
    assert_eq!(track.snapshot().status, before.status);
    assert!(lane_commands(&mut inbox).is_empty());
    assert!(track.lane_commands.operations().is_empty());
    assert!(track.playback_commands.is_empty());
    rig.deck.ring.publish().expect("publish empty scope");
    rig.deck.inbox.drain();
    let mut scope = rig.deck.inbox.scope(rig.deck.scope).expect("live scope");
    assert!(scope.next_due(frame(0), 1).is_none());
}

#[kithara::test]
fn worker_handoff_geometry_derives_source_output_and_beat_together() {
    let (mut track, mut inbox) = prepared_track();
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: SegmentId::FIRST,
            frame: 0,
        },
        position: Position::ZERO,
    });
    let rate = NonZeroU32::new(48_000).expect("sample rate");
    let mut geometry = Vec::new();
    for (at, source, beat) in [(96_000, 96_000, 4.0), (120_000, 120_000, 5.0)] {
        let (position, speed) = track
            .planned(frame(at), rate)
            .expect("current applied mark");
        let lane = track
            .mark
            .expect("applied mark")
            .lane_at(frame(at))
            .expect("same segment");
        assert_eq!(
            position,
            Position::from_secs_f64(f64::from(source) / 48_000.0)
        );
        assert_eq!(speed, 1.0);
        assert_eq!(
            lane.frame,
            u64::try_from(at).expect("forward session frame")
        );
        assert_eq!(
            track.mark.expect("applied mark").session_at(lane),
            Some(frame(at))
        );
        assert_eq!(position.as_secs_f64() * 2.0, beat);
        geometry.push((position, frame(at), beat));
    }
    assert_ne!(
        geometry[0], geometry[1],
        "a later boundary cannot reuse an earlier projection"
    );
    assert_eq!(track.snapshot().position, Position::ZERO);
    assert!(lane_commands(&mut inbox).is_empty());
    assert!(track.lane_commands.operations().is_empty());
    assert!(track.playback_commands.is_empty());
}

#[kithara::test]
#[case::closed_dispatcher(1)]
#[case::unready_geometry(2)]
fn a_staged_preparation_needs_an_owner_and_a_stageable_load(#[case] refusal: u8) {
    let mut rig = rig();
    let mut track = track(A);
    let worker = crate::PlayWorker::new(crate::PlayWorkerConfig::builder(pools()).build());
    let config: ResourceConfig<TestPools> = ResourceConfig::for_src(
        ResourceSrc::parse("https://example.com/song.mp3").expect("original source"),
    )
    .store(AssetStore::builder(pools()).build())
    .host_sample_rate(mock::SAMPLE_RATE)
    .audio_buffer_chunks(if refusal == 2 {
        std::num::NonZeroUsize::MAX
    } else {
        std::num::NonZeroUsize::new(3).expect("ring depth")
    })
    .build();
    let load = crate::ResourcePrep::builder()
        .worker(worker)
        .build()
        .prepare(
            config,
            &mock::output(None).get(),
            Box::new(AudioObserverSlot::default().relay()),
        )
        .expect("prepared source load")
        .1;
    if refusal == 1 {
        let (_, replacement) = channel(ChannelConfig::builder().build());
        drop(std::mem::replace(&mut rig.deck.opens, replacement));
    }
    let before = track.snapshot();
    let refused = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Load {
                    item: load,
                    position: Position::ZERO,
                },
                out,
            )
        })
        .expect("live deck scope");

    assert!(refused.is_err());
    assert_eq!(track.snapshot().status, before.status);
    assert_eq!(track.snapshot().position, before.position);
    assert_eq!(track.snapshot().speed, before.speed);
    assert_eq!(track.snapshot().mark, before.mark);
    assert!(track.loading.is_none());
    assert!(track.lane.sender().is_none());
    rig.deck.opens.drain();
    assert!(rig.deck.opens.next_due((), 1).is_none());
    rig.deck.ring.publish().expect("publish empty scope");
    rig.deck.inbox.drain();
    let mut scope = rig.deck.inbox.scope(rig.deck.scope).expect("live scope");
    assert!(scope.next_due(frame(0), 1).is_none());
}

#[kithara::test]
#[case::restart(0)]
#[case::offset(20_000)]
async fn play_after_an_ended_seek_preserves_its_segment_and_receipt(#[case] offset_ms: u64) {
    let mut rig = rig();
    let (mut track, mut inbox) = loaded(&mut rig, A, "ended-seek-play").await;
    command_at_zero(&mut track, &mut rig, TrackCommand::Play { at: When::Next })
        .expect("initial Start");
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut started);
    rig.mixer
        .report(DeckEvent::Ended {
            slot: A,
            at: frame(1_024),
        })
        .expect("natural EOF event");
    let event = rig.events.drain().next().expect("Ended event");
    rig.with_outbox(|out| track.settle(TrackReceipt::Event(event), out))
        .expect("live scope");
    assert_eq!(track.status(), TrackStatus::Ended { at: frame(1_024) });

    let to = Position::from_millis(offset_ms);
    let seek = in_pass(&mut rig, frame(1_024), |out| {
        track.apply(TrackCommand::Seek { to }, out)
    })
    .expect("ended Seek admitted")
    .expect("Seek adoption receipt");
    let segment = track.segment.id;
    assert_eq!(
        in_pass(&mut rig, frame(1_024), |out| {
            track.apply(TrackCommand::Play { at: When::Next }, out)
        })
        .expect("Play waits for the requested segment"),
        None
    );
    assert_eq!(
        track.segment.id, segment,
        "Play preserves the explicit Seek"
    );

    inbox.drain();
    let lane_at = LaneFrame { segment, frame: 0 };
    let due = inbox.next_due(lane_at, 1).expect("one Seek segment");
    assert!(matches!(due.commands(),
        [LaneCommand::Segment { id, from, .. }] if *id == segment && *from == to
    ));
    due.apply(lane_applied(None, Some(segment)));
    assert!(inbox.next_due(lane_at, 1).is_none());
    in_pass(&mut rig, frame(1_024), |out| track.tick(frame(1_024), out));
    assert_eq!(
        track.segment.id, segment,
        "lane readiness preserves the Seek"
    );
    let mut receipts = rig.block(frame(1_024), to.as_secs_f64());
    let settled = settle(&mut track, &mut rig, &mut receipts);
    assert!(
        settled
            .iter()
            .any(|settled| { matches!(settled, Settled::Applied { seq, .. } if *seq == seek) })
    );
    in_pass(&mut rig, frame(1_088), |out| track.tick(frame(1_088), out));
    let mut started = rig.block(frame(1_088), to.as_secs_f64());
    settle(&mut track, &mut rig, &mut started);
    assert_eq!(
        track.status(),
        TrackStatus::Playing {
            since: frame(1_088)
        }
    );
    assert_eq!(track.segment.id, segment);
    assert_eq!(track.snapshot().position, to);

    let advanced = to + Duration::from_millis(250);
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            state: SlotState::Playing,
            position: advanced.as_secs_f64(),
            mark: Some(SlotMark {
                session: frame(12_113),
                lane: LaneFrame {
                    segment,
                    frame: 11_025,
                },
                position: advanced,
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixture = &mut *rig;
    let mut scope = fixture.ring.scope(fixture.scope).expect("live scope");
    let planned_tempo = mock::planned_tempo();
    let out = Outbox::new(&mut scope, &mut fixture.dispatcher).in_pass(crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(12_113),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &planned_tempo,
    });
    track.observe(&out);
    assert_eq!(track.snapshot().position, advanced);
}

#[kithara::test]
fn playback_shared_seek_epoch_increments() {
    let worker = crate::PlayWorker::new(crate::PlayWorkerConfig::builder(pools()).build());
    let mut rig = rig();
    let mut track = track(A);
    let config: ResourceConfig<TestPools> = ResourceConfig::for_src(
        ResourceSrc::parse("https://example.com/song.mp3").expect("original source"),
    )
    .store(AssetStore::builder(pools()).build())
    .host_sample_rate(mock::SAMPLE_RATE)
    .build();
    let item = crate::ResourcePrep::builder()
        .worker(worker)
        .build()
        .prepare(
            config,
            &mock::output(None).get(),
            Box::new(AudioObserverSlot::default().relay()),
        )
        .expect("prepared source load")
        .1;
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::Load {
                item,
                position: Position::ZERO,
            },
            out,
        )
    })
    .expect("live deck scope")
    .expect("load admitted");
    assert_eq!(track.segment.id, SegmentId::FIRST);
    for expected in [1, 2, 3] {
        rig.with_outbox(|out| track.apply(TrackCommand::Seek { to: Position::ZERO }, out))
            .expect("live deck scope")
            .expect("seek admitted");
        assert_eq!(track.segment.id.get(), expected);
    }
    rig.deck.opens.drain();
    let mut request = rig.deck.opens.next_due((), 1).expect("one original load");
    let DispatcherCommand::Load(load) = request.commands_mut().pop().expect("load command") else {
        panic!("unexpected dispatcher command");
    };
    let mut inbox = load.inbox;
    let commands = lane_commands(&mut inbox);
    assert_eq!(commands.len(), 3);
    for (command, expected) in commands.iter().zip([1, 2, 3]) {
        assert!(matches!(command, LaneCommand::Segment { id, from, .. }
            if id.get() == expected && *from == Position::ZERO));
    }
}

#[kithara::test]
fn withdrawing_the_newest_epoch_unpublishes_the_seek() {
    let mut rig = rig();
    let (sender, mut inbox) = lane();
    let mut track = track(A);
    replace_lane_sender(&mut track.lane, sender);
    track.status = TrackStatus::Loaded;
    track.seat = seated(A);
    let before = track.snapshot();
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::Seek {
                to: Position::from_secs(8),
            },
            out,
        )
    })
    .expect("live deck scope")
    .expect("seek admitted");
    assert_eq!(track.snapshot().position, before.position);
    let refused = answer_next(&mut rig, Err(DeckRefusal::Outdated { slot: A }));
    assert!(matches!(
        answer_track(&mut track, &mut rig, refused),
        Settled::Pending
    ));
    assert_eq!(track.snapshot().position, before.position);
    let retry = answer_next(&mut rig, Ok(()));
    assert!(
        matches!(retry.batch().commands.as_slice(), [DeckPart::Adopt { slot, segment }]
        if *slot == A && *segment == SegmentId::FIRST.next())
    );
    assert!(matches!(
        answer_track(&mut track, &mut rig, retry),
        Settled::Applied { .. }
    ));
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::Seek {
                to: Position::from_secs(8),
            },
            out,
        )
    })
    .expect("live deck scope")
    .expect("fresh seek admitted");
    assert_eq!(track.segment.id.get(), 2);
    assert_eq!(track.snapshot().position, before.position);
    assert!(matches!(lane_commands(&mut inbox).as_slice(),
        [LaneCommand::Segment { id: first, from: first_from, .. },
         LaneCommand::Segment { id: second, from: second_from, .. }]
        if first.get() == 1 && second.get() == 2
            && *first_from == Position::from_secs(8) && *second_from == Position::from_secs(8)));
    let receipt = answer_next(&mut rig, Ok(()));
    assert!(
        matches!(receipt.batch().commands.as_slice(), [DeckPart::Adopt { slot, segment }]
        if *slot == A && segment.get() == 2)
    );
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            source: Some(AudioChunkInfo {
                segment: track.segment.id,
                media_origin: Some(Duration::ZERO),
                ..AudioChunkInfo::default()
            }),
            position: 8.0,
            mark: Some(SlotMark {
                session: frame(0),
                lane: LaneFrame {
                    segment: track.segment.id,
                    frame: 0,
                },
                position: Position::from_secs(8),
            }),
            ..SlotSnapshot::default()
        }],
        ..crate::DeckSnapshot::default()
    };
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let seq = receipt.seq();
    let (outcome, mut batch) = receipt.into();
    let mut scope = rig.deck.ring.scope(rig.deck.scope).expect("live scope");
    let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
    assert!(
        matches!(track.settle(TrackReceipt::Deck { seq, outcome: &outcome, batch: &mut batch },
        &mut out), Settled::Applied { seq: answered, .. } if answered == seq)
    );
    assert_eq!(track.snapshot().position, Position::from_secs(8));
    assert!(track.adoptions.inflight.is_empty());
}

#[kithara::test]
fn withdrawing_an_overtaken_epoch_leaves_the_newer_seek_published() {
    let mut rig = rig();
    let (sender, _inbox) = lane();
    let mut track = track(A);
    replace_lane_sender(&mut track.lane, sender);
    track.status = TrackStatus::Loaded;
    track.seat = seated(A);
    for seconds in [1, 2] {
        rig.with_outbox(|out| {
            track.apply(
                TrackCommand::Seek {
                    to: Position::from_secs(seconds),
                },
                out,
            )
        })
        .expect("live deck scope")
        .expect("seek admitted");
    }
    let newest = track.segment.id;
    assert_eq!(newest.get(), 2);
    let overtaken = answer_next(&mut rig, Err(DeckRefusal::Outdated { slot: A }));
    assert!(matches!(
        answer_track(&mut track, &mut rig, overtaken),
        Settled::Pending
    ));
    assert_eq!(track.segment.id, newest);
    assert_eq!(track.snapshot().position, Position::ZERO);
    let superseded = answer_next(&mut rig, Ok(()));
    assert!(matches!(
        superseded.outcome(),
        Outcome::Rejected(Rejection::Stale)
    ));
    assert!(matches!(
        answer_track(&mut track, &mut rig, superseded),
        Settled::Pending
    ));
    for _ in 0..2 {
        let receipt = answer_next(&mut rig, Ok(()));
        assert!(
            matches!(receipt.batch().commands.as_slice(), [DeckPart::Adopt { segment, .. }]
            if *segment == newest)
        );
        assert!(matches!(
            answer_track(&mut track, &mut rig, receipt),
            Settled::Applied { .. }
        ));
    }
    assert_eq!(track.segment.id, newest);
    assert!(track.adoptions.inflight.is_empty());
}

#[kithara::test]
fn an_epoch_adopted_before_it_is_published_reports_the_audio_thread() {
    let mut rig = rig();
    let (sender, _inbox) = lane();
    let mut track = track(A);
    replace_lane_sender(&mut track.lane, sender);
    track.status = TrackStatus::Loaded;
    track.seat = seated(A);
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            position: 1.5,
            source: Some(AudioChunkInfo {
                segment: track.segment.id,
                media_origin: Some(Duration::ZERO),
                media_end: Some(Duration::from_secs(162)),
                visible_origin: Some(Duration::ZERO),
                ..AudioChunkInfo::default()
            }),
            mark: Some(SlotMark {
                session: frame(0),
                lane: LaneFrame {
                    segment: track.segment.id,
                    frame: 0,
                },
                position: Duration::from_secs_f64(1.5),
            }),
            ..SlotSnapshot::default()
        }],
        ..crate::DeckSnapshot::default()
    };
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    {
        let mut scope = rig
            .deck
            .ring
            .scope(rig.deck.scope)
            .expect("live deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        track
            .apply(TrackCommand::Seek { to: Position::ZERO }, &mut out)
            .expect("seek admitted");
    }
    let receipt = answer_next(&mut rig, Ok(()));
    let seq = receipt.seq();
    let (outcome, mut batch) = receipt.into();
    {
        let mut scope = rig
            .deck
            .ring
            .scope(rig.deck.scope)
            .expect("live deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            &mut out,
        );
    }
    let during_send = track.snapshot();
    assert!((during_send.position.as_secs_f64() - 1.5).abs() < f64::EPSILON);
    assert!(
        (during_send.duration.expect("known duration").as_secs_f64() - 162.0).abs() < f64::EPSILON
    );
}

pub(super) async fn opened_fixture(rig: &mut Rig, src: &str) -> Loaded<OpenedTrack> {
    let dir = TestTempDir::new();
    let path = dir.path().join("track.wav");
    std::fs::write(
        &path,
        kithara_test_fixtures::assets::fixed_constant_wav_cd_half_441().bytes(),
    )
    .expect("prepared float WAV");
    let worker = rig.worker().clone();
    let config: ResourceConfig<TestPools> = ResourceConfig::for_src(ResourceSrc::Path(path))
        .store(AssetStore::builder(pools()).build())
        .host_sample_rate(mock::SAMPLE_RATE)
        .build();
    let config = mock::resource_audio(&config, worker.pools()).expect("local source configuration");
    let futures::future::Either::Left(config) = config else {
        panic!("WAV is a file source")
    };
    let load = mock::track_load(
        (config, crate::TrackConfig::default()),
        Arc::from(src),
        worker.clone(),
        mock::SAMPLE_RATE,
        |worker, audio, config, position, start, inbox| {
            Box::pin(async move { worker.load(audio, config, position, start, inbox).await })
        },
    );
    let opened = rig
        .deck
        .load_fixture(&worker, load, Position::ZERO)
        .await
        .expect("real dispatcher opens the WAV once");
    rig.sources.push(dir);
    opened
}

pub(super) fn open_at_position(
    rig: &mut Rig,
    opened: Loaded<OpenedTrack>,
) -> (Receipt<DispatcherProtocol<ResourceLoad>>, Position) {
    rig.opens.drain();
    let due = rig.opens.next_due((), 1).expect("one open");
    let [DispatcherCommand::Load(request)] = due.commands() else {
        panic!("expected a dispatcher load");
    };
    let position = request.position;
    due.apply(Dispatched::Loaded(opened));
    let receipt = rig.dispatcher.receipts().next().expect("one load receipt");
    (receipt, position)
}

pub(super) fn lane_commands(inbox: &mut Inbox<LaneProtocol>) -> Vec<LaneCommand> {
    inbox.drain();
    let mut commands = Vec::new();
    while let Some(due) = inbox.next_due(
        LaneFrame {
            segment: SegmentId::FIRST,
            frame: 0,
        },
        1,
    ) {
        commands.extend(due.commands().iter().cloned());
        due.apply(lane_applied(None, None));
    }
    commands
}

pub(super) fn settle(track: &mut Track, rig: &mut Rig, receipts: &mut [Answer]) -> Vec<Settled> {
    receipts
        .iter_mut()
        .map(|receipt| {
            rig.with_outbox(|out| {
                track.settle(
                    TrackReceipt::Deck {
                        seq: receipt.seq,
                        outcome: &receipt.outcome,
                        batch: &mut receipt.batch,
                    },
                    out,
                )
            })
            .expect("live deck scope")
        })
        .collect()
}

pub(super) fn load(track: &mut Track, rig: &mut Rig, position: Position) -> Seq {
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::Load {
                item: item(),
                position,
            },
            out,
        )
    })
    .expect("live deck scope")
    .expect("the dispatcher has room")
    .expect("a load goes out on its own")
}

pub(super) async fn loaded(rig: &mut Rig, slot: Slot, src: &str) -> (Track, Inbox<LaneProtocol>) {
    loaded_with_item(rig, slot, src, item()).await
}

pub(super) async fn loaded_with_item(
    rig: &mut Rig,
    slot: Slot,
    src: &str,
    item: ResourceLoad,
) -> (Track, Inbox<LaneProtocol>) {
    let (sender, inbox) = lane();
    let mut track = track(slot);
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::Load {
                item,
                position: Position::ZERO,
            },
            out,
        )
    })
    .expect("live deck scope")
    .expect("configured load");
    let opened = opened_fixture(rig, src).await;
    let receipt = rig
        .open(Ok(opened))
        .expect("the load reached the dispatcher");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");
    replace_lane_sender(&mut track.lane, sender);
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, rig, &mut receipts);
    assert_eq!(track.snapshot().status, TrackStatus::Loaded);
    track.extent.media_origin = Some(Duration::ZERO);
    (track, inbox)
}

#[kithara::test]
async fn a_load_opens_its_source_once_and_attaches_on_the_next_block() {
    let mut rig = rig();
    let mut track = track(A);

    let seq = load(&mut track, &mut rig, Position::ZERO);
    assert_eq!(track.snapshot().status, TrackStatus::Loading);
    let opened = opened_fixture(&mut rig, "track").await;
    let receipt = rig
        .open(Ok(opened))
        .expect("the load reached the dispatcher");
    let unopened = opened_fixture(&mut rig, "track").await;
    assert!(rig.open(Ok(unopened)).is_none(), "one open per load");
    assert!(matches!(
        rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
            .expect("live deck scope"),
        Settled::Pending
    ));
    assert_eq!(
        rig.deck.mixer.held(A),
        None,
        "the attach waits for the block"
    );

    let mut receipts = rig.block(frame(0), 0.0);
    let settled = settle(&mut track, &mut rig, &mut receipts);

    assert!(
        matches!(settled.as_slice(), [Settled::Applied { seq: answered, .. }] if *answered == seq),
        "the attach answers the load: {settled:?}"
    );
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
    assert_eq!(track.snapshot().status, TrackStatus::Loaded);
}

#[kithara::test]
async fn an_unrelated_load_receipt_does_not_make_a_reserved_track_ready() {
    let mut rig = rig();
    let mut other = unseated_track();
    let foreign = load(&mut other, &mut rig, Position::ZERO);
    let mut pending = unseated_track();
    let wanted = load(&mut pending, &mut rig, Position::ZERO);
    assert_ne!(foreign, wanted);

    let opened = opened_fixture(&mut rig, "foreign").await;
    let receipt = rig.open(Ok(opened)).expect("foreign load");
    assert_eq!(receipt.seq(), foreign);
    let settled = rig
        .with_outbox(|out| pending.settle(TrackReceipt::Loaded(receipt), out))
        .expect("deck scope");
    assert!(matches!(settled, Settled::Pending));
    assert_eq!(pending.snapshot().status, TrackStatus::Loading);

    let opened = opened_fixture(&mut rig, "wanted").await;
    let receipt = rig.open(Ok(opened)).expect("matching load");
    assert_eq!(receipt.seq(), wanted);
    rig.with_outbox(|out| pending.settle(TrackReceipt::Loaded(receipt), out))
        .expect("deck scope");
    assert_eq!(pending.snapshot().status, TrackStatus::Loaded);
}

#[kithara::test]
#[case(0.0)]
#[case(-1.0)]
fn a_cued_subfloor_speed_reaches_the_lane_at_the_floor(#[case] speed: f32) {
    use crate::player::Track as _;

    let mut rig = rig();
    let (sender, mut inbox) = lane();
    let mut track = track(A);
    replace_lane_sender(&mut track.lane, sender);
    rig.with_outbox(|out| track.cue(Position::ZERO, SpeedCurve::Constant(speed), out))
        .expect("live deck scope")
        .expect("finite cue speed is admitted");

    assert!(matches!(
        lane_commands(&mut inbox).as_slice(),
        [LaneCommand::Segment { speed: SpeedCurve::Constant(sent), .. }]
            if *sent == kithara_sync::MIN_SPEED
    ));
    assert_eq!(track.segment.speed, kithara_sync::MIN_SPEED);
    assert_eq!(track.projected().speed(), kithara_sync::MIN_SPEED);
}

#[kithara::test]
#[case::ramp(SpeedCurve::Ramp { to: 0.0, frames: std::num::NonZeroU64::MIN })]
#[case::steps(SpeedCurve::Steps(Arc::from([(0, 0.0), (1, -1.0)])))]
fn a_speed_curve_clamps_every_finite_subfloor_point(#[case] speed: SpeedCurve) {
    use crate::player::Track as _;

    let mut rig = rig();
    let (sender, mut inbox) = lane();
    let mut track = track(A);
    replace_lane_sender(&mut track.lane, sender);
    track.status = TrackStatus::Playing { since: frame(0) };
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::SetSpeed {
                speed,
                at: When::Next,
            },
            out,
        )
    })
    .expect("live deck scope")
    .expect("finite curve speeds are admitted");

    let commands = lane_commands(&mut inbox);
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        LaneCommand::SetSpeed(SpeedCurve::Ramp { to, frames }) => {
            assert_eq!(*to, kithara_sync::MIN_SPEED);
            assert_eq!(*frames, std::num::NonZeroU64::MIN);
        }
        LaneCommand::SetSpeed(SpeedCurve::Steps(steps)) => {
            assert_eq!(
                steps.as_ref(),
                [(0, kithara_sync::MIN_SPEED), (1, kithara_sync::MIN_SPEED)]
            );
        }
        command => panic!("unexpected lane command: {command:?}"),
    }
    assert_eq!(track.projected().speed(), kithara_sync::MIN_SPEED);
}

#[kithara::test]
async fn a_track_loaded_at_a_position_stands_there_once_attached() {
    let mut rig = rig();
    let mut track = track(A);
    let seq = load(&mut track, &mut rig, Position::from_secs(3));
    let opened = opened_fixture(&mut rig, "track").await;
    let (receipt, position) = open_at_position(&mut rig, opened);
    assert_eq!(position, Position::from_secs(3));
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");

    let mut receipts = rig.block(frame(0), 0.0);
    assert_eq!(receipts.len(), 1);
    let settled = settle(&mut track, &mut rig, &mut receipts);

    assert!(
        matches!(settled.as_slice(), [Settled::Applied { seq: answered, .. }] if *answered == seq),
        "the attach answers the load: {settled:?}"
    );
    assert!(receipts[0].batch().commands.is_empty());
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
    assert_eq!(track.snapshot().position, Position::from_secs(3));
}

#[kithara::test]
fn a_refused_open_leaves_the_track_idle() {
    let mut rig = rig();
    let mut track = track(A);
    let seq = load(&mut track, &mut rig, Position::ZERO);
    assert!(
        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Configure(TrackSettingsChange::Speed(2.0), When::Next),
        )
        .is_none()
    );
    assert_eq!(track.projected().speed(), 2.0);
    assert_eq!(track.snapshot().speed, 1.0);

    let receipt = rig
        .open(Err(LoadRefusal::Cancelled))
        .expect("the load reached the dispatcher");
    let settled = rig
        .with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");

    assert!(
        matches!(settled, Settled::Rejected { seq: answered, .. } if answered == seq),
        "{settled:?}"
    );
    assert_eq!(track.snapshot().status, TrackStatus::Idle);
    assert_eq!(track.snapshot().speed, 1.0);
    assert_eq!(track.projected().speed(), 1.0);
    assert!(track.loading.is_none());
    assert!(
        rig.block(frame(0), 0.0).is_empty(),
        "nothing went to the deck"
    );
}

#[kithara::test]
fn a_pitch_change_that_moves_nothing_never_reaches_the_lane() {
    let mut rig = rig();
    let (mut track, mut inbox) = prepared_track();
    track.settings = kithara_command::Live::new(
        TrackSettings::builder()
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .build(),
    )
    .expect("unity speed is a valid track speed");

    let sent = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Configure(
                    TrackSettingsChange::Controls(WarpControlsChange::Pitch(Pitch::HELD)),
                    When::Next,
                ),
                out,
            )
        })
        .expect("live deck scope")
        .expect("a change that moves nothing is accepted");

    assert!(sent.is_none(), "nothing went to the lane");
    assert!(lane_commands(&mut inbox).is_empty());
    assert_eq!(track.projected().controls().pitch(), Pitch::HELD);
}

#[kithara::test]
fn the_public_pitch_observation_waits_for_the_lanes_applied_receipt() {
    let mut rig = rig();
    let (mut track, mut inbox) = prepared_track();
    let before = track.snapshot().controls;
    assert!(!before.pitch().keylock());
    let sent = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Configure(
                    TrackSettingsChange::Controls(WarpControlsChange::Pitch(Pitch::HELD)),
                    When::Next,
                ),
                out,
            )
        })
        .expect("deck scope")
        .expect("valid pitch holding");
    assert!(sent.is_some());
    assert_eq!(
        track.snapshot().controls,
        before,
        "a request is not an applied renderer setting"
    );
    inbox.drain();
    let segment = track.segment.id;
    inbox
        .next_due(LaneFrame { segment, frame: 0 }, 1)
        .expect("pitch command")
        .apply(lane_applied(None, None));
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("receipt intake");
    assert!(track.snapshot().controls.pitch().keylock());
}

#[kithara::test]
async fn play_sounds_from_its_frame_and_pause_reports_where_it_stopped() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "track").await;

    let play = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(frame(4_096)),
            },
            out,
        )
    })
    .expect("the deck has room")
    .expect("a play goes out on its own");
    assert!(
        rig.block(frame(0), 0.0).is_empty(),
        "the start waits for its frame"
    );
    let mut receipts = rig.block(frame(4_096), 0.0);
    let settled = settle(&mut track, &mut rig, &mut receipts);
    assert!(
        matches!(settled.as_slice(), [Settled::Applied { seq, at }] if *seq == play && *at == frame(4_096)),
        "{settled:?}"
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing {
            since: frame(4_096)
        }
    );

    in_pass(&mut rig, frame(4_096), |out| {
        track.apply(
            TrackCommand::Pause {
                at: When::At(frame(8_192)),
            },
            out,
        )
    })
    .expect("the deck has room");
    let mut receipts = rig.block(frame(8_192), 1.5);
    settle(&mut track, &mut rig, &mut receipts);

    let snapshot = track.snapshot();
    assert_eq!(
        snapshot.status,
        TrackStatus::Paused {
            at: Position::from_secs_f64(1.5)
        }
    );
    assert_eq!(snapshot.position, Position::from_secs_f64(1.5));
}

#[kithara::test]
async fn a_later_exact_play_supersedes_an_unstarted_exact_start() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "replace-start").await;
    let first_at = frame(4_096);
    let later_at = frame(8_192);
    let first = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(first_at),
            },
            out,
        )
    })
    .expect("the deck has room")
    .expect("the unstarted exact play is sent");
    let later = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(later_at),
            },
            out,
        )
    })
    .expect("the deck has room")
    .expect("the later exact play is sent");

    let mut opened = rig.block(frame(0), 0.0);
    let mut superseded = settle(&mut track, &mut rig, &mut opened);
    let mut discarded = rig.block(first_at, 0.0);
    superseded.extend(settle(&mut track, &mut rig, &mut discarded));
    assert!(
        superseded.iter().any(|settled| {
            matches!(
                settled,
                Settled::Rejected {
                    seq,
                    reason: Rejection::Stale
                } if *seq == first
            )
        }),
        "the earlier exact start is stale once a later one replaces it: {superseded:?}"
    );
    assert!(
        !matches!(track.snapshot().status, TrackStatus::Playing { .. }),
        "the superseded start does not begin playback: {:?}",
        track.snapshot().status
    );

    let mut started = rig.block(later_at, 0.0);
    let started_settled = settle(&mut track, &mut rig, &mut started);
    assert!(
        started_settled.iter().any(|settled| {
            matches!(settled, Settled::Applied { seq, at } if *seq == later && *at == later_at)
        }),
        "the later exact start is the one that plays: {started_settled:?}"
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: later_at }
    );
}

#[kithara::test]
async fn one_credit_replaces_a_start_and_keeps_independent_controls() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "replace-room").await;
    let first_at = frame(4_096);
    let fade_at = frame(6_144);
    let later_at = frame(8_192);
    let first = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(first_at),
            },
            out,
        )
    })
    .expect("the deck has room")
    .expect("the unstarted exact play is sent");
    let clock = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Clock(kithara_render::bridge::TrackClock::Session),
            out,
        )
    })
    .expect("the deck has room")
    .expect("the clock is its own batch");
    let (fade, meter, later) = in_pass(&mut rig, frame(0), |out| {
        let fade = out
            .deck(
                When::At(fade_at),
                vec![DeckPart::Fade {
                    slot: A,
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::In,
                }],
            )
            .expect("fade credit")
            .expect("fade sequence");
        let meter = out
            .deck(When::Next, vec![DeckPart::OutputMeter(true)])
            .expect("meter credit")
            .expect("meter sequence");
        while out.deck_available() > 1 {
            out.deck(When::Next, vec![DeckPart::OutputMeter(false)])
                .expect("filler credit");
        }
        assert_eq!(out.deck_available(), 1);
        let later = track
            .apply(
                TrackCommand::Play {
                    at: When::At(later_at),
                },
                out,
            )
            .expect("one credit admits the replacement")
            .expect("the replacement start is sent");
        (fade, meter, later)
    });

    let mut opened = rig.block(frame(0), 0.0);
    assert!(
        opened.iter().any(|answer| {
            answer.seq == clock && matches!(answer.outcome, Outcome::Applied { .. })
        }),
        "the clock batch stays applied: {:?}",
        opened
            .iter()
            .map(|answer| (answer.seq, &answer.outcome))
            .collect::<Vec<_>>()
    );
    assert!(
        opened.iter().any(|answer| {
            answer.seq == meter && matches!(answer.outcome, Outcome::Applied { .. })
        }),
        "the meter batch stays applied: {:?}",
        opened
            .iter()
            .map(|answer| (answer.seq, &answer.outcome))
            .collect::<Vec<_>>()
    );
    let _opened = settle(&mut track, &mut rig, &mut opened);
    let mut at_start = rig.block(first_at, 0.0);
    let at_start = settle(&mut track, &mut rig, &mut at_start);
    assert!(
        at_start.iter().any(|settled| {
            matches!(
                settled,
                Settled::Rejected { seq, reason: Rejection::Stale } if *seq == first
            )
        }),
        "the earlier start is stale without a second credit: {at_start:?}"
    );
    assert!(!matches!(
        track.snapshot().status,
        TrackStatus::Playing { .. }
    ));
    let mut at_fade = rig.block(fade_at, 0.0);
    assert!(
        at_fade.iter().any(|answer| {
            answer.seq == fade
                && matches!(answer.outcome, Outcome::Applied { at, .. } if at == fade_at)
        }),
        "the fade keeps its frame: {:?}",
        at_fade
            .iter()
            .map(|answer| (answer.seq, &answer.outcome))
            .collect::<Vec<_>>()
    );
    let _at_fade = settle(&mut track, &mut rig, &mut at_fade);
    let mut started = rig.block(later_at, 0.0);
    let started = settle(&mut track, &mut rig, &mut started);
    assert!(started.iter().any(|settled| {
        matches!(settled, Settled::Applied { seq, at } if *seq == later && *at == later_at)
    }));
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: later_at }
    );
}

#[kithara::test]
async fn a_full_deck_keeps_the_unreplaced_start() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "replace-full").await;
    let first_at = frame(4_096);
    let first = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(first_at),
            },
            out,
        )
    })
    .expect("the deck has room")
    .expect("the unstarted exact play is sent");
    let refused = in_pass(&mut rig, frame(0), |out| {
        while out.deck_available() > 0 {
            out.deck(When::Next, vec![DeckPart::OutputMeter(false)])
                .expect("filler credit");
        }
        track.apply(
            TrackCommand::Play {
                at: When::At(frame(8_192)),
            },
            out,
        )
    });
    assert!(
        matches!(refused, Err(PlayError::Full(_))),
        "a full deck refuses the replacement: {refused:?}"
    );
    let mut started = rig.block(first_at, 0.0);
    let started = settle(&mut track, &mut rig, &mut started);
    assert!(
        started.iter().any(|settled| {
            matches!(settled, Settled::Applied { seq, at } if *seq == first && *at == first_at)
        }),
        "the original start still plays: {started:?}"
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: first_at }
    );
}

#[kithara::test]
async fn a_timed_group_replaces_an_unstarted_exact_start() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "replace-group").await;
    let first_at = frame(4_096);
    let later_at = frame(8_192);
    let first = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(first_at),
            },
            out,
        )
    })
    .expect("the deck has room")
    .expect("the unstarted exact play is sent");
    let later = in_pass(&mut rig, frame(0), |out| {
        let (sent, seq) = out
            .together(When::At(later_at), |out| {
                track.apply(
                    TrackCommand::Play {
                        at: When::At(later_at),
                    },
                    out,
                )
            })
            .unwrap_or_else(|error| panic!("a timed group admits the replacement: {error:?}"));
        assert!(sent.is_none(), "a grouped play takes the group's sequence");
        let seq = seq.expect("the group is one batch");
        track.finish_group(Ok(seq));
        seq
    });
    let mut at_start = rig.block(first_at, 0.0);
    let at_start = settle(&mut track, &mut rig, &mut at_start);
    assert!(at_start.iter().any(|settled| {
        matches!(
            settled,
            Settled::Rejected { seq, reason: Rejection::Stale } if *seq == first
        )
    }));
    let mut started = rig.block(later_at, 0.0);
    let started = settle(&mut track, &mut rig, &mut started);
    assert!(started.iter().any(|settled| {
        matches!(settled, Settled::Applied { seq, at } if *seq == later && *at == later_at)
    }));
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: later_at }
    );
}

#[kithara::test]
async fn a_mixed_timed_group_settles_a_replacement_play_with_its_fade() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "replace-mixed-group").await;
    let first_at = frame(4_096);
    let later_at = frame(8_192);
    let first = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(first_at),
            },
            out,
        )
    })
    .expect("the deck has room")
    .expect("the unstarted exact play is sent");
    let later = in_pass(&mut rig, frame(0), |out| {
        let (sent, seq) = out
            .together(When::At(later_at), |out| {
                track.apply(
                    TrackCommand::Fade {
                        at: When::At(later_at),
                        envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                        dir: FadeDir::In,
                    },
                    out,
                )?;
                track.apply(
                    TrackCommand::Play {
                        at: When::At(later_at),
                    },
                    out,
                )
            })
            .unwrap_or_else(|error| panic!("a mixed group admits the replacement: {error:?}"));
        assert!(
            sent.is_none(),
            "the grouped play takes the group's sequence"
        );
        let seq = seq.expect("the group is one batch");
        track.finish_group(Ok(seq));
        seq
    });
    let mut at_start = rig.block(first_at, 0.0);
    let at_start = settle(&mut track, &mut rig, &mut at_start);
    assert!(at_start.iter().any(|settled| {
        matches!(
            settled,
            Settled::Rejected { seq, reason: Rejection::Stale } if *seq == first
        )
    }));
    let mut started = rig.block(later_at, 0.0);
    assert!(
        started.iter().any(|answer| {
            answer.seq == later
                && matches!(answer.outcome, Outcome::Applied { .. })
                && answer.batch.commands.iter().any(|part| {
                    matches!(
                        part,
                        DeckPart::Start { slot, fade: Fade::Crossfade(_), .. } if *slot == A
                    )
                })
                && answer.batch.commands.iter().any(|part| {
                    matches!(part, DeckPart::Start { slot, fade: Fade::Declick, .. } if *slot == A)
                })
        }),
        "the group applies the fade and the replacement start together"
    );
    let started = settle(&mut track, &mut rig, &mut started);
    assert!(started.iter().any(|settled| {
        matches!(settled, Settled::Applied { seq, at } if *seq == later && *at == later_at)
    }));
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: later_at }
    );
}

#[kithara::test]
async fn a_track_played_after_another_chains_from_its_slot() {
    let mut rig = rig();
    let (mut leading, _) = loaded(&mut rig, A, "leading").await;
    let (mut following, _) = loaded(&mut rig, B, "following").await;

    command_at_zero(
        &mut leading,
        &mut rig,
        TrackCommand::Play { at: When::Next },
    );
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut leading, &mut rig, &mut receipts);
    rig.with_outbox(|out| following.apply(TrackCommand::PlayAfter { track: A }, out))
        .expect("live deck scope")
        .expect("the deck has room");
    assert!(
        rig.block(frame(0), 0.0).is_empty(),
        "the chain waits for the leading track's end"
    );
    let mut receipts = rig.end(A, frame(4_096));

    assert!(
        matches!(
            receipts.as_slice(),
            [receipt] if matches!(
                receipt.batch().commands.as_slice(),
                [DeckPart::Chain { from, to }] if *from == A && *to == B
            ) && receipt.batch().basis.iter().map(|&(slot, _)| slot).eq([A, B])
        ),
        "{:?}",
        receipts
            .iter()
            .map(|receipt| &receipt.batch().commands)
            .collect::<Vec<_>>()
    );
    assert!(matches!(receipts[0].outcome, Outcome::Applied { at, .. } if at == frame(4_096)));
    settle(&mut leading, &mut rig, &mut receipts);
    settle(&mut following, &mut rig, &mut receipts);
    rig.with_outbox(|out| {
        leading.settle(
            TrackReceipt::Event(DeckEvent::Ended {
                slot: A,
                at: frame(4_096),
            }),
            out,
        )
    })
    .expect("live deck scope");
    assert_eq!(
        leading.snapshot().status,
        TrackStatus::Ended { at: frame(4_096) }
    );
    assert_eq!(
        following.snapshot().status,
        TrackStatus::Playing {
            since: frame(4_096)
        }
    );
}

#[kithara::test]
async fn every_part_a_track_sends_names_its_slot() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, B, "track").await;
    for command in [
        TrackCommand::Fade {
            at: When::Next,
            envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
            dir: FadeDir::In,
        },
        TrackCommand::Seek {
            to: Position::from_secs(1),
        },
        TrackCommand::Release,
    ] {
        rig.with_outbox(|out| track.apply(command, out))
            .expect("live deck scope")
            .expect("the deck has room");
    }

    let mut receipts = rig.block(frame(0), 0.0);
    let parts: Vec<_> = receipts
        .iter()
        .flat_map(|receipt| receipt.batch().commands.iter())
        .collect();
    assert!(
        matches!(
            parts.as_slice(),
            [
                DeckPart::Start { slot: started, fade: Fade::Crossfade(_) },
                DeckPart::Adopt { slot: sought, .. },
                DeckPart::Returned(Returned::Pcm { slot: released, .. }),
            ] if [*started, *sought, *released] == [B; 3]
        ),
        "{parts:?}"
    );
    assert!(receipts.iter_mut().all(|receipt| {
        TrackReceipt::Deck {
            seq: receipt.seq,
            outcome: &receipt.outcome,
            batch: &mut receipt.batch,
        }
        .names(B)
    }));
}

#[kithara::test]
async fn a_release_frees_the_track_once_the_mixer_let_its_consumer_go() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "track").await;

    rig.with_outbox(|out| track.apply(TrackCommand::Release, out))
        .expect("live deck scope")
        .expect("the deck has room");
    assert_ne!(
        track.snapshot().status,
        TrackStatus::Released,
        "the detach waits for its receipt"
    );
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);

    assert_eq!(track.snapshot().status, TrackStatus::Released);
    assert_eq!(rig.deck.mixer.held(A), None);
}

#[kithara::test]
#[case::standalone(false)]
#[case::admitted_group(true)]
async fn a_repeated_release_answers_with_the_detach_already_in_flight(#[case] grouped: bool) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "track").await;

    let first = rig
        .with_outbox(|out| {
            if !grouped {
                return track.apply(TrackCommand::Release, out);
            }
            match out.together_owned(When::Next, |out| {
                assert_eq!(
                    track.apply(TrackCommand::Release, out)?,
                    None,
                    "the group has not admitted its detach yet"
                );
                Ok(())
            }) {
                Ok(((), Some(seq))) => {
                    track.finish_group(Ok(seq));
                    Ok(Some(seq))
                }
                Ok(((), None)) => panic!("the detach group sends one batch"),
                Err((error, mut parts)) => {
                    track.finish_group(Err(&mut parts));
                    Err(error)
                }
            }
        })
        .expect("live deck scope")
        .expect("the deck has room");
    let room = rig
        .with_outbox(|out| out.deck_available())
        .expect("live deck scope");
    let second = rig
        .with_outbox(|out| track.apply(TrackCommand::Release, out))
        .expect("live deck scope")
        .expect("a repeated release is accepted");

    assert_eq!(second, first, "the second release names the same detach");
    assert_eq!(
        rig.with_outbox(|out| out.deck_available())
            .expect("live deck scope"),
        room,
        "a repeated release spends no deck credit"
    );
    let mut receipts = rig.block(frame(0), 0.0);
    let detached = receipts
        .iter()
        .find(|receipt| Some(receipt.seq) == first)
        .expect("the admitted detach has a native receipt");
    assert!(matches!(detached.outcome, Outcome::Applied { .. }));
    assert!(matches!(
        detached.batch.commands.as_slice(),
        [DeckPart::Returned(Returned::Pcm { slot, .. })] if *slot == A
    ));
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(track.snapshot().status, TrackStatus::Released);
    assert!(!track.attached());
    assert_eq!(rig.deck.mixer.held(A), None);
    assert_eq!(
        rig.with_outbox(|out| track.apply(TrackCommand::Release, out))
            .expect("live deck scope")
            .expect("a released track accepts Release"),
        None,
        "an applied detach is no longer in flight"
    );
}

#[kithara::test]
#[case::refused(false)]
#[case::stale(true)]
async fn a_rejected_release_can_send_a_new_detach(#[case] stale: bool) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "track").await;
    let first = rig
        .with_outbox(|out| track.apply(TrackCommand::Release, out))
        .expect("live deck scope")
        .expect("the deck has room")
        .expect("the detach has a sequence");
    let mut receipts = if stale {
        rig.deck.ring.publish().expect("publish the detach");
        rig.deck.inbox.drain();
        let basis = {
            let mut scope = rig.deck.inbox.scope(rig.deck.scope).expect("deck scope");
            let due = scope.next_due(frame(0), 1).expect("native detach due");
            assert_eq!(due.seq(), first);
            assert!(matches!(due.commands(), [DeckPart::Detach { slot }] if *slot == A));
            let basis = due.basis().to_vec();
            due.defer();
            basis
        };
        rig.deck
            .ring
            .scope(rig.deck.scope)
            .expect("deck scope")
            .send(
                When::Next,
                Batch {
                    basis,
                    commands: Vec::new(),
                },
            )
            .expect("supersede the parked detach from its native basis");
        rig.block(frame(64), 0.0)
    } else {
        vec![Answer::from(answer_next(
            &mut rig,
            Err(DeckRefusal::Deferral),
        ))]
    };
    let rejected = receipts
        .iter()
        .find(|receipt| receipt.seq == first)
        .expect("the first detach has a terminal receipt");
    assert!(match rejected.outcome {
        Outcome::Rejected(Rejection::Stale) => stale,
        Outcome::Rejected(Rejection::Refused(DeckRefusal::Deferral)) => !stale,
        _ => false,
    });
    let settled = settle(&mut track, &mut rig, &mut receipts);
    assert!(
        settled
            .iter()
            .any(|answer| { matches!(answer, Settled::Rejected { seq, .. } if *seq == first) })
    );
    assert!(track.attached());
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));

    let retry = rig
        .with_outbox(|out| track.apply(TrackCommand::Release, out))
        .expect("live deck scope")
        .expect("the retry is accepted")
        .expect("the retry sends a new detach");
    assert_ne!(retry, first, "a terminal rejection retires the old detach");
    let room = rig
        .with_outbox(|out| out.deck_available())
        .expect("live deck scope");
    assert_eq!(
        rig.with_outbox(|out| track.apply(TrackCommand::Release, out))
            .expect("live deck scope")
            .expect("the pending retry is accepted"),
        Some(retry)
    );
    assert_eq!(
        rig.with_outbox(|out| out.deck_available())
            .expect("live deck scope"),
        room,
        "the pending retry spends no second deck credit"
    );
    let mut receipts = rig.block(frame(128), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(track.snapshot().status, TrackStatus::Released);
    assert!(!track.attached());
    assert_eq!(rig.deck.mixer.held(A), None);
}

#[kithara::test]
#[case::same_segment(false, false)]
#[case::new_segment(true, false)]
#[case::settled_then_new_segment(true, true)]
async fn a_native_stop_answers_without_overwriting_a_new_segments_position(
    #[case] moved: bool,
    #[case] settled_first: bool,
) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "stop-segment").await;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Fade {
            at: When::At(frame(0)),
            envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
            dir: FadeDir::In,
        },
    )
    .expect("native start");
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut started);
    let seq = command_at_zero(&mut track, &mut rig, TrackCommand::Pause { at: When::Next })
        .expect("native stop");
    let mut stopped = rig.block(frame(0), 3.0);
    assert_eq!(stopped.len(), 1);
    let mut receipt = stopped.pop().expect("native stop receipt");
    assert_eq!(receipt.seq, seq);
    assert!(matches!(receipt.outcome, Outcome::Applied { at, .. } if at == frame(0)));
    assert!(receipt.batch.commands.iter().any(|part| matches!(part,
        DeckPart::Returned(Returned::Stopped { slot, resume: Some(mark) })
        if *slot == A && mark.lane.segment == SegmentId::FIRST && mark.position == Position::from_secs(3)
    )));
    if settled_first {
        assert!(
            matches!(rig.with_outbox(|out| track.settle(TrackReceipt::Deck {
            seq, outcome: &receipt.outcome, batch: &mut receipt.batch,
        }, out)).expect("live scope"), Settled::Applied { seq: answered, .. } if answered == seq)
        );
        assert_eq!(
            track.resume.map(|mark| mark.position),
            Some(Position::from_secs(3))
        );
    }
    if moved {
        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Seek {
                to: Position::from_secs(8),
            },
        )
        .expect("new segment admitted");
        assert_ne!(track.segment.id, SegmentId::FIRST);
        assert!(
            track.resume.is_none(),
            "a new segment retires the previous Stop's coordinates"
        );
    }
    if settled_first {
        let before = track.snapshot();
        assert!(matches!(
            rig.with_outbox(|out| track.settle(
                TrackReceipt::Deck {
                    seq,
                    outcome: &receipt.outcome,
                    batch: &mut receipt.batch,
                },
                out
            ))
            .expect("live scope"),
            Settled::Pending
        ));
        assert_eq!(track.snapshot().position, before.position);
        assert_eq!(track.snapshot().status, before.status);
        assert!(track.resume.is_none());
        return;
    }
    let position = Position::from_secs(if moved { 8 } else { 3 });
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            source: Some(AudioChunkInfo {
                segment: track.segment.id,
                media_origin: Some(Duration::ZERO),
                ..AudioChunkInfo::default()
            }),
            position: position.as_secs_f64(),
            mark: Some(SlotMark {
                session: frame(0),
                lane: LaneFrame {
                    segment: track.segment.id,
                    frame: 0,
                },
                position,
            }),
            ..SlotSnapshot::default()
        }],
        ..crate::DeckSnapshot::default()
    };
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig.deck.ring.scope(rig.deck.scope).expect("live scope");
    let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
    let mut batch = receipt.batch;
    assert!(matches!(track.settle(TrackReceipt::Deck {
        seq, outcome: &receipt.outcome, batch: &mut batch,
    }, &mut out), Settled::Applied { seq: answered, at } if answered == seq && at == frame(0)));
    assert_eq!(track.position, position);
    assert_eq!(track.status(), TrackStatus::Paused { at: position });
    assert_eq!(
        track.resume.map(|mark| mark.position),
        (!moved).then_some(position)
    );
    assert!(matches!(
        track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &receipt.outcome,
                batch: &mut batch,
            },
            &mut out
        ),
        Settled::Pending
    ));
}

#[kithara::test]
async fn detaching_a_member_withdraws_its_preparation() {
    let mut rig = rig();
    let (mut track, _inbox) = loaded(&mut rig, A, "track").await;
    track.segment.ready = false;
    assert_eq!(
        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Play {
                at: When::At(frame(64)),
            }
        ),
        None
    );
    assert_eq!(track.play, Some(When::At(frame(64))));
    command_at_zero(&mut track, &mut rig, TrackCommand::Release);
    let mut receipts = rig.block(frame(0), 0.0);
    assert_eq!(receipts.len(), 1);
    assert!(matches!(
        settle(&mut track, &mut rig, &mut receipts).as_slice(),
        [Settled::Applied { .. }]
    ));
    assert_eq!(track.status(), TrackStatus::Released);
    assert!(track.play.is_none());
    assert!(!track.segment.ready);
    assert!(track.playback_commands.is_empty());
    assert_eq!(rig.deck.mixer.held(A), None);
    assert!(matches!(
        settle(&mut track, &mut rig, &mut receipts).as_slice(),
        [Settled::Pending]
    ));
    rig.with_outbox(|out| track.tick(frame(64), out))
        .expect("live scope");
    assert!(rig.block(frame(64), 0.0).is_empty());
    assert_eq!(track.status(), TrackStatus::Released);
}

#[kithara::test]
async fn an_evicting_track_takes_the_slot_over_on_its_frame() {
    let mut rig = rig();
    let (mut old, _) = loaded(&mut rig, A, "old").await;
    rig.with_outbox(|out| old.apply(TrackCommand::Play { at: When::Next }, out))
        .expect("live deck scope")
        .expect("the deck has room");
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut old, &mut rig, &mut receipts);

    let mut new = unseated_track();
    let wanted = load(&mut new, &mut rig, Position::ZERO);

    let opened = opened_fixture(&mut rig, "new").await;
    let receipt = rig.open(Ok(opened)).expect("one open");
    assert_eq!(
        receipt.seq(),
        wanted,
        "the replacement answers its own load"
    );
    rig.with_outbox(|out| new.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");
    let old_receiver = std::ptr::from_ref(rig.deck.mixer.receiver(A).expect("original PCM"));
    assert_eq!(rig.deck.mixer.held(A), Some(old.item));
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            source: Some(AudioChunkInfo {
                media_origin: Some(Duration::ZERO),
                ..AudioChunkInfo::default()
            }),
            state: SlotState::Playing,
            ..Default::default()
        }],
        ..Default::default()
    };
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let seq = {
        let mut scope = rig
            .deck
            .ring
            .scope(rig.deck.scope)
            .expect("live deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        let at = When::At(frame(1_024));
        let result = out.together_owned(at, |out| {
            new.apply(TrackCommand::Seat { slot: A, at }, out)?;
            new.apply(
                TrackCommand::Fade {
                    at,
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::In,
                },
                out,
            )?;
            Ok(())
        });
        match result {
            Ok(((), Some(seq))) => {
                new.finish_group(Ok(seq));
                seq
            }
            Ok(((), None)) => panic!("the replacement sends one group"),
            Err((error, mut parts)) => {
                new.finish_group(Err(&mut parts));
                panic!("the replacement group was refused: {error}");
            }
        }
    };
    assert_eq!(
        rig.deck.mixer.held(A),
        Some(old.item),
        "the replace waits for its frame"
    );

    let mut receipts = rig.block(frame(1_024), 0.0);
    settle(&mut old, &mut rig, &mut receipts);
    let settled = settle(&mut new, &mut rig, &mut receipts);

    assert!(
        matches!(
            receipts[0].batch().commands.as_slice(),
            [
                DeckPart::Returned(Returned::Pcm { slot, pcm, packet: None }),
                DeckPart::Start { slot: started, fade: Fade::Crossfade(_) },
            ] if *slot == A && std::ptr::eq(pcm.as_ref(), old_receiver) && *started == A
        ),
        "{:?}",
        receipts[0].batch().commands
    );
    assert!(
        matches!(settled.as_slice(), [Settled::Applied { seq: answered, at }] if *answered == seq && *at == frame(1_024)),
        "the replace answers the group: {settled:?}"
    );
    assert_eq!(rig.deck.mixer.held(A), Some(new.item));
    assert_eq!(old.snapshot().status, TrackStatus::Released);
    assert_eq!(
        new.snapshot().status,
        TrackStatus::Playing {
            since: frame(1_024)
        }
    );
    assert!(matches!(
        settle(&mut new, &mut rig, &mut receipts).as_slice(),
        [Settled::Pending]
    ));
    assert_eq!(
        new.snapshot().status,
        TrackStatus::Playing {
            since: frame(1_024)
        }
    );
    assert!(
        new.lane.sender().is_some(),
        "replaying the attachment cannot retire its new consumer"
    );
}

#[kithara::test]
#[case::released_replacement_before_its_frame(false, false)]
#[case::released_replacement_the_deck_already_applied(true, false)]
#[case::parked_repeat(false, true)]
async fn superseding_a_scheduled_batch_leaves_the_slot_sounding_as_it_was(
    #[case] applied: bool,
    #[case] repeat: bool,
) {
    let mut rig = rig();
    let (mut old, mut lane) = loaded(&mut rig, A, "old").await;
    rig.with_outbox(|out| old.apply(TrackCommand::Play { at: When::Next }, out))
        .expect("deck scope")
        .expect("start");
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut old, &mut rig, &mut receipts);
    if repeat {
        let original = old.segment.id;
        let seq = rig
            .with_outbox(|out| old.apply(TrackCommand::PlayAfter { track: A }, out))
            .expect("deck scope")
            .expect("repeat")
            .expect("parked batch");
        rig.with_outbox(|out| old.apply(TrackCommand::Supersede, out))
            .expect("deck scope")
            .expect("supersede");
        assert!(
            matches!(
                rig.with_outbox(|out| old.apply(TrackCommand::Seek { to: Position::ZERO }, out,))
                    .expect("deck scope"),
                Err(PlayError::NotReady)
            ),
            "a pending supersession retains the lane credit needed to restore its segment"
        );
        let mut receipts = rig.block(frame(0), 0.0);
        assert!(receipts.iter().any(|receipt| receipt.seq == seq
            && matches!(receipt.outcome, Outcome::Rejected(Rejection::Stale))));
        assert!(
            settle(&mut old, &mut rig, &mut receipts)
                .iter()
                .all(|settled| matches!(settled, Settled::Pending))
        );
        assert_eq!(old.segment.id, original);
        lane.drain();
        let mut restored = false;
        while let Some(due) = lane.next_due(LaneFrame::default(), 1) {
            restored |= due.commands().iter().any(
                |command| matches!(command, LaneCommand::Segment { id, .. } if *id == original),
            );
            due.apply(lane_applied(None, Some(original)));
        }
        assert!(restored, "supersession restores the lane's segment too");
        rig.with_outbox(|out| old.tick(frame(64), out))
            .expect("deck scope");
        let mut receipts = rig.block(frame(64), 0.0);
        assert!(!receipts.iter().any(|receipt| {
            receipt
                .batch
                .commands
                .iter()
                .any(|part| matches!(part, DeckPart::Adopt { .. }))
        }));
        settle(&mut old, &mut rig, &mut receipts);
        assert_eq!(rig.mixer.held(A), Some(old.item));
        assert!(matches!(old.snapshot().status, TrackStatus::Playing { .. }));
        let mut receipts = rig.end(A, frame(1_024));
        assert!(!receipts.iter().any(|receipt| {
            receipt
                .batch
                .commands
                .iter()
                .any(|part| matches!(part, DeckPart::Adopt { .. }))
        }));
        settle(&mut old, &mut rig, &mut receipts);
        rig.mixer
            .report(DeckEvent::Ended {
                slot: A,
                at: frame(1_024),
            })
            .expect("event ring");
        let event = rig.events.drain().next().expect("Ended event");
        assert!(matches!(event, DeckEvent::Ended { slot: A, .. }));
        rig.with_outbox(|out| old.settle(TrackReceipt::Event(event), out))
            .expect("deck scope");
        assert!(matches!(old.snapshot().status, TrackStatus::Ended { .. }));
        rig.with_outbox(|out| {
            old.apply(
                TrackCommand::Configure(TrackSettingsChange::Speed(1.25), When::Next),
                out,
            )
        })
        .expect("deck scope")
        .expect("configuration after cancellation is ready and timely");
        return;
    }
    let mut new = unseated_track();
    let wanted = load(&mut new, &mut rig, Position::ZERO);

    let opened = opened_fixture(&mut rig, "new").await;
    let receipt = rig.open(Ok(opened)).expect("replacement load");
    assert_eq!(
        receipt.seq(),
        wanted,
        "the replacement answers its own load"
    );
    rig.with_outbox(|out| new.settle(TrackReceipt::Loaded(receipt), out))
        .expect("deck scope");
    let output = mock::output(None).get();
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            source: Some(AudioChunkInfo {
                media_origin: Some(Duration::ZERO),
                ..AudioChunkInfo::default()
            }),
            state: SlotState::Playing,
            ..Default::default()
        }],
        ..Default::default()
    };
    let seq = {
        let mut scope = rig.deck.ring.scope(rig.deck.scope).expect("deck scope");
        let planned_tempo = mock::planned_tempo();
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(crate::DeckPass {
            mix: DeckMixSettings::default(),
            suspended: false,
            now: frame(0),
            delivery: FrameCount::new(0),
            deck_delivery: FrameCount::new(0),
            output: &output,
            deck: &deck,
            tempo_revision: None,
            planned_tempo: &planned_tempo,
        });
        let at = When::At(frame(1_024));
        let (_, seq) = out
            .together(at, |out| {
                new.apply(TrackCommand::Seat { slot: A, at }, out)?;
                new.apply(
                    TrackCommand::Fade {
                        at,
                        envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                        dir: FadeDir::In,
                    },
                    out,
                )?;
                Ok(())
            })
            .expect("replacement group");
        let seq = seq.expect("group sequence");
        new.finish_group(Ok(seq));
        seq
    };
    let mut receipts = if applied {
        rig.block(frame(1_024), 0.0)
    } else {
        Vec::new()
    };
    rig.with_outbox(|out| new.apply(TrackCommand::Release, out))
        .expect("deck scope")
        .expect("release replacement");
    receipts.extend(rig.block(frame(if applied { 1_088 } else { 64 }), 0.0));
    assert!(!receipts.iter().any(|receipt| {
        receipt
            .batch
            .commands
            .iter()
            .any(|part| matches!(part, DeckPart::Detach { .. }))
    }));
    let settled = settle(&mut new, &mut rig, &mut receipts);
    if applied {
        assert!(settled.iter().any(
            |settled| matches!(settled, Settled::Applied { seq: answer, .. } if *answer == seq)
        ));
        rig.with_outbox(|out| new.tick(frame(1_152), out))
            .expect("deck scope");
        let mut receipts = rig.block(frame(1_152), 0.0);
        settle(&mut new, &mut rig, &mut receipts);
        assert_eq!(rig.mixer.held(A), None);
    } else {
        assert!(settled.iter().any(|settled| matches!(settled,
            Settled::Rejected { seq: answer, reason: Rejection::Stale } if *answer == seq)));
        rig.block(frame(1_024), 0.0);
        assert_eq!(rig.mixer.held(A), Some(old.item));
        assert!(matches!(old.snapshot().status, TrackStatus::Playing { .. }));
    }
    assert_eq!(new.snapshot().status, TrackStatus::Released);
}

pub(super) fn with_mixer<R>(
    mixer: &mut mock::MixerRig,
    dispatcher: &mut Sender<DispatcherProtocol<ResourceLoad>>,
    now: SessionFrame,
    run: impl FnOnce(&mut Outbox<'_>) -> R,
) -> R {
    let output = mock::output(None).get();
    let deck = mixer.ends.snapshot.read();
    let mut scope = mixer.ring.scope(mixer.scope).expect("live mixer scope");
    let planned_tempo = mock::planned_tempo();
    let mut out = Outbox::new(&mut scope, dispatcher).in_pass(crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now,
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck,
        tempo_revision: None,
        planned_tempo: &planned_tempo,
    });
    run(&mut out)
}

fn repeat_wav_load(
    dir: &TestTempDir,
    frames: usize,
) -> (crate::PlayWorker<TestPools>, ResourceLoad) {
    let path = dir.path().join("repeat.wav");
    let fixture = match frames {
        441 => kithara_test_fixtures::assets::fixed_constant_wav_cd_half_441(),
        66_150 => kithara_test_fixtures::assets::fixed_constant_wav_cd_half_66150(),
        44_100 => kithara_test_fixtures::assets::fixed_constant_wav_cd_half_44100(),
        _ => panic!("repeat case has no prepared {frames}-frame source"),
    };
    std::fs::write(&path, fixture.bytes()).expect("float WAV at the deck rate");
    let worker = crate::PlayWorker::new(crate::PlayWorkerConfig::builder(pools()).build());
    let config = ResourceConfig::for_src(ResourceSrc::Path(path))
        .store(AssetStore::builder(pools()).build())
        .host_sample_rate(mock::SAMPLE_RATE)
        .build();
    let config = mock::resource_audio(&config, worker.pools()).expect("file config");
    let futures::future::Either::Left(config) = config else {
        panic!("WAV source")
    };
    let item = mock::track_load(
        (
            config,
            crate::TrackConfig::builder()
                .block_on_underrun(true)
                .build(),
        ),
        Arc::from("repeat"),
        worker.clone(),
        mock::SAMPLE_RATE,
        |worker, audio, config, position, start, inbox| {
            Box::pin(async move { worker.load(audio, config, position, start, inbox).await })
        },
    );
    (worker, item)
}

#[kithara::test(tokio, timeout(Long))]
#[case::short(441)]
#[case::long(66_150)]
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn a_cancelled_repeat_reaches_its_original_end(#[case] frames: usize) {
    use kithara_render::rt::StreamShape;

    let dir = TestTempDir::new();
    let (worker, item) = repeat_wav_load(&dir, frames);
    let (mut dispatcher, inbox) = channel(ChannelConfig::builder().build());
    let driver = worker
        .start_dispatcher(inbox)
        .expect("the worker owns its dispatcher");
    let shape = StreamShape::new(
        NonZeroU32::new(64).expect("block frames"),
        mock::SAMPLE_RATE,
    );
    let mut mixer =
        mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools()).expect("real mixer");
    let mut track = track(A);
    with_mixer(&mut mixer, &mut dispatcher, frame(0), |out| {
        track.apply(
            TrackCommand::Load {
                item,
                position: Position::ZERO,
            },
            out,
        )
    })
    .expect("load");
    let receipt = {
        // WHY: The repeat source is prepared by an uncounted real worker.
        let _real_io = kithara_platform::flash::real_io();
        let deadline = kithara_platform::time::WallInstant::now() + Duration::from_secs(5);
        loop {
            hang_tick!("waiting for the repeat lane to open".to_owned());
            if let Some(receipt) = dispatcher.receipts().next() {
                hang_reset!();
                break receipt;
            }
            assert!(
                kithara_platform::time::WallInstant::now() < deadline,
                "real lane opens"
            );
            kithara_platform::tokio::task::yield_now().await;
        }
    };
    with_mixer(&mut mixer, &mut dispatcher, frame(0), |out| {
        track.settle(TrackReceipt::Loaded(receipt), out)
    });
    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer.block(frame(0), [left, right]).expect("attach block");
    settle_mixer(&mut track, &mut mixer, &mut dispatcher, frame(0));
    with_mixer(&mut mixer, &mut dispatcher, frame(64), |out| {
        track.apply(TrackCommand::Play { at: When::Next }, out)
    })
    .expect("play");
    let [left, right] = &mut pcm;
    mixer.block(frame(64), [left, right]).expect("start block");
    settle_mixer(&mut track, &mut mixer, &mut dispatcher, frame(64));
    let original = track.segment.id;
    with_mixer(&mut mixer, &mut dispatcher, frame(128), |out| {
        track.apply(TrackCommand::PlayAfter { track: A }, out)
    })
    .expect("park repeat");
    {
        // WHY: The repeat epoch's PCM is produced outside Flash's task count.
        let _real_io = kithara_platform::flash::real_io();
        let deadline = kithara_platform::time::WallInstant::now() + Duration::from_secs(5);
        while frames == 441 && !track.segment.ready {
            hang_tick!(format!(
                "waiting for repeated segment {:?}",
                track.segment.id
            ));
            track.settle_lane();
            assert!(
                kithara_platform::time::WallInstant::now() < deadline,
                "lane switches to the repeated segment"
            );
            kithara_platform::tokio::task::yield_now().await;
        }
    }
    hang_reset!();
    kithara_platform::time::sleep(Duration::from_millis(10)).await;
    with_mixer(&mut mixer, &mut dispatcher, frame(128), |out| {
        track.apply(TrackCommand::Supersede, out)
    })
    .expect("cancel parked repeat");
    let mut ended = false;
    let blocks = frames.div_ceil(64) + 32;
    let mut tail_audible = false;
    for block in 2..blocks {
        hang_tick!(format!(
            "repeat: rendering original tail block {block}/{blocks}"
        ));
        let at = frame(i64::try_from(block * 64).expect("test frame"));
        let [left, right] = &mut pcm;
        mixer.block(at, [left, right]).expect("original tail block");
        settle_mixer(&mut track, &mut mixer, &mut dispatcher, at);
        let snapshot = mixer.ends.snapshot.read();
        assert!(
            snapshot.slots[0]
                .mark
                .is_none_or(|mark| mark.lane.segment == original),
            "the mixer never adopts the repeated segment"
        );
        if ended {
            assert!(
                pcm.iter().flatten().all(|sample| *sample == 0.0),
                "no frame of the repeat is heard"
            );
        }
        if frames > 441 && block * 64 >= frames - 4_410 && block * 64 < frames - 128 {
            tail_audible |= pcm.iter().flatten().any(|sample| *sample > 0.4);
        }
        for event in mixer.ends.events.drain().collect::<Vec<_>>() {
            ended |= matches!(event, DeckEvent::Ended { slot: A, .. });
            with_mixer(&mut mixer, &mut dispatcher, at, |out| {
                track.settle(TrackReceipt::Event(event), out)
            });
        }
        kithara_platform::time::sleep(Duration::from_millis(1)).await;
        hang_reset!();
    }
    assert!(ended, "the original segment publishes Ended");
    assert!(matches!(track.snapshot().status, TrackStatus::Ended { .. }));
    assert_eq!(track.segment.id, original);
    assert!(
        frames == 441 || tail_audible,
        "cancellation retains the original unread tail"
    );
    with_mixer(&mut mixer, &mut dispatcher, frame(2_048), |out| {
        track.apply(
            TrackCommand::Configure(TrackSettingsChange::Speed(1.25), When::Next),
            out,
        )
    })
    .expect("Configure after supersession is neither NotReady nor Late");
    let next_segment = track.issued_segment.next();
    with_mixer(&mut mixer, &mut dispatcher, frame(2_048), |out| {
        track.apply(TrackCommand::Seek { to: Position::ZERO }, out)
    })
    .expect("a later seek remains admissible");
    assert_eq!(
        track.segment.id, next_segment,
        "a cancelled segment's buffered PCM is never adopted by a later seek"
    );
    assert_ne!(track.segment.id, original.next());
    drop(driver);
}

#[kithara::hang_watchdog]
pub(super) fn settle_mixer(
    track: &mut Track,
    mixer: &mut mock::MixerRig,
    dispatcher: &mut Sender<DispatcherProtocol<ResourceLoad>>,
    now: SessionFrame,
) {
    while let Some(receipt) = mixer.ring.receipt() {
        hang_tick!();
        hang_reset!();
        let kithara_command::ScopedReceipt::Scope(_, receipt) = receipt else {
            continue;
        };
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        with_mixer(mixer, dispatcher, now, |out| {
            track.settle(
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

#[kithara::test]
async fn a_track_whose_slot_faded_out_reports_it() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "track").await;

    rig.with_outbox(|out| {
        track.settle(
            TrackReceipt::Event(DeckEvent::Faded {
                slot: A,
                at: frame(2_048),
            }),
            out,
        )
    })
    .expect("live deck scope");

    assert_eq!(
        track.snapshot().status,
        TrackStatus::Faded { at: frame(2_048) }
    );
}

#[kithara::test]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn a_load_the_deck_has_no_room_for_leaves_the_lane_untouched() {
    let mut rig = rig();
    {
        let deck = &mut rig.deck;
        let mut scope = deck.ring.scope(deck.scope).expect("live deck scope");
        let error = loop {
            hang_tick!();
            if let Err(error) = scope.send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: Vec::new(),
                },
            ) {
                hang_reset!();
                break error;
            }
        };
        assert!(matches!(error, SendError::Full(_)), "{error:?}");
    }
    let (sender, mut inbox) = lane();
    let mut track = track(A);
    let seq = load(&mut track, &mut rig, Position::ZERO);
    replace_lane_sender(&mut track.lane, sender);
    let opened = opened_fixture(&mut rig, "track").await;
    let receipt = rig.open(Ok(opened)).expect("one open");

    let settled = rig
        .with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::Configure(TrackSettingsChange::Speed(2.0), When::Next),
            out,
        )
    })
    .expect("live deck scope")
    .expect("a valid speed");

    assert!(
        matches!(
            settled,
            Settled::Rejected { seq: answered, reason: Rejection::Refused(PlayError::Full("deck")) }
                if answered == seq
        ),
        "{settled:?}"
    );
    assert_eq!(track.snapshot().status, TrackStatus::Idle);
    let commands = lane_commands(&mut inbox);
    assert!(commands.is_empty(), "{commands:?}");
    let (mut prepared, mut inbox) = prepared_track();
    let before = prepared.snapshot();
    let segment = prepared.segment.id;
    assert!(matches!(
        in_pass(&mut rig, frame(0), |out| prepared.admit(
            TrackSettingsChange::Speed(2.0),
            When::Next,
            out,
        )),
        Err(PlayError::Full("deck"))
    ));
    assert!(matches!(
        in_pass(&mut rig, frame(0), |out| prepared.apply(
            TrackCommand::Configure(TrackSettingsChange::Speed(2.0), When::Next),
            out,
        )),
        Err(PlayError::Full("deck"))
    ));
    assert_eq!(prepared.segment.id, segment);
    assert_eq!(prepared.snapshot().position, before.position);
    assert_eq!(prepared.snapshot().status, before.status);
    assert_eq!(prepared.snapshot().speed, before.speed);
    assert!(prepared.segment.ready);
    assert_eq!(prepared.segment.id, segment);
    assert!(prepared.adoptions.inflight.is_empty());
    assert!(lane_commands(&mut inbox).is_empty());
    assert_eq!(
        in_pass(&mut rig, frame(0), |out| prepared.admit(
            TrackSettingsChange::Speed(1.0),
            When::Next,
            out,
        ))
        .expect("full deck permits an unchanged scalar"),
        None
    );
}

#[kithara::test]
async fn a_loaded_track_sends_each_change_to_its_lane() {
    let mut rig = rig();
    let (mut track, mut inbox) = loaded(&mut rig, A, "track").await;

    let sent = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Configure(TrackSettingsChange::Speed(2.0), When::Next),
                out,
            )
        })
        .expect("live deck scope")
        .expect("a valid speed");

    assert!(sent.is_some());
    let segment = track.segment.id;
    assert_ne!(segment, SegmentId::FIRST);
    assert!(!track.segment.ready);
    assert_eq!(track.entry(crate::Bound::AtOrAfter(frame(128))), None);
    inbox.drain();
    let due = inbox
        .next_due(LaneFrame { segment, frame: 0 }, 1)
        .expect("quiet native segment");
    let commands = due.commands();
    assert!(
        matches!(
            commands,
            [LaneCommand::Segment { id, from, speed: SpeedCurve::Constant(changed) }]
                if *id == segment && from.is_zero() && *changed == 2.0
        ),
        "{commands:?}"
    );
    assert!(
        (track.snapshot().speed - 2.0).abs() < f32::EPSILON,
        "the segment the lane starts from states its speed"
    );
    due.apply(lane_applied(None, Some(segment)));
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("live deck scope");
    assert!((track.snapshot().speed - 2.0).abs() < f32::EPSILON);
    assert!(track.segment.ready);
    assert_eq!(track.segment.id, segment);
    assert_eq!(track.prepared_speed(), Some(&SpeedCurve::Constant(2.0)));
    for curve in [
        SpeedCurve::Ramp {
            to: 1.5,
            frames: std::num::NonZeroU64::new(128).expect("ramp"),
        },
        SpeedCurve::Approach(
            kithara_signal::ExponentialApproach::new(1.0, 1.5, 220.5).expect("approach"),
        ),
    ] {
        let (mut track, mut inbox) = prepared_track();
        track.extent.media_origin = Some(Duration::from_millis(576));
        assert_eq!(
            in_pass(&mut rig, frame(0), |out| track.admit(
                TrackSettingsChange::Speed(1.5),
                When::Next,
                out
            ))
            .expect("quiet admission"),
            Some(1),
        );
        in_pass(&mut rig, frame(0), |out| {
            track.apply(
                TrackCommand::SetSpeed {
                    speed: curve.clone(),
                    at: When::Next,
                },
                out,
            )
        })
        .expect("quiet curve");
        let segment = track.segment.id;
        inbox.drain();
        let due = inbox
            .next_due(LaneFrame { segment, frame: 0 }, 1)
            .expect("quiet native curve");
        if matches!(curve, SpeedCurve::Ramp { .. }) {
            assert!(
                matches!(due.commands(), [LaneCommand::SetSpeed(SpeedCurve::Constant(1.0)), LaneCommand::Segment { id, from, speed }]
                if *id == segment && from.is_zero() && *speed == curve)
            );
        } else {
            assert!(
                matches!(due.commands(), [LaneCommand::Segment { id, from, speed }]
                if *id == segment && from.is_zero() && *speed == curve)
            );
        }
        assert!(!track.segment.ready);
        assert_eq!(track.prepared_speed(), Some(&curve));
        assert_eq!(track.snapshot().speed, 1.0);
        due.apply(lane_applied(None, Some(segment)));
    }
}

#[kithara::test]
fn full_notification_ring_retries_latest_effective_rate_once() {
    let mut rig = rig();
    let (mut track, _) = prepared_track();
    track.status = TrackStatus::Playing { since: frame(0) };
    let (sender, mut inbox) = channel(
        ChannelConfig::builder()
            .capacity(std::num::NonZeroUsize::new(2).expect("two outstanding rates"))
            .targets(1)
            .build(),
    );
    replace_lane_sender(&mut track.lane, sender);
    let first = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(TrackSettingsChange::Speed(1.25), When::Next),
    )
    .expect("first rate is admitted");
    let latest = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(TrackSettingsChange::Speed(1.5), When::Next),
    )
    .expect("latest rate is admitted");
    let commands = lane_commands(&mut inbox);
    assert!(
        matches!(commands.as_slice(), [LaneCommand::SetSpeed(SpeedCurve::Constant(first)),
        LaneCommand::SetSpeed(SpeedCurve::Constant(latest))] if *first == 1.25 && *latest == 1.5)
    );
    assert_ne!(first, latest);
    assert_eq!(track.lane.sender().expect("lane").available(), 0);
    assert_eq!(track.projected().speed(), 1.5);
    assert_eq!(track.snapshot().speed, 1.0);
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("owner takes the reserved replies");
    assert_eq!(track.snapshot().speed, 1.5);
    assert_eq!(track.lane.sender().expect("lane").available(), 2);
    assert!(
        track
            .lane
            .sender_mut()
            .expect("lane")
            .receipts()
            .next()
            .is_none()
    );
    assert_eq!(
        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Configure(TrackSettingsChange::Speed(1.5), When::Next)
        ),
        None
    );
    assert!(lane_commands(&mut inbox).is_empty());
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("unchanged rate owner pass");
    assert_eq!(track.snapshot().speed, 1.5);
    assert!(
        track
            .lane
            .sender_mut()
            .expect("lane")
            .receipts()
            .next()
            .is_none()
    );
}

#[kithara::test]
async fn an_unchanged_speed_target_still_cancels_a_ramp() {
    for sounding in [false, true] {
        let mut rig = rig();
        let (mut track, mut inbox) = loaded(&mut rig, A, "ramp-cancellation").await;
        if sounding {
            command_at_zero(&mut track, &mut rig, TrackCommand::Play { at: When::Next });
            let mut receipts = rig.block(frame(0), 0.0);
            settle(&mut track, &mut rig, &mut receipts);
            assert!(matches!(track.status, TrackStatus::Playing { .. }));
        }
        let curve = SpeedCurve::Ramp {
            to: 1.5,
            frames: std::num::NonZeroU64::new(128).expect("ramp frames"),
        };
        assert!(
            command_at_zero(
                &mut track,
                &mut rig,
                TrackCommand::SetSpeed {
                    speed: curve.clone(),
                    at: When::Next,
                }
            )
            .is_some()
        );
        let segment = track.segment.id;
        inbox.drain();
        let due = inbox
            .next_due(LaneFrame { segment, frame: 0 }, 1)
            .expect("native ramp");
        if sounding {
            assert!(matches!(
                due.commands(),
                [LaneCommand::SetSpeed(SpeedCurve::Ramp { .. })]
            ));
        } else {
            assert!(
                matches!(due.commands(), [LaneCommand::SetSpeed(SpeedCurve::Constant(1.0)), LaneCommand::Segment { id, from, speed }]
                if *id == segment && from.is_zero() && *speed == curve)
            );
            assert!(!track.segment.ready);
            assert_eq!(track.entry(crate::Bound::AtOrAfter(frame(128))), None);
        }
        assert_eq!(track.snapshot().speed, 1.0);
        due.apply(lane_applied(None, (!sounding).then_some(segment)));
        rig.with_outbox(|out| track.tick(frame(0), out))
            .expect("ramp applies");
        assert_eq!(
            track.snapshot().speed,
            if sounding { 1.5 } else { 1.0 },
            "a silent segment holds the start of its ramp, a sounding one has played through it"
        );
        assert!(
            command_at_zero(
                &mut track,
                &mut rig,
                TrackCommand::Configure(TrackSettingsChange::Speed(1.5), When::Next),
            )
            .is_some()
        );
        let replacement = track.segment.id;
        inbox.drain();
        let due = inbox
            .next_due(
                LaneFrame {
                    segment: replacement,
                    frame: 0,
                },
                1,
            )
            .expect("constant cancellation");
        if sounding {
            assert_eq!(replacement, segment);
            assert!(
                matches!(due.commands(), [LaneCommand::SetSpeed(SpeedCurve::Constant(speed))]
                if *speed == 1.5)
            );
        } else {
            assert_eq!(replacement, segment.next());
            assert!(
                matches!(due.commands(), [LaneCommand::Segment { id, from, speed: SpeedCurve::Constant(speed) }]
                if *id == replacement && from.is_zero() && *speed == 1.5)
            );
            assert!(!track.segment.ready);
        }
        due.apply(lane_applied(None, (!sounding).then_some(replacement)));
        rig.with_outbox(|out| track.tick(frame(0), out))
            .expect("cancellation applies");
        assert_eq!(track.snapshot().speed, 1.5);
        assert_eq!(
            in_pass(&mut rig, frame(0), |out| track.admit(
                TrackSettingsChange::Speed(1.5),
                When::Next,
                out,
            ))
            .expect("unchanged steady speed"),
            None
        );
        if !sounding {
            assert!(track.segment.ready);
            assert_eq!(track.segment.id, replacement);
            assert_eq!(track.prepared_speed(), Some(&SpeedCurve::Constant(1.5)));
            command_at_zero(
                &mut track,
                &mut rig,
                TrackCommand::SetSpeed {
                    speed: SpeedCurve::Ramp {
                        to: 1.75,
                        frames: std::num::NonZeroU64::new(128).expect("ramp frames"),
                    },
                    at: When::Next,
                },
            )
            .expect("quiet rejected preparation");
            let seq = track
                .lane_commands
                .operations()
                .last()
                .expect("native preparation")
                .seq;
            inbox.drain();
            let due = inbox
                .next_due(
                    LaneFrame {
                        segment: track.segment.id,
                        frame: 0,
                    },
                    1,
                )
                .expect("seeded preparation batch");
            assert!(matches!(
                due.commands(),
                [
                    LaneCommand::SetSpeed(SpeedCurve::Constant(1.5)),
                    LaneCommand::Segment { .. }
                ]
            ));
            drop(due);
            track.settle_lane();
            assert_eq!(track.snapshot().speed, 1.5);
            assert!(!track.segment.ready);
            assert!(
                track
                    .lane_commands
                    .operations()
                    .iter()
                    .all(|operation| operation.seq != seq)
            );
            assert_eq!(
                track.segment.request_verdict(),
                Some(Err(Rejection::Unanswered))
            );
            let receipt = std::iter::from_fn(|| track.lane_receipt()).find(|receipt| {
                matches!(receipt, Settled::Applied { seq: answered, .. } | Settled::Rejected { seq: answered, .. } if *answered == seq)
            });
            assert!(
                matches!(receipt, Some(Settled::Rejected { seq: answered, reason: Rejection::Unanswered }) if answered == seq)
            );
        }
    }
    #[cfg(any(
        feature = "stretch-glide",
        feature = "stretch-signalsmith",
        feature = "stretch-bungee"
    ))]
    media_time::assert_quiet_curve_source_span_projection();
}

#[kithara::test]
#[case::silent(false)]
#[case::loaded(true)]
fn a_change_at_a_frame_is_refused_as_untimed(#[case] attached: bool) {
    let mut rig = rig();
    let (mut track, mut inbox) = if attached {
        prepared_track()
    } else {
        (track(A), lane().1)
    };

    let refused = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Configure(
                    TrackSettingsChange::Controls(WarpControlsChange::Pitch(Pitch::HELD)),
                    When::At(frame(4_096)),
                ),
                out,
            )
        })
        .expect("live deck scope");

    assert!(matches!(refused, Err(PlayError::Untimed)), "{refused:?}");
    assert!(lane_commands(&mut inbox).is_empty());
    assert!(!track.snapshot().status.eq(&TrackStatus::Released));
    let refused = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Configure(TrackSettingsChange::Speed(2.0), When::At(frame(4_096))),
                out,
            )
        })
        .expect("live scope");
    assert!(matches!(refused, Err(PlayError::Untimed)));
    assert!(lane_commands(&mut inbox).is_empty());
}

#[kithara::test]
async fn an_unconsumed_pending_speed_load_keeps_its_exact_content_entry() {
    let mut rig = rig();
    let mut track = track(A);
    let position = Position::from_millis(500);
    let origin = Position::from_millis(12);
    let raw = Position::from_nanos(512_009_070);
    load(&mut track, &mut rig, position);
    let (sender, mut inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    let curve = SpeedCurve::Ramp {
        to: 2.0,
        frames: std::num::NonZeroU64::new(128).expect("native ramp"),
    };
    assert!(
        in_pass(&mut rig, frame(0), |out| track.apply(
            TrackCommand::SetSpeed {
                speed: curve.clone(),
                at: When::Next,
            },
            out,
        ))
        .expect("pending load speed")
        .is_none()
    );

    let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("native rate"));
    let mut packets = kithara_render::mock::PacketRing::with_origin(
        spec,
        Position::from_secs(162) - position,
        1,
        origin,
    );
    let mut pcm = kithara_render::mock::chunk(spec, SegmentId::FIRST, 0, 22_580, &[0.5; 1024]);
    pcm.meta.timestamp = raw;
    pcm.meta.end_timestamp = raw + spec.duration_for(512).expect("PCM interval");
    pcm.meta.media_origin = Some(origin);
    pcm.meta.visible_origin = Some(position + origin);
    packets.push(kithara_render::PcmPacket::Chunk(Box::new(pcm)));
    let mut opened = opened_fixture(&mut rig, "pending-speed-entry").await;
    opened.opened.pcm = Box::new(packets.receiver.take().expect("initial PCM receiver"));
    opened.opened.playhead = packets.playhead();
    let mut source = opened.opened.pcm.next_chunk_info().expect("first PCM");
    assert_eq!(source.timestamp, raw);
    assert_ne!(raw - origin, position);
    let (receipt, requested) = open_at_position(&mut rig, opened);
    assert_eq!(requested, position);
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("initial load receipt");
    let segment = track.segment.id;
    assert_ne!(segment, SegmentId::FIRST);
    inbox.drain();
    let due = inbox
        .next_due(LaneFrame { segment, frame: 0 }, 1)
        .expect("pending initial speed");
    assert!(matches!(due.commands(),
        [LaneCommand::SetSpeed(_), LaneCommand::Segment { id, from, speed }]
        if *id == segment && *from == raw && *speed == curve));
    source.segment = segment;
    due.apply(lane_applied(Some(source), Some(segment)));
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("initial readiness receipt");
    assert_eq!(
        track.snapshot().position,
        position,
        "readiness consumes no PCM"
    );

    let attached = answer_next(&mut rig, Ok(()));
    assert!(matches!(
        answer_track(&mut track, &mut rig, attached),
        Settled::Applied { .. }
    ));
    let mark = SlotMark {
        session: frame(0),
        lane: LaneFrame { segment, frame: 0 },
        position: raw,
    };
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            source: Some(source),
            position: raw.as_secs_f64(),
            mark: Some(mark),
            ..SlotSnapshot::default()
        }],
        ..crate::DeckSnapshot::default()
    };
    let output = mock::output(None).get();
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let stop = {
        let mut scope = rig.deck.ring.scope(rig.deck.scope).expect("live scope");
        let mut out = Outbox::new(&mut scope, &mut rig.deck.dispatcher).in_pass(pass);
        track.tick(frame(0), &mut out);
        assert_eq!(
            track.snapshot().position,
            position,
            "frame zero consumes no PCM"
        );
        track
            .apply(TrackCommand::Pause { at: When::Next }, &mut out)
            .expect("initial Stop")
            .expect("native Stop sequence")
    };
    let receipt = answer_next(&mut rig, Ok(()));
    assert_eq!(receipt.seq(), stop);
    let (outcome, mut batch) = receipt.into();
    assert!(matches!(
        batch.commands.as_slice(),
        [DeckPart::Stop { slot: A, .. }]
    ));
    batch.commands[0] = DeckPart::Returned(Returned::Stopped {
        slot: A,
        resume: Some(mark),
    });
    let stopped = rig
        .with_outbox(|out| {
            track.settle(
                TrackReceipt::Deck {
                    seq: stop,
                    outcome: &outcome,
                    batch: &mut batch,
                },
                out,
            )
        })
        .expect("initial Stop receipt");
    assert!(matches!(stopped, Settled::Applied { .. }));
    assert_eq!(track.snapshot().position, position);
    assert_eq!(track.status(), TrackStatus::Paused { at: position });
    assert_eq!(track.resume.expect("raw resume").position, raw);

    for (command, expected, from) in [
        (
            TrackCommand::Configure(TrackSettingsChange::Speed(3.0), When::Next),
            position,
            raw,
        ),
        (
            TrackCommand::SetHostRate {
                rate: NonZeroU32::new(48_000).expect("host rate"),
            },
            position,
            raw,
        ),
        (
            TrackCommand::Seek {
                to: Position::from_secs(8),
            },
            Position::from_secs(8),
            origin + Position::from_secs(8),
        ),
    ] {
        let host_rate = matches!(&command, TrackCommand::SetHostRate { .. });
        rig.with_outbox(|out| track.apply(command, out))
            .expect("live scope")
            .expect("segment admission")
            .expect("native adoption");
        let segment = track.segment.id;
        inbox.drain();
        let due = inbox
            .next_due(LaneFrame { segment, frame: 0 }, 1)
            .expect("new segment");
        match due.commands() {
            [LaneCommand::Segment { from: actual, .. }] if !host_rate => assert_eq!(*actual, from),
            [LaneCommand::SetHostRate { id, rate }] if host_rate => {
                assert_eq!(*id, segment);
                assert_eq!(rate.get(), 48_000);
                assert_eq!(track.segment.origin, Some(from));
            }
            commands => panic!("unexpected segment commands: {commands:?}"),
        }
        due.apply(lane_applied(None, Some(segment)));
        rig.with_outbox(|out| track.tick(frame(0), out))
            .expect("native readiness");
        assert_eq!(track.snapshot().position, expected);
        assert_eq!(
            track.content_mark_position(SlotMark {
                session: frame(0),
                lane: LaneFrame { segment, frame: 0 },
                position: from,
            }),
            Some(expected)
        );
    }
}

#[kithara::test]
async fn a_change_before_the_load_applies_at_once_and_starts_the_lane_there() {
    let mut rig = rig();
    let mut track = track(A);

    let sent = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Configure(TrackSettingsChange::Speed(1.25), When::Next),
                out,
            )
        })
        .expect("live deck scope")
        .expect("a valid speed");

    assert!(sent.is_none(), "no lane to send to yet");
    assert!((track.snapshot().speed - 1.25).abs() < f32::EPSILON);
    let seq = load(&mut track, &mut rig, Position::ZERO);
    track.extent.media_origin = None;
    let (sender, mut inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    let curve = SpeedCurve::Ramp {
        to: 2.0,
        frames: std::num::NonZeroU64::new(128).expect("native ramp"),
    };
    let sent = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::SetSpeed {
                speed: curve.clone(),
                at: When::Next,
            },
            out,
        )
    })
    .expect("pending load speed");
    assert!(sent.is_none());
    assert_eq!(track.extent.media_origin, None);
    assert_eq!(track.snapshot().speed, 1.25);
    assert_eq!(track.projected().speed(), 2.0);
    assert!(track.snapshot().pending_lane);
    assert!(lane_commands(&mut inbox).is_empty());
    let opened = opened_fixture(&mut rig, "pending-speed").await;
    let native = opened
        .opened
        .pcm
        .next_chunk_info()
        .expect("real first PCM")
        .timestamp;
    let receipt = rig.open(Ok(opened)).expect("original load");
    assert_eq!(receipt.seq(), seq);
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("native load receipt");
    assert!(
        track
            .loading
            .as_ref()
            .expect("pending attachment")
            .speed
            .is_none()
    );
    let segment = track.segment.id;
    assert_ne!(segment, SegmentId::FIRST);
    assert!(!track.segment.ready);
    assert_eq!(track.snapshot().speed, 1.25);
    inbox.drain();
    let due = inbox
        .next_due(LaneFrame { segment, frame: 0 }, 1)
        .expect("deferred native speed");
    assert!(
        matches!(due.commands(), [LaneCommand::SetSpeed(SpeedCurve::Constant(1.25)), LaneCommand::Segment { id, from, speed }]
        if *id == segment && *from == native && *speed == curve)
    );
    due.apply(lane_applied(None, Some(segment)));
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("native speed receipt");
    assert_eq!(track.snapshot().speed, 1.25, "the ramp has only begun");
    assert!(track.segment.ready);
    assert_eq!(track.segment.id, segment);
    let attach = track
        .seat
        .attaching()
        .expect("Attach is in flight")
        .seq
        .expect("native Attach Seq");
    assert!(
        track
            .loading
            .as_ref()
            .expect("load custody")
            .opened
            .is_none()
    );
    let adopt = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(TrackSettingsChange::Speed(3.0), When::Next),
    )
    .expect("speed between Loaded and Attach");
    assert_ne!(adopt, attach);
    assert!(
        track
            .loading
            .as_ref()
            .expect("load custody")
            .speed
            .is_none()
    );
    assert_eq!(track.snapshot().speed, 3.0);
    assert_eq!(track.projected().speed(), 3.0);
    let latest = track.segment.id;
    assert_eq!(latest, segment.next());
    assert!(!track.segment.ready);
    inbox.drain();
    let due = inbox
        .next_due(
            LaneFrame {
                segment: latest,
                frame: 0,
            },
            1,
        )
        .expect("native speed after Loaded");
    assert!(
        matches!(due.commands(), [LaneCommand::Segment { id, from, speed: SpeedCurve::Constant(3.0) }]
        if *id == latest && *from == native)
    );
    due.apply(lane_applied(None, Some(latest)));
    let mut receipts = rig.block(frame(0), 0.0);
    assert!(receipts.iter().any(|receipt| receipt.seq == attach));
    assert!(receipts.iter().any(|receipt| receipt.seq == adopt));
    let settled = settle(&mut track, &mut rig, &mut receipts);
    assert!(settled.iter().any(|settled| matches!(settled,
        Settled::Applied { seq: caller, .. } if *caller == seq)));
    assert!(track.loading.is_none());
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("actual newest speed receipt");
    assert_eq!(track.snapshot().speed, 3.0);
    assert!(track.segment.ready);
    assert_eq!(track.segment.id, latest);
    assert_eq!(track.prepared_speed(), Some(&SpeedCurve::Constant(3.0)));
}

#[kithara::test]
async fn failed_deck_event_preserves_item_identity_and_the_first_terminal_cause() {
    use kithara_audio::TrackFailureKind;
    use kithara_render::bridge::PlaybackFault;
    let mut rig = rig();
    let (mut player, _lane) = loaded(&mut rig, A, "failed-deck-event").await;
    assert!(player.attached());
    let item = player.snapshot().item;
    player.status = TrackStatus::Playing { since: frame(0) };
    let fault = PlaybackFault::Source(TrackFailureKind::SourceCancelled);
    rig.with_outbox(|out| {
        player.settle(
            TrackReceipt::Event(DeckEvent::Failed {
                slot: A,
                at: frame(7),
                fault,
            }),
            out,
        )
    })
    .expect("live deck scope");
    let terminal = player.snapshot();
    assert_eq!(terminal.item, item);
    assert_eq!(terminal.slot, Some(A));
    assert_eq!(
        terminal.status,
        TrackStatus::Failed {
            at: frame(7),
            fault
        }
    );
    for event in [
        DeckEvent::Failed {
            slot: A,
            at: frame(8),
            fault: PlaybackFault::Source(TrackFailureKind::ChannelClosed),
        },
        DeckEvent::Ended {
            slot: A,
            at: frame(9),
        },
        DeckEvent::Failed {
            slot: B,
            at: frame(10),
            fault,
        },
    ] {
        rig.with_outbox(|out| player.settle(TrackReceipt::Event(event), out))
            .expect("live deck scope");
        assert_eq!(player.snapshot().item, item);
        assert_eq!(player.snapshot().status, terminal.status);
    }
    assert!(fault.to_string().contains("source cancelled"));
}

#[kithara::test]
#[case::stale(false)]
#[case::paused(true)]
async fn stale_or_paused_failure_does_not_change_the_scoped_player(#[case] paused: bool) {
    use kithara_audio::{DecodeErrorKind, TrackFailureKind};
    use kithara_render::bridge::PlaybackFault;
    let mut rig = rig();
    let (mut player, _lane) = loaded(&mut rig, A, "stale-or-paused-failure").await;
    assert!(player.attached());
    player.status = if paused {
        TrackStatus::Paused { at: Position::ZERO }
    } else {
        TrackStatus::Playing { since: frame(8) }
    };
    let before = player.snapshot();
    rig.with_outbox(|out| {
        player.settle(
            TrackReceipt::Event(DeckEvent::Failed {
                slot: A,
                at: frame(7),
                fault: PlaybackFault::Source(TrackFailureKind::Decode {
                    kind: DecodeErrorKind::InvalidData,
                }),
            }),
            out,
        )
    })
    .expect("live deck scope");
    assert_eq!(player.snapshot().item, before.item);
    assert_eq!(player.snapshot().status, before.status);
}

#[kithara::test]
#[case::known(Some(Duration::from_millis(717)))]
#[case::unknown(None)]
fn planned_end_uses_the_visible_length_in_the_raw_source_clock(#[case] origin: Option<Duration>) {
    let mut track = track(A);
    track.extent.duration = origin.map(|_| Duration::from_millis(1_669));
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: SegmentId::FIRST,
            frame: 0,
        },
        position: Duration::from_millis(1_500),
    });
    retain_projection_source(&mut track, mock::SAMPLE_RATE);
    let expected = origin.map(|_| frame(7_453));
    assert_eq!(
        track
            .planned_end(mock::SAMPLE_RATE)
            .expect("raw end geometry"),
        expected
    );
    assert_eq!(
        track.mark.expect("raw mark").position,
        Duration::from_millis(1_500)
    );
    assert_eq!(
        track.extent.duration,
        origin.map(|_| Duration::from_millis(1_669))
    );
    for rate in [44_100, 48_000] {
        let rate = NonZeroU32::new(rate).expect("native rate");
        let spec = AudioSpec::stereo(rate);
        let mut exact = self::track(A);
        let source = AudioChunkInfo {
            spec,
            frame_offset: 1,
            frames: 2,
            timestamp: spec.duration_for(1).expect("nonzero native origin"),
            end_timestamp: spec.duration_for(3).expect("native endpoint"),
            media_origin: Some(Duration::ZERO),
            media_end: Some(spec.duration_for(3).expect("logical endpoint")),
            ..AudioChunkInfo::default()
        };
        exact.source_basis = Some(source);
        exact.observed_source = Some(source);
        exact.extent.duration = source.media_end;
        exact.status = TrackStatus::Playing { since: frame(0) };
        exact.mark = Some(SlotMark {
            session: frame(1),
            lane: LaneFrame {
                segment: exact.segment.id,
                frame: 1,
            },
            position: spec.duration_for(2).expect("interior native mark"),
        });
        assert_eq!(
            exact.planned_end(rate).expect("one physical frame remains"),
            Some(frame(2))
        );
    }
    let rate = NonZeroU32::new(1_000).expect("fractional PTS rate");
    let origin = Duration::from_nanos(42_250_000);
    let source = AudioChunkInfo {
        spec: AudioSpec::stereo(rate),
        frame_offset: 42,
        frames: 4,
        timestamp: origin,
        end_timestamp: Duration::from_nanos(46_250_000),
        media_origin: Some(origin),
        media_end: Some(Duration::from_millis(4)),
        ..AudioChunkInfo::default()
    };
    let span = kithara_signal::SourceSpan::try_from((
        169,
        1,
        std::num::NonZeroU128::new(4).expect("quarter-frame phase"),
        rate,
        16,
    ))
    .expect("physical quarter-speed source law");
    let mut exact = self::track(A);
    exact.source_basis = Some(source);
    exact.observed_source = Some(AudioChunkInfo {
        source_span: Some(span),
        frames: 16,
        ..source
    });
    exact.extent.media_origin = Some(origin);
    exact.extent.duration = source.media_end;
    exact.segment.speed = 0.25;
    exact.status = TrackStatus::Playing { since: frame(0) };
    for at in [0, 1, 7, 15] {
        exact.mark = Some(SlotMark {
            session: frame(i64::try_from(at).expect("session mark")),
            lane: LaneFrame {
                segment: exact.segment.id,
                frame: at,
            },
            position: span.position_at(at).expect("fractional consumed phase"),
        });
        assert_eq!(
            exact.planned_end(rate).expect("fractional physical EOF"),
            Some(frame(16))
        );
    }
}

pub(super) fn projecting_track() -> (Track, NonZeroU32) {
    let rate = NonZeroU32::new(1_000).expect("fixture native rate");
    let spec = AudioSpec::stereo(rate);
    let source = AudioChunkInfo {
        spec,
        frames: 32,
        end_timestamp: Duration::from_millis(32),
        media_origin: Some(Duration::ZERO),
        media_end: Some(Duration::from_millis(10)),
        ..AudioChunkInfo::default()
    };
    let mut track = track(A);
    track.extent.duration = source.media_end;
    track.source_basis = Some(source);
    track.observed_source = Some(source);
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 0,
        },
        position: Duration::ZERO,
    });
    (track, rate)
}

#[kithara::test(cfg(not(target_arch = "wasm32")))]
#[case::snapshot(0)]
#[case::position(1)]
#[case::end(2)]
fn temporal_queries_do_not_rebuild_the_admitted_plan(#[case] query: u8) {
    let _observer = tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
    let (mut track, rate) = projecting_track();
    let (sender, _inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    for (at, speed) in [(4, 2.0), (2, 1.5)] {
        track
            .send_lane(
                LaneCommand::SetSpeed(SpeedCurve::Constant(speed)),
                When::At(LaneFrame {
                    segment: track.segment.id,
                    frame: at,
                }),
            )
            .expect("admitted temporal plan");
    }
    assert_eq!(track.snapshot().speed, 1.0);
    assert_eq!(
        track.planned(frame(8), rate).expect("planned position"),
        (Duration::from_millis(13), 2.0)
    );
    assert_eq!(
        track.planned_end(rate).expect("planned EOF"),
        Some(frame(7))
    );
    track.mark = Some(SlotMark {
        session: frame(1),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 1,
        },
        position: Duration::from_millis(1),
    });
    assert_no_alloc::assert_no_alloc(|| match query {
        0 => assert_eq!(track.snapshot().speed, 1.0),
        1 => assert_eq!(
            track.planned(frame(8), rate).expect("planned position"),
            (Duration::from_millis(13), 2.0)
        ),
        _ => assert_eq!(
            track.planned_end(rate).expect("planned EOF"),
            Some(frame(7))
        ),
    });
}

#[kithara::test]
#[case::overflow_first(true)]
#[case::unknown_first(false)]
fn temporal_plan_preserves_admission_error_order(#[case] overflow_first: bool) {
    let (mut track, rate) = projecting_track();
    let (sender, _inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    track.geometry.declick = FrameCount::new(1);
    let mut commands = [
        (
            LaneCommand::Jump { to: Duration::ZERO },
            When::At(LaneFrame {
                segment: track.segment.id,
                frame: u64::MAX,
            }),
        ),
        (LaneCommand::SetSpeed(SpeedCurve::Constant(2.0)), When::Next),
    ];
    if !overflow_first {
        commands.reverse();
    }
    for (command, when) in commands {
        track.send_lane(command, when).expect("admitted command");
    }
    for error in [
        track
            .planned(frame(8), rate)
            .expect_err("invalid prediction"),
        track.planned_end(rate).expect_err("invalid EOF prediction"),
    ] {
        assert!(matches!(
            (overflow_first, error),
            (true, PlayError::Untimed) | (false, PlayError::NotReady)
        ));
    }
}

#[kithara::test]
fn planned_end_rechecks_marks_and_changes_with_the_accepted_plan() {
    let (mut track, rate) = projecting_track();
    assert_eq!(
        track.planned_end(rate).expect("initial plan"),
        Some(frame(10))
    );
    track.mark = Some(SlotMark {
        session: frame(103),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 3,
        },
        position: Duration::from_millis(3),
    });
    assert_eq!(
        track.planned_end(rate).expect("advanced mark"),
        Some(frame(110))
    );

    track.mark.as_mut().expect("observed mark").position = Duration::from_millis(4);
    assert!(matches!(track.planned_end(rate), Err(PlayError::Untimed)));
    track.mark.as_mut().expect("observed mark").position = Duration::from_millis(3);
    track.segment.speed = 2.0;
    track.observed_source = Some(AudioChunkInfo {
        frames: 16,
        source_span: Some(
            kithara_signal::SourceSpan::try_from((0, 2, std::num::NonZeroU128::MIN, rate, 16))
                .expect("doubled source law"),
        ),
        ..track.observed_source.expect("native source basis")
    });
    track.mark.as_mut().expect("observed mark").position = Duration::from_millis(6);
    assert_eq!(
        track.planned_end(rate).expect("new scalar"),
        Some(frame(105))
    );
    track.extent.duration = Some(Duration::from_millis(14));
    assert_eq!(
        track.planned_end(rate).expect("new endpoint"),
        Some(frame(107))
    );

    let (sender, _inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    let seq = track
        .send_lane(
            LaneCommand::SetSpeed(SpeedCurve::Constant(0.5)),
            When::At(LaneFrame {
                segment: track.segment.id,
                frame: 5,
            }),
        )
        .expect("scheduled speed");
    assert_eq!(
        track.planned_end(rate).expect("new curve"),
        Some(frame(113))
    );
    track.lane_commands.retain(|operation| operation.seq != seq);
    assert_eq!(
        track.planned_end(rate).expect("withdrawn curve"),
        Some(frame(107))
    );
}

#[kithara::test]
#[case::source_revision(0)]
#[case::render_revision(1)]
#[case::mapping_revision(2)]
#[case::native_basis(3)]
fn planned_end_follows_the_new_source_law(#[case] owner: u8) {
    let (mut track, rate) = projecting_track();
    assert_eq!(
        track.planned_end(rate).expect("original law"),
        Some(frame(10))
    );
    let span = kithara_signal::SourceSpan::try_from((2, 1, std::num::NonZeroU128::MIN, rate, 32))
        .expect("new source law")
        .with_render_revision(u64::from(owner == 1))
        .with_mapping_revision((owner == 2).then_some(std::num::NonZeroU64::MIN));
    let source = AudioChunkInfo {
        frame_offset: 2,
        timestamp: Duration::from_millis(2),
        end_timestamp: Duration::from_millis(34),
        source_revision: u64::from(owner == 0),
        render_revision: span.render_revision(),
        mapping_revision: span.mapping_revision(),
        source_span: Some(span),
        ..track.observed_source.expect("original source")
    };
    if owner == 3 {
        track.source_basis = Some(source);
    }
    track.observed_source = Some(source);
    track.mark.as_mut().expect("observed mark").position = Duration::from_millis(2);
    assert_eq!(
        track.planned_end(rate).expect("adopted law"),
        Some(frame(8))
    );

    track.observed_source = Some(AudioChunkInfo {
        lane_frame: 3,
        frame_offset: 5,
        frames: 29,
        timestamp: Duration::from_millis(5),
        source_span: span.for_output_range(3..32),
        ..source
    });
    track.mark = Some(SlotMark {
        session: frame(3),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 3,
        },
        position: Duration::from_millis(5),
    });
    assert_eq!(
        track.planned_end(rate).expect("advancing new law"),
        Some(frame(8))
    );
}

#[kithara::test]
#[case::primed_before_end(false)]
#[case::first_query_after_end(true)]
fn planned_end_uses_the_current_mark_after_the_source_endpoint(#[case] initially_past: bool) {
    let (mut track, rate) = projecting_track();
    if !initially_past {
        assert_eq!(
            track.planned_end(rate).expect("original end"),
            Some(frame(10))
        );
    }
    for at in [13_u64, 15] {
        track.mark = Some(SlotMark {
            session: frame(100 + i64::try_from(at).expect("session frame")),
            lane: LaneFrame {
                segment: track.segment.id,
                frame: at,
            },
            position: Duration::from_millis(at),
        });
        assert_eq!(
            track.planned_end(rate).expect("endpoint already passed"),
            Some(frame(100 + i64::try_from(at).expect("session frame")))
        );
    }
}

#[kithara::test]
fn planned_end_projects_again_after_a_backward_jump_past_the_first_endpoint() {
    let (mut track, rate) = projecting_track();
    let (sender, _inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    track
        .send_lane(
            LaneCommand::Jump {
                to: Duration::from_millis(2),
            },
            When::At(LaneFrame {
                segment: track.segment.id,
                frame: 12,
            }),
        )
        .expect("accepted backward Jump");
    assert_eq!(
        track.planned_end(rate).expect("first endpoint"),
        Some(frame(10))
    );
    track.observed_source = Some(AudioChunkInfo {
        lane_frame: 12,
        frame_offset: 2,
        frames: 20,
        timestamp: Duration::from_millis(2),
        end_timestamp: Duration::from_millis(22),
        ..track.observed_source.expect("source before Jump")
    });
    for at in [13_u64, 15] {
        track.mark = Some(SlotMark {
            session: frame(100 + i64::try_from(at).expect("session frame")),
            lane: LaneFrame {
                segment: track.segment.id,
                frame: at,
            },
            position: Duration::from_millis(at - 10),
        });
        assert_eq!(
            track.planned_end(rate).expect("next endpoint after Jump"),
            Some(frame(120))
        );
    }
}

#[kithara::test]
fn planned_end_projects_a_raw_jump_through_the_same_original_origin() {
    let mut track = track(A);
    track.extent.duration = Some(Duration::from_millis(1_669));
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: SegmentId::FIRST,
            frame: 0,
        },
        position: Duration::from_millis(1_000),
    });
    retain_projection_source(&mut track, mock::SAMPLE_RATE);
    let (sender, _inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    let seq = track
        .send_lane(
            LaneCommand::Jump {
                to: Duration::from_millis(1_500),
            },
            When::At(LaneFrame {
                segment: SegmentId::FIRST,
                frame: 100,
            }),
        )
        .expect("raw jump");
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .any(|operation| operation.seq == seq)
    );
    assert_eq!(
        track.planned_end(mock::SAMPLE_RATE).expect("projected end"),
        Some(frame(7_553))
    );
    track.extent.duration = Some(Duration::from_millis(1_002));
    assert_eq!(
        track
            .planned_end(mock::SAMPLE_RATE)
            .expect("EOF before Jump"),
        Some(frame(88))
    );
    track.extent.duration = Some(Duration::from_millis(1_669));
    track
        .lane_commands
        .applied(
            seq,
            LaneFrame {
                segment: track.segment.id,
                frame: 40_000,
            },
        )
        .for_each(drop);
    assert_eq!(
        track
            .planned_end(mock::SAMPLE_RATE)
            .expect("Jump after physical EOF"),
        Some(frame(29_503))
    );
    let rate = NonZeroU32::new(1_000).expect("native fractional PTS rate");
    let basis = AudioChunkInfo {
        spec: AudioSpec::stereo(rate),
        frame_offset: 37,
        frames: 4,
        timestamp: Duration::from_nanos(37_750_000),
        end_timestamp: Duration::from_nanos(41_750_000),
        media_origin: Some(Duration::from_micros(750)),
        media_end: Some(Duration::from_millis(41)),
        visible_origin: Some(Duration::from_micros(750)),
        ..AudioChunkInfo::default()
    };
    let span = kithara_signal::SourceSpan::try_from((
        151,
        1,
        std::num::NonZeroU128::new(4).expect("native phase denominator"),
        rate,
        16,
    ))
    .expect("physical quarter-speed prefix");
    for (target, expected) in [
        (38_249_999, 16),
        (38_250_000, 15),
        (38_250_001, 15),
        (36_249_999, 24),
        (36_250_000, 23),
        (36_250_001, 23),
    ] {
        let mut exact = self::track(A);
        exact.extent.media_origin = basis.media_origin;
        exact.extent.duration = basis.media_end;
        exact.source_basis = Some(basis);
        exact.observed_source = Some(AudioChunkInfo {
            frames: 16,
            source_span: Some(span),
            ..basis
        });
        exact.status = TrackStatus::Playing { since: frame(0) };
        exact.segment.speed = 0.25;
        exact.mark = Some(SlotMark {
            session: frame(0),
            lane: LaneFrame {
                segment: exact.segment.id,
                frame: 0,
            },
            position: basis.timestamp,
        });
        let (sender, _inbox) = lane();
        replace_lane_sender(&mut exact.lane, sender);
        exact
            .send_lane(
                LaneCommand::Jump {
                    to: Duration::from_nanos(target),
                },
                When::At(LaneFrame {
                    segment: exact.segment.id,
                    frame: 1,
                }),
            )
            .expect("native-basis future Jump");
        assert_eq!(
            exact.planned_end(rate).expect("native-basis physical EOF"),
            Some(frame(expected)),
            "raw target {target}"
        );
    }
}

#[kithara::test]
#[case::playing(false)]
#[case::before_a_future_stop(true)]
async fn a_playing_fade_in_preserves_its_native_transport(#[case] future_stop: bool) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "playing-fade").await;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("native initial Start");
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    if future_stop {
        rig.with_outbox(|out| {
            track.apply(
                TrackCommand::Pause {
                    at: When::At(frame(256)),
                },
                out,
            )
        })
        .expect("live scope")
        .expect("future Stop admission")
        .expect("actual future Stop");
    }
    let faded = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Fade {
                    at: When::At(frame(128)),
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::In,
                },
                out,
            )
        })
        .expect("live scope")
        .expect("fade admission")
        .expect("actual fade");
    let mut receipts = rig.block(frame(128), 0.0);
    let receipt = receipts
        .iter()
        .find(|receipt| receipt.seq == faded)
        .expect("native Fade answer");
    assert!(matches!(receipt.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert!(
        matches!(receipt.batch.commands.as_slice(), [DeckPart::Fade { slot, dir: FadeDir::In, .. }] if *slot == A)
    );
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) }
    );
}

#[kithara::test]
#[case::in_order(false)]
#[case::resume_before_stop(true)]
async fn a_fade_in_after_an_outstanding_native_stop_sends_a_real_start(
    #[case] reverse_receipts: bool,
) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "stop-then-fade").await;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("initial Start");
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut started);
    let stopped = command_at_zero(&mut track, &mut rig, TrackCommand::Pause { at: When::Next })
        .expect("actual outstanding Stop");
    assert_eq!(track.snapshot().pending_playing, Some(false));
    let resumed = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Fade {
                    at: When::At(frame(128)),
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::In,
                },
                out,
            )
        })
        .expect("live scope")
        .expect("resume admission")
        .expect("actual resumed Start");
    assert!(track.fade_starts_playback(Some(resumed)));
    assert_eq!(track.snapshot().pending_playing, Some(true));
    let mut receipts = rig.block(frame(128), 3.0);
    let stop = receipts
        .iter()
        .find(|receipt| receipt.seq == stopped)
        .expect("native Stop answer");
    assert!(matches!(stop.outcome, Outcome::Applied { .. }));
    assert!(stop.batch.commands.iter().any(|part| matches!(part,
        DeckPart::Returned(Returned::Stopped { slot, .. }) if *slot == A)));
    let start = receipts
        .iter()
        .find(|receipt| receipt.seq == resumed)
        .expect("native resume answer");
    assert!(matches!(start.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert!(
        matches!(start.batch.commands.as_slice(), [DeckPart::Start { slot, fade: Fade::Crossfade(_) }] if *slot == A)
    );
    if reverse_receipts {
        receipts.reverse();
    }
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(track.snapshot().pending_playing, None);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(128) }
    );
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
}

#[kithara::test]
async fn a_hard_rejected_native_stop_leaves_the_next_playing_fade_ordinary() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "refused-stop-fade").await;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("initial Start");
    let mut applied = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut applied);
    let stopped = command_at_zero(&mut track, &mut rig, TrackCommand::Pause { at: When::Next })
        .expect("native Stop");
    assert_eq!(track.snapshot().pending_playing, Some(false));
    let rejected = answer_next(&mut rig, Err(DeckRefusal::Deferral));
    assert_eq!(rejected.seq(), stopped);
    assert!(matches!(
        rejected.outcome(),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::Deferral))
    ));
    assert!(
        matches!(answer_track(&mut track, &mut rig, rejected), Settled::Rejected { seq, .. } if seq == stopped)
    );
    assert_eq!(track.snapshot().pending_playing, None);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) }
    );
    let faded = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Fade {
                    at: When::At(frame(128)),
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::In,
                },
                out,
            )
        })
        .expect("live scope")
        .expect("fade admission")
        .expect("native Fade");
    assert!(!track.fade_starts_playback(Some(faded)));
    let mut receipts = rig.block(frame(128), 0.0);
    let fade = receipts
        .iter()
        .find(|receipt| receipt.seq == faded)
        .expect("native Fade answer");
    assert!(matches!(fade.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert!(
        matches!(fade.batch.commands.as_slice(), [DeckPart::Fade { slot, dir: FadeDir::In, .. }] if *slot == A)
    );
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) }
    );
}

#[kithara::test]
#[case::same_slot(true)]
#[case::other_slot(false)]
async fn a_grouped_fade_in_uses_only_its_own_slots_actual_last_transport(#[case] own_stop: bool) {
    let mut rig = rig();
    let (mut a, _a_lane) = loaded(&mut rig, A, "group-a").await;
    let (mut b, _b_lane) = loaded(&mut rig, B, "group-b").await;
    command_at_zero(
        &mut a,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("Start A");
    command_at_zero(
        &mut b,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("Start B");
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut a, &mut rig, &mut started);
    settle(&mut b, &mut rig, &mut started);
    let group = rig
        .with_outbox(|out| {
            out.together_owned(When::At(frame(0)), |out| {
                let stopped = if own_stop { &mut a } else { &mut b };
                stopped.apply(
                    TrackCommand::Pause {
                        at: When::At(frame(0)),
                    },
                    out,
                )?;
                a.apply(
                    TrackCommand::Fade {
                        at: When::At(frame(0)),
                        envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                        dir: FadeDir::In,
                    },
                    out,
                )?;
                Ok(())
            })
        })
        .expect("live scope");
    let seq = match group {
        Ok(((), Some(seq))) => {
            a.finish_group(Ok(seq));
            b.finish_group(Ok(seq));
            seq
        }
        Ok(((), None)) => panic!("the actual group must be admitted"),
        Err((error, mut parts)) => {
            a.finish_group(Err(&mut parts));
            b.finish_group(Err(&mut parts));
            panic!("native group admission: {error}");
        }
    };
    let faded = rig
        .with_outbox(|out| {
            a.apply(
                TrackCommand::Fade {
                    at: When::At(frame(128)),
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::In,
                },
                out,
            )
        })
        .expect("live scope")
        .expect("later A fade admission")
        .expect("native A fade");
    let mut receipts = rig.block(frame(0), 0.0);
    receipts.extend(rig.block(frame(128), 0.0));
    let group = receipts
        .iter()
        .find(|receipt| receipt.seq == seq)
        .expect("actual native group answer");
    assert!(matches!(group.outcome, Outcome::Applied { at, .. } if at == frame(0)));
    assert!(group.batch.commands.iter().any(|part| matches!(part,
        DeckPart::Returned(Returned::Stopped { slot, .. }) if *slot == if own_stop { A } else { B })));
    if own_stop {
        assert!(group.batch.commands.iter().any(|part| matches!(part,
            DeckPart::Start { slot, fade: Fade::Crossfade(_) } if *slot == A)));
    } else {
        assert!(group.batch.commands.iter().any(|part| matches!(part,
            DeckPart::Fade { slot, dir: FadeDir::In, .. } if *slot == A)));
        assert!(
            group
                .batch
                .commands
                .iter()
                .all(|part| !matches!(part, DeckPart::Start { .. }))
        );
    }
    let fade = receipts
        .iter()
        .find(|receipt| receipt.seq == faded)
        .expect("later native A fade");
    assert!(
        matches!(fade.batch.commands.as_slice(), [DeckPart::Fade { slot, dir: FadeDir::In, .. }] if *slot == A)
    );
    settle(&mut a, &mut rig, &mut receipts);
    settle(&mut b, &mut rig, &mut receipts);
    assert!(matches!(a.snapshot().status, TrackStatus::Playing { .. }));
    assert_eq!(rig.deck.mixer.held(A), Some(a.item));
    assert_eq!(rig.deck.mixer.held(B), Some(b.item));
}

#[kithara::test]
#[case::queued(false)]
#[case::held_native_answers(true)]
async fn a_fade_in_after_a_stop_and_transparent_envelope_still_starts(#[case] held: bool) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "stop-envelope-start").await;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("initial Start");
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut started);
    let stopped = command_at_zero(&mut track, &mut rig, TrackCommand::Pause { at: When::Next })
        .expect("actual outstanding Stop");
    let mut receipts = Vec::new();
    if held {
        receipts.extend(rig.block(frame(0), 3.0));
    }
    let envelope = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Fade {
                    at: When::At(frame(128)),
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::Out,
                },
                out,
            )
        })
        .expect("live scope")
        .expect("envelope admission")
        .expect("native envelope");
    if held {
        receipts.extend(rig.block(frame(128), 3.0));
    }
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) },
        "the snapshot still awaits the actual earlier native answers"
    );
    let resumed = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Fade {
                    at: When::At(frame(256)),
                    envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                    dir: FadeDir::In,
                },
                out,
            )
        })
        .expect("live scope")
        .expect("resume admission")
        .expect("native resumed entry");
    if !held {
        receipts.extend(rig.block(frame(128), 3.0));
    }
    receipts.extend(rig.block(frame(256), 3.0));
    let stop = receipts
        .iter()
        .find(|receipt| receipt.seq == stopped)
        .expect("native Stop answer");
    assert!(matches!(stop.outcome, Outcome::Applied { .. }));
    assert!(stop.batch.commands.iter().any(|part| matches!(part,
        DeckPart::Returned(Returned::Stopped { slot, .. }) if *slot == A)));
    let fade = receipts
        .iter()
        .find(|receipt| receipt.seq == envelope)
        .expect("native intermediate envelope");
    assert!(matches!(fade.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert!(
        matches!(fade.batch.commands.as_slice(), [DeckPart::Fade { slot, dir: FadeDir::Out, .. }] if *slot == A)
    );
    let start = receipts
        .iter()
        .find(|receipt| receipt.seq == resumed)
        .expect("native resumed entry");
    assert!(matches!(start.outcome, Outcome::Applied { at, .. } if at == frame(256)));
    assert!(
        matches!(start.batch.commands.as_slice(), [DeckPart::Start { slot, fade: Fade::Crossfade(_) }] if *slot == A)
    );
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(256) }
    );
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
}

#[kithara::test]
#[case::same_frame(0)]
#[case::later_frame(256)]
async fn a_delayed_start_answer_cannot_overwrite_its_applied_stop(#[case] stop_at: i64) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "held-start-stop").await;
    let started = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("native held Start");
    let mut held = rig.block(frame(0), 0.0);
    assert!(held.iter().any(|answer| answer.seq == started
        && matches!(answer.outcome, Outcome::Applied { at, .. } if at == frame(0))));
    let stopped = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Pause {
            at: When::At(frame(stop_at)),
        },
    )
    .expect("native dependent Stop");
    let mut stops = rig.block(frame(stop_at), 0.5);
    let stop = stops
        .iter()
        .find(|answer| answer.seq == stopped)
        .expect("native Stop answer");
    assert!(matches!(stop.outcome, Outcome::Applied { at, .. } if at == frame(stop_at)));
    assert!(stop.batch.basis.contains(&(A, Some(started))));
    assert!(stop.batch.commands.iter().any(|part| matches!(part,
        DeckPart::Returned(Returned::Stopped { slot, resume: Some(mark) })
            if *slot == A && mark.session == frame(stop_at))));
    settle(&mut track, &mut rig, &mut stops);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Paused {
            at: Duration::from_millis(500)
        }
    );
    assert!(
        settle(&mut track, &mut rig, &mut held)
            .iter()
            .any(|answer| matches!(
                answer, Settled::Applied { seq, at } if *seq == started && *at == frame(0)
            ))
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Paused {
            at: Duration::from_millis(500)
        }
    );
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
    assert!(
        settle(&mut track, &mut rig, &mut held)
            .iter()
            .all(|answer| matches!(answer, Settled::Pending))
    );
}

#[kithara::test]
#[case::stop_before_start(false)]
#[case::start_before_stop(true)]
async fn an_applied_resume_keeps_its_status_when_both_older_transport_answers_are_delivered(
    #[case] start_first: bool,
) {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "held-start-stop-resume").await;
    let started = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("first native Start");
    let mut first = rig.block(frame(0), 0.0);
    assert!(first.iter().any(|answer| answer.seq == started
        && matches!(answer.outcome, Outcome::Applied { at, .. } if at == frame(0))));
    let stopped = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Pause {
            at: When::At(frame(128)),
        },
    )
    .expect("native Stop");
    let mut stops = rig.block(frame(128), 0.5);
    let resumed = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(256)),
        },
    )
    .expect("native resumed Start");
    let mut resumes = rig.block(frame(256), 0.5);
    let resume = resumes
        .iter()
        .find(|answer| answer.seq == resumed)
        .expect("actual resume");
    assert!(matches!(resume.outcome, Outcome::Applied { at, .. } if at == frame(256)));
    assert!(resume.batch.basis.contains(&(A, Some(stopped))));
    let stop = stops
        .iter()
        .find(|answer| answer.seq == stopped)
        .expect("actual Stop");
    assert!(matches!(stop.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert!(stop.batch.basis.contains(&(A, Some(started))));
    assert!(stop.batch.commands.iter().any(|part| matches!(part,
        DeckPart::Returned(Returned::Stopped { slot, resume: Some(mark) })
            if *slot == A && mark.session == frame(128))));
    settle(&mut track, &mut rig, &mut resumes);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(256) }
    );
    if start_first {
        assert!(
            settle(&mut track, &mut rig, &mut first)
                .iter()
                .any(|answer| matches!(
                    answer, Settled::Applied { seq, .. } if *seq == started
                ))
        );
        assert_eq!(
            track.snapshot().status,
            TrackStatus::Playing { since: frame(256) }
        );
    }
    assert!(
        settle(&mut track, &mut rig, &mut stops)
            .iter()
            .any(|answer| matches!(
                answer, Settled::Applied { seq, .. } if *seq == stopped
            ))
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(256) }
    );
    if !start_first {
        assert!(
            settle(&mut track, &mut rig, &mut first)
                .iter()
                .any(|answer| matches!(
                    answer, Settled::Applied { seq, .. } if *seq == started
                ))
        );
    }
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(256) }
    );
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
}

#[kithara::test]
async fn a_delayed_attach_answer_keeps_its_applied_dependent_start() {
    let mut rig = rig();
    let mut track = track(A);
    let loaded = load(&mut track, &mut rig, Position::ZERO);
    let opened = opened_fixture(&mut rig, "held-attach-start").await;
    let receipt = rig.open(Ok(opened)).expect("native load");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");
    let attached = track
        .seat
        .attaching()
        .expect("pending native attachment")
        .seq
        .expect("attachment admission");
    let mut held = rig.block(frame(0), 0.0);
    let attachment = held
        .iter()
        .find(|answer| answer.seq == attached)
        .expect("actual attachment");
    assert!(matches!(attachment.outcome, Outcome::Applied { at, .. } if at == frame(0)));
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
    assert!(
        !attachment
            .batch
            .commands
            .iter()
            .any(|part| matches!(part, DeckPart::Start { .. } | DeckPart::Chain { .. }))
    );
    assert!(matches!(
        in_pass(&mut rig, frame(0), |out| track.apply(
            TrackCommand::Play {
                at: When::At(frame(128)),
            },
            out,
        )),
        Err(PlayError::Untimed)
    ));
    let started = command_at_zero(&mut track, &mut rig, TrackCommand::Play { at: When::Next })
        .expect("native dependent Start");
    let mut starts = rig.block(frame(128), 0.0);
    let start = starts
        .iter()
        .find(|answer| answer.seq == started)
        .expect("actual Start");
    assert!(matches!(start.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert!(start.batch.basis.contains(&(A, Some(attached))));
    settle(&mut track, &mut rig, &mut starts);
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(128) }
    );
    assert!(
        settle(&mut track, &mut rig, &mut held)
            .iter()
            .any(|answer| matches!(
                answer, Settled::Applied { seq, at } if *seq == loaded && *at == frame(0)
            ))
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(128) }
    );
    assert!(track.seat.attaching().is_none());
    assert!(track.loading.is_none());
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
}

#[kithara::test]
async fn a_refused_stop_cannot_hide_the_earlier_applied_start_answer() {
    let mut rig = rig();
    let (mut track, _lane) = loaded(&mut rig, A, "held-start-refused-stop").await;
    let started = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("native held Start");
    let mut held = rig.block(frame(0), 0.0);
    let group = rig
        .with_outbox(|out| {
            out.together_owned(When::At(frame(0)), |out| {
                track.apply(
                    TrackCommand::Pause {
                        at: When::At(frame(0)),
                    },
                    out,
                )?;
                out.deck(
                    When::At(frame(0)),
                    vec![DeckPart::Start {
                        slot: B,
                        fade: Fade::Declick,
                    }],
                )?;
                Ok(())
            })
        })
        .expect("live scope");
    let stopped = match group {
        Ok(((), Some(seq))) => {
            track.finish_group(Ok(seq));
            seq
        }
        Ok(((), None)) => panic!("the coupled native group is admitted"),
        Err((error, mut parts)) => {
            track.finish_group(Err(&mut parts));
            panic!("native group admission: {error}");
        }
    };
    let refused = answer_next(&mut rig, Err(DeckRefusal::Empty { slot: B }));
    assert_eq!(refused.seq(), stopped);
    assert!(
        matches!(refused.outcome(), Outcome::Rejected(Rejection::Refused(DeckRefusal::Empty { slot })) if *slot == B)
    );
    assert!(refused.batch().basis.contains(&(A, Some(started))));
    assert!(
        refused
            .batch()
            .commands
            .iter()
            .any(|part| matches!(part, DeckPart::Stop { slot, .. } if *slot == A))
    );
    assert!(
        refused
            .batch()
            .commands
            .iter()
            .any(|part| matches!(part, DeckPart::Start { slot, .. } if *slot == B))
    );
    assert!(
        matches!(answer_track(&mut track, &mut rig, refused), Settled::Rejected {
        seq, reason: Rejection::Refused(PlayError::Deck(DeckRefusal::Empty { slot }))
    } if seq == stopped && slot == B)
    );
    assert!(
        settle(&mut track, &mut rig, &mut held)
            .iter()
            .any(|answer| matches!(
                answer, Settled::Applied { seq, .. } if *seq == started
            ))
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(0) }
    );
    assert_eq!(rig.deck.mixer.held(A), Some(track.item));
}

#[kithara::test(tokio)]
#[case::applied_envelopes(false, false)]
#[case::refused_envelope(true, false)]
#[case::historical_receipt_in_a_group(true, true)]
#[kithara::hang_watchdog(ctx = String)]
async fn applied_envelopes_preserve_a_real_committed_stops_provenance(
    #[case] refused: bool,
    #[case] historical: bool,
) {
    use kithara_render::rt::StreamShape;

    let dir = TestTempDir::new();
    let (worker, item) = repeat_wav_load(&dir, 44_100);
    let (mut dispatcher, inbox) = channel(ChannelConfig::builder().build());
    let driver = worker.start_dispatcher(inbox).expect("real dispatcher");
    let shape = StreamShape::new(
        NonZeroU32::new(64).expect("block frames"),
        mock::SAMPLE_RATE,
    );
    let mut mixer =
        mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools()).expect("real mixer");
    let mut track = track(A);
    with_mixer(&mut mixer, &mut dispatcher, frame(0), |out| {
        track.apply(
            TrackCommand::Load {
                item,
                position: Position::ZERO,
            },
            out,
        )
    })
    .expect("real source Load");
    let receipt = {
        let _real_io = kithara_platform::flash::real_io();
        let deadline = kithara_platform::time::WallInstant::now() + Duration::from_secs(5);
        loop {
            hang_tick!("waiting for the native Stop source".to_owned());
            if let Some(receipt) = dispatcher.receipts().next() {
                hang_reset!();
                break receipt;
            }
            assert!(
                kithara_platform::time::WallInstant::now() < deadline,
                "real lane opens"
            );
            kithara_platform::tokio::task::yield_now().await;
        }
    };
    with_mixer(&mut mixer, &mut dispatcher, frame(0), |out| {
        track.settle(TrackReceipt::Loaded(receipt), out)
    });
    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer
        .block(frame(0), [left, right])
        .expect("actual attachment");
    settle_mixer(&mut track, &mut mixer, &mut dispatcher, frame(0));
    with_mixer(&mut mixer, &mut dispatcher, frame(64), |out| {
        track.apply(TrackCommand::Play { at: When::Next }, out)
    })
    .expect("native initial Start");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(64), [left, right])
        .expect("actual initial playback");
    settle_mixer(&mut track, &mut mixer, &mut dispatcher, frame(64));
    assert_eq!(
        mixer.ends.snapshot.read().slots[0].state,
        SlotState::Playing
    );
    assert!(matches!(
        track.snapshot().status,
        TrackStatus::Playing { .. }
    ));

    let stop = with_mixer(&mut mixer, &mut dispatcher, frame(128), |out| {
        track.apply(TrackCommand::Pause { at: When::Next }, out)
    })
    .expect("native Stop admission")
    .expect("actual Stop sequence");
    let [left, right] = &mut pcm;
    mixer
        .block_frames(frame(128), [&mut left[..1], &mut right[..1]])
        .expect("actual Stop commits");
    assert!(
        mixer.ring.receipt().is_none(),
        "the real Stop retains custody until its gate finishes"
    );
    assert_eq!(
        mixer.ends.snapshot.read().slots[0].state,
        SlotState::Playing
    );

    let mut held_envelope = None;
    for at in [129, 130] {
        let envelope = with_mixer(&mut mixer, &mut dispatcher, frame(at), |out| {
            track.apply(
                TrackCommand::Fade {
                    at: When::Next,
                    envelope: kithara_render::mock::envelope(CrossfadeSettings {
                        duration: Seconds(1.0),
                        ..CrossfadeSettings::default()
                    }),
                    dir: FadeDir::Out,
                },
                out,
            )
        })
        .expect("native envelope admission")
        .expect("actual envelope sequence");
        let [left, right] = &mut pcm;
        mixer
            .block_frames(frame(at), [&mut left[..1], &mut right[..1]])
            .expect("actual envelope block");
        let kithara_command::ScopedReceipt::Scope(scope, receipt) =
            mixer.ring.receipt().expect("immediate native Fade answer")
        else {
            panic!("the envelope belongs to the real deck scope");
        };
        assert_eq!(scope, mixer.scope);
        assert_eq!(
            receipt.seq(),
            envelope,
            "the earlier Stop is still committed without a terminal answer"
        );
        let (outcome, mut batch) = receipt.into();
        assert!(matches!(outcome, Outcome::Applied { at: applied, .. } if applied == frame(at)));
        assert!(
            matches!(batch.commands.as_slice(), [DeckPart::Fade { slot, dir: FadeDir::Out, .. }] if *slot == A)
        );
        if historical && at == 130 {
            held_envelope = Some((envelope, outcome, batch));
        } else {
            assert!(
                matches!(with_mixer(&mut mixer, &mut dispatcher, frame(at), |out| track.settle(TrackReceipt::Deck {
                seq: envelope, outcome: &outcome, batch: &mut batch,
            }, out)), Settled::Applied { seq, .. } if seq == envelope)
            );
            assert!(
                matches!(
                    with_mixer(&mut mixer, &mut dispatcher, frame(at), |out| track.settle(
                        TrackReceipt::Deck {
                            seq: envelope,
                            outcome: &outcome,
                            batch: &mut batch,
                        },
                        out
                    )),
                    Settled::Pending
                ),
                "the actual duplicate envelope does not move provenance twice"
            );
        }
        assert!(
            mixer.ring.receipt().is_none(),
            "the Stop has not answered after this envelope"
        );
    }

    if refused {
        let group = with_mixer(&mut mixer, &mut dispatcher, frame(131), |out| {
            out.together_owned(When::Next, |out| {
                if historical {
                    track.apply(TrackCommand::Pause { at: When::Next }, out)?;
                    let (seq, outcome, batch) = held_envelope
                        .as_mut()
                        .expect("actual historical Fade receipt");
                    assert!(matches!(track.settle(TrackReceipt::Deck {
                        seq: *seq, outcome, batch,
                    }, out), Settled::Applied { seq: answered, .. } if answered == *seq));
                } else {
                    track.apply(
                        TrackCommand::Fade {
                            at: When::Next,
                            envelope: kithara_render::mock::envelope(CrossfadeSettings {
                                duration: Seconds(1.0),
                                ..CrossfadeSettings::default()
                            }),
                            dir: FadeDir::Out,
                        },
                        out,
                    )?;
                }
                out.deck(
                    When::Next,
                    vec![DeckPart::Stop {
                        slot: B,
                        fade: Fade::Declick,
                    }],
                )?;
                Ok(())
            })
        });
        let seq = match group {
            Ok(((), Some(seq))) => {
                track.finish_group(Ok(seq));
                seq
            }
            Ok(((), None)) => panic!("the native coupled group is admitted"),
            Err((error, mut parts)) => {
                track.finish_group(Err(&mut parts));
                panic!("native coupled group: {error}");
            }
        };
        let [left, right] = &mut pcm;
        mixer
            .block_frames(frame(131), [&mut left[..1], &mut right[..1]])
            .expect("actual refused group block");
        let kithara_command::ScopedReceipt::Scope(_, receipt) =
            mixer.ring.receipt().expect("native group refusal")
        else {
            panic!("the refused group belongs to the real deck scope");
        };
        assert_eq!(receipt.seq(), seq);
        let (outcome, mut batch) = receipt.into();
        assert!(
            matches!(outcome, Outcome::Rejected(Rejection::Refused(DeckRefusal::Empty { slot })) if slot == B)
        );
        assert!(
            matches!(with_mixer(&mut mixer, &mut dispatcher, frame(131), |out| track.settle(TrackReceipt::Deck {
            seq, outcome: &outcome, batch: &mut batch,
        }, out)), Settled::Rejected { seq: answered, .. } if answered == seq)
        );
        assert!(
            mixer.ring.receipt().is_none(),
            "the original Stop still awaits its terminal answer"
        );
    } else {
        let [left, right] = &mut pcm;
        mixer
            .block_frames(frame(131), [&mut left[..1], &mut right[..1]])
            .expect("actual pending Stop frame");
        assert!(
            mixer.ring.receipt().is_none(),
            "the original Stop remains committed before resume"
        );
    }

    let resumed = with_mixer(&mut mixer, &mut dispatcher, frame(132), |out| {
        track.apply(
            TrackCommand::Fade {
                at: When::Next,
                envelope: kithara_render::mock::envelope(CrossfadeSettings {
                    duration: Seconds(0.0),
                    ..CrossfadeSettings::default()
                }),
                dir: FadeDir::In,
            },
            out,
        )
    })
    .expect("native resume admission")
    .expect("actual resumed entry");
    assert!(track.fade_starts_playback(Some(resumed)));
    let [left, right] = &mut pcm;
    mixer
        .block_frames(frame(132), [&mut left[..1], &mut right[..1]])
        .expect("actual native resume");
    let mut stopped = false;
    let mut started = false;
    while let Some(receipt) = mixer.ring.receipt() {
        let kithara_command::ScopedReceipt::Scope(_, receipt) = receipt else {
            panic!("playback belongs to the real deck scope");
        };
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        assert!(matches!(outcome, Outcome::Applied { .. }));
        if seq == stop {
            assert!(
                !started,
                "the interrupted Stop answers before the actual resumed Start"
            );
            assert!(batch.commands.iter().any(|part| matches!(part,
                DeckPart::Returned(Returned::Stopped { slot, .. }) if *slot == A)));
            stopped = true;
        } else {
            assert_eq!(seq, resumed);
            assert!(
                matches!(batch.commands.as_slice(), [DeckPart::Start { slot, fade: Fade::Crossfade(_) }] if *slot == A),
                "a settled transparent Fade cannot hide the committed native Stop: {batch:?}"
            );
            started = true;
        }
        with_mixer(&mut mixer, &mut dispatcher, frame(132), |out| {
            track.settle(
                TrackReceipt::Deck {
                    seq,
                    outcome: &outcome,
                    batch: &mut batch,
                },
                out,
            )
        });
    }
    assert!(stopped && started, "actual Stop and Start must both answer");
    assert_eq!(
        mixer.ends.snapshot.read().slots[0].state,
        SlotState::Playing
    );
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(132) }
    );

    let ordinary = with_mixer(&mut mixer, &mut dispatcher, frame(133), |out| {
        track.apply(
            TrackCommand::Fade {
                at: When::Next,
                envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                dir: FadeDir::In,
            },
            out,
        )
    })
    .expect("ordinary Fade admission")
    .expect("native ordinary Fade");
    let [left, right] = &mut pcm;
    mixer
        .block_frames(frame(133), [&mut left[..1], &mut right[..1]])
        .expect("ordinary native Fade");
    let kithara_command::ScopedReceipt::Scope(_, receipt) =
        mixer.ring.receipt().expect("ordinary Fade answer")
    else {
        panic!("ordinary Fade belongs to the real deck scope");
    };
    assert_eq!(receipt.seq(), ordinary);
    let (outcome, mut batch) = receipt.into();
    assert!(
        matches!(batch.commands.as_slice(), [DeckPart::Fade { slot, dir: FadeDir::In, .. }] if *slot == A)
    );
    with_mixer(&mut mixer, &mut dispatcher, frame(133), |out| {
        track.settle(
            TrackReceipt::Deck {
                seq: ordinary,
                outcome: &outcome,
                batch: &mut batch,
            },
            out,
        )
    });
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Playing { since: frame(132) }
    );
    with_mixer(&mut mixer, &mut dispatcher, frame(134), |out| {
        track.apply(TrackCommand::Release, out)
    })
    .expect("real release admission");
    let [left, right] = &mut pcm;
    mixer
        .block_frames(frame(134), [&mut left[..1], &mut right[..1]])
        .expect("actual custody release");
    settle_mixer(&mut track, &mut mixer, &mut dispatcher, frame(134));
    assert_eq!(mixer.ends.snapshot.read().slots[0].state, SlotState::Empty);
    assert_eq!(track.snapshot().status, TrackStatus::Released);
    assert!(
        track.playback_commands.is_empty(),
        "terminal and release answers retire native provenance custody"
    );
    drop(driver);
}
