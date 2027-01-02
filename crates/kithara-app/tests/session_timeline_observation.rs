#![cfg(not(target_arch = "wasm32"))]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    assets::{AssetStore, StorageBackend},
    beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION},
    host::{DeckId, Host, HostCommand, HostConfig, HostCore, HostSettings, HostSettingsChange},
    link::{
        GridAnswer, LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        LinkedHostDeck, TempoTrajectory,
    },
    output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError},
    platform::{
        CancelScope,
        sync::Arc,
        time::{Instant, sleep},
    },
    play::{
        PlayWorker, PlayWorkerConfig, PlayerFactory, Position, ResourcePrep, SyncStatus, Tempo,
    },
    queue::{
        CrossfadeLength::Seconds, CrossfadeSettings, Queue, QueueCommand, QueueConfig,
        QueueControl, QueueSettings, QueueSnapshot, TrackId, TrackSource, TrackStatus as RowStatus,
        Transition,
    },
    signal::{AudioSpec, SessionFrame},
};
use kithara_command::{Refused, Ticket, When};
use kithara_test_fixtures::{asset::Asset, assets};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
};

mod consts {
    use kithara::platform::time::Duration;

    pub(super) const BLOCK_FRAMES: u32 = 512;
    pub(super) const BLOCK_YIELD: Duration = Duration::from_millis(1);
    pub(super) const LEAD_FRAMES: u64 = 4_096;
    pub(super) const POLL: Duration = Duration::from_millis(20);
    pub(super) const SAMPLE_RATE: u32 = 44_100;
    pub(super) const SETTLE: Duration = Duration::from_secs(20);
}

type Session = LinkedHost<TestPools, HostCore<TestPools, LinkedHostDeck<TestPools>>>;
type Deck = Queue<TestPools, LinkedFactory<PlayerFactory>>;

#[derive(Default)]
struct PeakSink {
    peak: f32,
}

impl RenderSink for PeakSink {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        for &sample in samples {
            self.peak = self.peak.max(sample.abs());
        }
        Ok(())
    }
}

fn grid() -> BeatGridModel {
    BeatGridModel::try_from(RawBeatGrid {
        schema_version: SCHEMA_VERSION,
        model_id: "observation".to_owned(),
        revision: 1,
        state: BeatGridState::Final,
        duration: None,
        bpm: 120.0,
        beats: (0..260u32)
            .map(|ordinal| GridBeat {
                at: f64::from(ordinal) * 0.5,
                ordinal: i64::from(ordinal),
            })
            .collect(),
        meter: None,
    })
    .expect("two-beat spacing is a grid")
}

#[kithara::allow_block]
fn settle_ticket<R, T>(ticket: Ticket<R, T>) -> Option<Result<T, Refused<R>>> {
    ticket.wait_until(Instant::now() + consts::SETTLE).ok()
}

struct Rig {
    host: Option<Host<TestPools, Session>>,
    trajectory: TempoTrajectory,
    worker: Option<PlayWorker<TestPools>>,
    store: Option<AssetStore<TestPools>>,
    decks: Vec<(DeckId, QueueControl<TestPools>)>,
    position: u64,
    last_peak: f32,
    store_dir: Option<TestTempDir>,
}

impl Drop for Rig {
    #[kithara::allow_block]
    fn drop(&mut self) {
        self.decks.clear();
        drop(self.host.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.shutdown_and_join();
        }
        drop(self.store.take());
        drop(self.store_dir.take());
    }
}

impl Rig {
    #[kithara::allow_block]
    fn new(count: usize) -> Self {
        let region = pools();
        let store_dir = TestTempDir::new();
        let store = AssetStore::builder(region.clone())
            .backend(StorageBackend::Disk {
                root: store_dir.path().to_path_buf(),
            })
            .build();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(region.clone()).build());
        let settings = HostSettings::builder()
            .sample_rate(NonZeroU32::new(consts::SAMPLE_RATE).expect("fixture sample rate"))
            .build();
        let trajectory = settings.trajectory();
        let host: Host<TestPools, Session> = Host::layered(
            HostConfig::offline(region).settings(settings).build(),
            |core| LinkedHost::new(LinkedHostConfig::builder().inner(core).build()),
        )
        .expect("a linked offline Host");
        let mut rig = Self {
            trajectory,
            host: Some(host),
            worker: Some(worker),
            store: Some(store),
            decks: Vec::new(),
            position: 0,
            last_peak: 0.0,
            store_dir: Some(store_dir),
        };
        for _ in 0..count {
            let _ = rig.insert();
        }
        rig
    }

    fn deck(&self) -> Deck {
        Queue::new(
            QueueConfig::with_factory(LinkedFactory::new(
                LinkedConfig::builder()
                    .inner(PlayerFactory)
                    .trajectory(self.trajectory.clone())
                    .build(),
            ))
            .settings(
                QueueSettings::builder()
                    .crossfade(CrossfadeSettings {
                        duration: Seconds(1.0),
                        ..Default::default()
                    })
                    .build(),
            )
            .prep(
                ResourcePrep::builder()
                    .worker(self.worker.as_ref().expect("rig open").clone())
                    .build(),
            )
            .store(self.store.as_ref().expect("rig open").clone())
            .max_concurrent_loads(NonZeroUsize::new(8).expect("loader cap"))
            .build(),
        )
    }

    #[kithara::allow_block]
    fn insert(&mut self) -> (DeckId, QueueControl<TestPools>) {
        let deck = self.deck();
        let owned = self
            .host
            .as_mut()
            .expect("rig open")
            .insert(deck)
            .expect("a linked deck registers");
        let handle = (owned.id(), owned.control().clone());
        self.decks.push(handle.clone());
        handle
    }

    #[kithara::allow_block]
    fn render_block(&mut self) {
        let host = self.host.as_mut().expect("rig open");
        let rate =
            NonZeroU32::new(host.output_sample_rate().output()).expect("a non-zero output rate");
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(rate))
            .frames(self.position..self.position + u64::from(consts::BLOCK_FRAMES))
            .build();
        let cancel = CancelScope::new(None);
        let mut sink = PeakSink::default();
        host.render(&request, &cancel.token(), &mut sink)
            .expect("the offline Host renders a block");
        self.last_peak = sink.peak;
        self.position += u64::from(consts::BLOCK_FRAMES);
    }

    async fn block(&mut self) {
        self.render_block();
        sleep(consts::BLOCK_YIELD).await;
    }

    async fn wait(
        &mut self,
        control: &QueueControl<TestPools>,
        rendered: bool,
        what: &str,
        mut done: impl FnMut(&QueueSnapshot<TestPools>) -> bool,
    ) -> Arc<QueueSnapshot<TestPools>> {
        let deadline = Instant::now() + consts::SETTLE;
        loop {
            let snapshot = control.snapshot();
            if done(&snapshot) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "the deck never reached {what} (frame={:?}, current={:?}, playing={}, sync={:?})",
                snapshot.session_frame,
                snapshot.current,
                snapshot.is_playing(),
                snapshot.track.as_ref().and_then(|track| track.sync),
            );
            if rendered {
                self.block().await;
            } else {
                sleep(consts::POLL).await;
            }
        }
    }

    #[kithara::allow_block]
    fn ask(&mut self, command: LinkedHostCommand<TestPools>) {
        let _ = self
            .host
            .as_mut()
            .expect("rig open")
            .ask(command)
            .expect("the Host admits a command");
    }

    async fn prepare(&mut self, control: &QueueControl<TestPools>, asset: Asset) -> TrackId {
        let id = TrackId::allocate();
        let path = kithara::platform::tokio::task::spawn_blocking(move || {
            asset
                .path()
                .expect("a fixture path")
                .to_string_lossy()
                .into_owned()
        })
        .await
        .expect("the fixture path task completes");
        let _ = control
            .post(QueueCommand::Append {
                id,
                source: TrackSource::Uri(path),
                position: Position::ZERO,
            })
            .expect("the queue accepts an append");
        self.wait(control, true, "the appended track loads", |_| {
            control.track(id).is_some_and(|entry| {
                matches!(entry.status, RowStatus::Loaded | RowStatus::Consumed)
            })
        })
        .await;
        id
    }

    async fn start(&mut self, control: &QueueControl<TestPools>, id: TrackId) {
        let _ = control
            .post(QueueCommand::Select {
                id,
                transition: Transition::None,
            })
            .expect("the queue accepts a selection");
        let _ = control
            .post(QueueCommand::Play { at: When::Next })
            .expect("the queue accepts a start");
        self.wait(control, true, "consumed PCM", |snapshot| {
            snapshot
                .track
                .as_ref()
                .is_some_and(|track| track.item == id && track.consumed_epoch.is_some())
        })
        .await;
    }

    async fn close(mut self) {
        let decks = std::mem::take(&mut self.decks);
        let host = self.host.take();
        let worker = self.worker.take();
        let store = self.store.take();
        let store_dir = self.store_dir.take();
        kithara::platform::tokio::task::spawn_blocking(move || {
            drop(decks);
            drop(host);
            let joined = worker.as_ref().map(PlayWorker::shutdown_and_join);
            drop(worker);
            drop(store);
            drop(store_dir);
            joined
        })
        .await
        .expect("the join task completes")
        .expect("worker present")
        .expect("the playback worker returns its tasks");
    }
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn two_decks_tempo_change_and_third_track_insertion_without_ui_cadence() {
    let mut rig = Rig::new(2);
    let (deck_a, control_a) = rig.decks[0].clone();
    let (deck_b, control_b) = rig.decks[1].clone();
    let first = rig
        .prepare(&control_a, assets::constant_wav_quiet_120s())
        .await;
    let second = rig
        .prepare(&control_b, assets::constant_wav_quiet_120s())
        .await;
    rig.start(&control_a, first).await;
    rig.start(&control_b, second).await;

    rig.ask(LinkedHostCommand::Sync {
        deck: deck_a,
        on: true,
    });
    rig.ask(LinkedHostCommand::Sync {
        deck: deck_b,
        on: true,
    });

    let waiting = rig
        .wait(
            &control_a,
            true,
            "sync requested before any grid",
            |snapshot| {
                snapshot
                    .track
                    .as_ref()
                    .and_then(|track| track.sync)
                    .is_some_and(|sync| sync.requested)
            },
        )
        .await;
    let waiting_sync = waiting
        .track
        .as_ref()
        .and_then(|track| track.sync)
        .expect("a linked observation");
    assert!(waiting_sync.requested, "the deck publishes its intent");
    assert!(
        matches!(waiting_sync.status, SyncStatus::WaitingForGrid { .. }),
        "a deck without a grid waits for one: {:?}",
        waiting_sync.status
    );
    assert!(
        !matches!(waiting_sync.status, SyncStatus::On),
        "no grid means no confirmed sync"
    );

    rig.ask(LinkedHostCommand::Grid {
        deck: deck_a,
        answer: GridAnswer {
            item: first,
            model: Ok(grid()),
        },
    });
    rig.ask(LinkedHostCommand::Grid {
        deck: deck_b,
        answer: GridAnswer {
            item: second,
            model: Ok(grid()),
        },
    });

    let synced = rig
        .wait(
            &control_a,
            true,
            "the grid lands and both decks sync",
            |snapshot| {
                let b_synced = control_b
                    .snapshot()
                    .track
                    .as_ref()
                    .and_then(|track| track.sync)
                    .is_some_and(|sync| matches!(sync.status, SyncStatus::On));
                b_synced
                    && snapshot
                        .track
                        .as_ref()
                        .and_then(|track| track.sync)
                        .is_some_and(|sync| matches!(sync.status, SyncStatus::On))
            },
        )
        .await;
    let synced_track = synced.track.as_ref().expect("the shown voice");
    assert!(
        synced_track.consumed_epoch.is_some(),
        "a synced deck holds a confirmed playhead"
    );
    assert_eq!(
        synced_track.sync.expect("a linked observation").accepted,
        None,
        "no Host tempo revision exists before the first tempo edit"
    );
    let frame_before = synced
        .session_frame
        .expect("the Host clock reaches the queue");

    let first_tempo = Tempo::new(132.0).expect("a tempo");
    rig.ask(LinkedHostCommand::Host(HostCommand::Configure(
        HostSettingsChange::Tempo(first_tempo),
        When::Next,
    )));
    let first_retimed = rig
        .wait(
            &control_a,
            true,
            "the first tempo revision reaches both decks",
            |snapshot| {
                let b_snap = control_b.snapshot();
                assert!(
                    snapshot.current.is_some() && b_snap.current.is_some(),
                    "sounding deck ended during first tempo negotiation (a={:?}, b={:?})",
                    snapshot.track.as_ref().and_then(|track| track.sync),
                    b_snap.track.as_ref().and_then(|track| track.sync),
                );
                let b_accepted = b_snap
                    .track
                    .as_ref()
                    .and_then(|track| track.sync)
                    .is_some_and(|sync| {
                        matches!(sync.status, SyncStatus::On) && sync.accepted.is_some()
                    });
                b_accepted
                    && snapshot
                        .track
                        .as_ref()
                        .and_then(|track| track.sync)
                        .is_some_and(|sync| {
                            matches!(sync.status, SyncStatus::On) && sync.accepted.is_some()
                        })
            },
        )
        .await;
    let before = first_retimed
        .track
        .as_ref()
        .and_then(|track| track.sync)
        .expect("a linked observation")
        .accepted
        .expect("the first Host tempo revision");

    let target = Tempo::new(150.0).expect("a tempo");
    rig.ask(LinkedHostCommand::Host(HostCommand::Configure(
        HostSettingsChange::Tempo(target),
        When::Next,
    )));

    let retimed = rig
        .wait(
            &control_a,
            true,
            "the second tempo revision reaches both decks",
            |snapshot| {
                let b_snap = control_b.snapshot();
                assert!(
                    snapshot.current.is_some() && b_snap.current.is_some(),
                    "sounding deck ended during second tempo negotiation (a={:?}, b={:?})",
                    snapshot.track.as_ref().and_then(|track| track.sync),
                    b_snap.track.as_ref().and_then(|track| track.sync),
                );
                let b_retimed = b_snap
                    .track
                    .as_ref()
                    .and_then(|track| track.sync)
                    .is_some_and(|sync| {
                        matches!(sync.status, SyncStatus::On)
                            && sync.accepted.is_some_and(|accepted| accepted != before)
                    });
                b_retimed
                    && snapshot
                        .track
                        .as_ref()
                        .and_then(|track| track.sync)
                        .is_some_and(|sync| {
                            matches!(sync.status, SyncStatus::On)
                                && sync.accepted.is_some_and(|accepted| accepted != before)
                        })
            },
        )
        .await;
    let after = retimed
        .track
        .as_ref()
        .and_then(|track| track.sync)
        .expect("a linked observation")
        .accepted
        .expect("the retimed program names a Host revision");
    assert!(
        after.1.get() > before.1.get(),
        "the accepted revision follows the Host tempo edit"
    );
    let frame_after = retimed
        .session_frame
        .expect("the Host clock reaches the queue");
    assert!(
        frame_after > frame_before,
        "the session frame advances monotonically"
    );

    let before_third_peak = rig.last_peak;
    let (deck_c, control_c) = rig.insert();
    let third = rig
        .prepare(&control_c, assets::constant_wav_loud_30s())
        .await;
    let _ = control_c
        .post(QueueCommand::Select {
            id: third,
            transition: Transition::None,
        })
        .expect("select third track");
    let _ = control_c
        .post(QueueCommand::Pause { at: When::Next })
        .expect("pause third track before scheduled launch");
    rig.wait(&control_c, true, "third track seated paused", |snapshot| {
        control_c
            .current_signal_origin()
            .is_some_and(|(item, _)| item == third)
            && snapshot
                .track
                .as_ref()
                .is_some_and(|track| track.item == third)
            && !snapshot.is_playing()
    })
    .await;
    rig.ask(LinkedHostCommand::Sync {
        deck: deck_c,
        on: true,
    });
    rig.ask(LinkedHostCommand::Grid {
        deck: deck_c,
        answer: GridAnswer {
            item: third,
            model: Ok(grid()),
        },
    });
    let launch_bound = rig.position + 8 * consts::LEAD_FRAMES + 137;
    let launch_at = SessionFrame::new(i64::try_from(launch_bound).expect("launch session frame"));
    let play_ticket = control_c
        .post(QueueCommand::Play {
            at: When::At(launch_at),
        })
        .expect("schedule exact future launch");
    let play_outcome = settle_ticket(play_ticket);
    assert!(
        matches!(play_outcome, Some(Ok(_))),
        "owner admits scheduled third-deck launch: {play_outcome:?}"
    );
    let scheduled = rig
        .wait(
            &control_c,
            true,
            "third deck publishes scheduled launch frame before consumption",
            |snapshot| {
                snapshot
                    .track
                    .as_ref()
                    .and_then(|track| track.sync)
                    .is_some_and(|sync| matches!(sync.status, SyncStatus::Scheduled { .. }))
            },
        )
        .await;
    let scheduled_track = scheduled
        .track
        .as_ref()
        .expect("scheduled third-deck snapshot");
    let SyncStatus::Scheduled { at: scheduled_at } = scheduled_track
        .sync
        .expect("scheduled sync observation")
        .status
    else {
        panic!("expected SyncStatus::Scheduled");
    };
    assert!(
        scheduled_at >= launch_at,
        "resolved in-phase entry {scheduled_at:?} respects requested bound {launch_at:?}"
    );
    assert_eq!(
        scheduled_track.consumed_epoch, None,
        "scheduled future launch is not actual before consumption"
    );
    let scheduled_u64 =
        u64::try_from(i64::from(scheduled_at)).expect("non-negative scheduled frame");
    let launch_deadline = Instant::now() + consts::SETTLE;
    while rig.position + u64::from(consts::BLOCK_FRAMES) <= scheduled_u64 {
        assert!(
            Instant::now() < launch_deadline,
            "third deck never reached scheduled frame {scheduled_u64} (at {})",
            rig.position
        );
        rig.block().await;
        assert!(
            rig.last_peak <= before_third_peak * 1.5,
            "third deck stays silent before its published scheduled block: {} vs {}",
            rig.last_peak,
            before_third_peak
        );
    }
    rig.block().await;
    assert!(
        rig.last_peak > before_third_peak * 2.0,
        "loud third deck sounds in the exact published scheduled block (a one-block-late start fails): {} vs {}",
        rig.last_peak,
        before_third_peak
    );
    let joined = rig
        .wait(
            &control_c,
            true,
            "the third deck joins synchronized on the running Host",
            |snapshot| {
                snapshot
                    .track
                    .as_ref()
                    .and_then(|track| track.sync)
                    .is_some_and(|sync| matches!(sync.status, SyncStatus::On))
            },
        )
        .await;
    let joined_track = joined
        .track
        .as_ref()
        .expect("the joined deck shows a voice");
    assert_eq!(
        joined_track.item, third,
        "the joined deck owns its identity"
    );
    assert!(
        joined_track.consumed_epoch.is_some(),
        "the joined deck confirms its own playhead"
    );
    let pos_before = joined_track.position;
    let third_frame_before = joined
        .session_frame
        .expect("third deck session frame before advance");
    for _ in 0..8 {
        rig.block().await;
    }
    let advanced = control_c.snapshot();
    let advanced_track = advanced
        .track
        .as_ref()
        .expect("third deck voice after advance");
    let third_frame_after = advanced
        .session_frame
        .expect("third deck session frame after advance");
    assert!(
        advanced_track.position > pos_before,
        "third deck source position advances without UI cadence"
    );
    let elapsed_session = f64::from(
        u32::try_from(
            third_frame_after
                .frames_since(third_frame_before)
                .expect("forward session frame"),
        )
        .expect("frame delta"),
    ) / f64::from(consts::SAMPLE_RATE);
    let observed_ratio = (advanced_track.position - pos_before).as_secs_f64() / elapsed_session;
    assert!(
        (observed_ratio - (150.0 / 120.0)).abs() < 0.15,
        "third deck follows the 150/120 BPM source law: {observed_ratio}"
    );
    let sounding = control_a.snapshot();
    assert_eq!(
        sounding.track.as_ref().expect("the sounding voice").item,
        first,
        "the running deck keeps its voice while another joins"
    );

    drop(control_a);
    drop(control_b);
    drop(control_c);
    rig.close().await;
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn loaded_without_start_pending_seek_overlap_and_superseded_transition() {
    let mut rig = Rig::new(1);
    let control = rig.decks[0].1.clone();
    let first = rig
        .prepare(&control, assets::constant_wav_quiet_120s())
        .await;
    let _ = control
        .post(QueueCommand::Select {
            id: first,
            transition: Transition::None,
        })
        .expect("the queue accepts a selection");
    let _ = control
        .post(QueueCommand::Pause { at: When::Next })
        .expect("the queue accepts a pause");

    let loaded = rig
        .wait(&control, true, "the selected voice shows", |snapshot| {
            control
                .current_signal_origin()
                .is_some_and(|(item, _)| item == first)
                && snapshot
                    .track
                    .as_ref()
                    .is_some_and(|track| track.item == first)
                && !snapshot.is_playing()
        })
        .await;
    let shown = loaded.track.as_ref().expect("the shown voice");
    assert_eq!(
        shown.consumed_epoch, None,
        "a loaded voice without a start has no confirmed playhead"
    );
    assert!(
        shown.mark.is_none(),
        "no consumed mark confirms an unstarted voice"
    );

    let seek = loaded.seek_command(1.0).expect("a bound seek");
    match &seek {
        QueueCommand::SeekTrack {
            item,
            signal_origin,
            segment,
            to,
        } => {
            let (bound_item, origin) = control
                .current_signal_origin()
                .expect("the current receiver");
            assert_eq!(*item, shown.item);
            assert_eq!(*item, bound_item);
            assert_eq!(*signal_origin, origin);
            assert_eq!(*segment, shown.segment);
            assert!((to.as_secs_f64() - 1.0).abs() < f64::EPSILON);
        }
        _ => panic!("a shown voice binds its seek to that voice"),
    }
    let _ = control.post(seek).expect("the queue accepts a bound seek");

    let pending = rig
        .wait(
            &control,
            false,
            "the queue reports the pending seek",
            |snapshot| snapshot.requested_position.is_some(),
        )
        .await;
    let reported = pending
        .requested_position
        .expect("a reported seek target")
        .as_secs_f64();
    assert!(
        (reported - 1.0).abs() < f64::EPSILON,
        "the pending seek publishes its requested position"
    );
    let held = pending.track.as_ref().expect("the shown voice");
    assert_eq!(
        held.consumed_epoch, None,
        "a pending seek does not confirm a consumed position"
    );
    assert!(
        held.mark.is_none(),
        "a pending seek does not confirm a consumed mark"
    );

    let stale = control
        .snapshot()
        .seek_command(2.0)
        .expect("a seek bound to the shown voice");
    let second = rig.prepare(&control, assets::constant_wav_loud_30s()).await;
    let _ = control
        .post(QueueCommand::Select {
            id: second,
            transition: Transition::None,
        })
        .expect("the queue accepts the replacement selection");
    let _ = control
        .post(QueueCommand::Pause { at: When::Next })
        .expect("the queue accepts pause on replacement");
    let switched = rig
        .wait(&control, true, "the replacement voice shows", |snapshot| {
            control
                .current_signal_origin()
                .is_some_and(|(item, _)| item == second)
                && snapshot
                    .track
                    .as_ref()
                    .is_some_and(|track| track.item == second)
                && !snapshot.is_playing()
        })
        .await;
    assert_eq!(
        switched.requested_position, None,
        "the replaced voice drops its pending seek"
    );

    let refusal = settle_ticket(control.post(stale).expect("the queue accepts the post"));
    assert!(
        matches!(refusal, Some(Err(Refused::Owner(_)))),
        "a seek bound to the replaced voice cannot reach the new one: {refusal:?}"
    );
    let after = control.snapshot();
    assert_eq!(
        after.track.as_ref().expect("the replacement voice").item,
        second
    );
    assert_eq!(
        after.requested_position, None,
        "a late command from the old segment cannot move the new voice"
    );

    let third = rig
        .prepare(&control, assets::constant_wav_quiet_30s())
        .await;
    let _ = control
        .post(QueueCommand::Play { at: When::Next })
        .expect("the queue accepts a start");
    rig.wait(
        &control,
        true,
        "the replacement voice consumes PCM",
        |snapshot| {
            snapshot
                .track
                .as_ref()
                .is_some_and(|track| track.item == second && track.consumed_epoch.is_some())
        },
    )
    .await;

    let at = SessionFrame::new(
        i64::try_from(rig.position + 4 * consts::LEAD_FRAMES).expect("a session frame"),
    );
    let first_arm = control
        .post(QueueCommand::Next {
            transition: Transition::Crossfade,
            at: When::At(at),
        })
        .expect("the queue arms a future crossfade");
    let first_outcome = settle_ticket(first_arm);
    assert!(
        matches!(first_outcome, Some(Ok(Some(_)))),
        "the first future crossfade is admitted with a pending handover: {first_outcome:?}"
    );
    rig.block().await;
    rig.block().await;

    let replacement_arm = control
        .post(QueueCommand::Next {
            transition: Transition::None,
            at: When::At(at),
        })
        .expect("the queue arms the same-frame replacement");
    let replacement_outcome = settle_ticket(replacement_arm);
    assert!(
        matches!(replacement_outcome, Some(Ok(_))),
        "the same-frame hard cut replaces the pending crossfade: {replacement_outcome:?}"
    );

    let replaced = rig
        .wait(
            &control,
            true,
            "the superseded transition publishes",
            |snapshot| snapshot.superseded_transition().is_some(),
        )
        .await;
    assert_eq!(
        replaced.superseded_transition(),
        Some((third, third)),
        "the snapshot reports the superseded transition"
    );

    let landed = rig
        .wait(
            &control,
            true,
            "the replacement transition executes past its boundary",
            |snapshot| {
                snapshot
                    .track
                    .as_ref()
                    .is_some_and(|track| track.item == third && track.consumed_epoch.is_some())
            },
        )
        .await;
    assert_eq!(landed.track.as_ref().expect("the landed voice").item, third);
    assert!(
        !control.is_crossfading(),
        "the hard-cut replacement executes without the superseded 1s crossfade"
    );

    let fourth = rig.prepare(&control, assets::constant_wav_loud_8s()).await;
    let next_at = SessionFrame::new(
        i64::try_from(rig.position + consts::LEAD_FRAMES).expect("future session frame"),
    );
    let armed_fourth = control
        .post(QueueCommand::Next {
            transition: Transition::Crossfade,
            at: When::At(next_at),
        })
        .expect("arm future transition to fourth");
    assert!(
        matches!(settle_ticket(armed_fourth), Some(Ok(_))),
        "future transition to fourth is admitted"
    );
    rig.wait(
        &control,
        false,
        "armed fourth transition publishes",
        |snap| snap.track.as_ref().is_some_and(|t| t.item == third),
    )
    .await;
    let immediate_replace = control
        .post(QueueCommand::Select {
            id: second,
            transition: Transition::None,
        })
        .expect("immediate Select replaces armed future transition");
    assert!(
        matches!(settle_ticket(immediate_replace), Some(Ok(_))),
        "immediate Select is admitted"
    );
    let immediate_superseded = rig
        .wait(
            &control,
            true,
            "immediate replacement publishes supersession pair",
            |snapshot| snapshot.superseded_transition() == Some((fourth, second)),
        )
        .await;
    assert_eq!(
        immediate_superseded.superseded_transition(),
        Some((fourth, second)),
        "immediate Select reports superseding the armed future transition"
    );

    rig.wait(&control, true, "second becomes current again", |snap| {
        snap.track.as_ref().is_some_and(|t| t.item == second)
    })
    .await;
    let resume_at = SessionFrame::new(
        i64::try_from(rig.position + consts::LEAD_FRAMES).expect("future session frame"),
    );
    let armed_before_resume = control
        .post(QueueCommand::Next {
            transition: Transition::Crossfade,
            at: When::At(resume_at),
        })
        .expect("arm future transition before resume_current");
    assert!(
        matches!(settle_ticket(armed_before_resume), Some(Ok(_))),
        "future transition before resume_current is admitted"
    );
    let resume_current = control
        .post(QueueCommand::Select {
            id: second,
            transition: Transition::None,
        })
        .expect("Select(current) cancels armed future transition via resume_current");
    assert!(
        matches!(settle_ticket(resume_current), Some(Ok(_))),
        "resume_current is admitted"
    );
    let resumed = rig
        .wait(
            &control,
            true,
            "resume_current publishes supersession of cancelled target",
            |snapshot| snapshot.superseded_transition() == Some((third, second)),
        )
        .await;
    assert_eq!(
        resumed.superseded_transition(),
        Some((third, second)),
        "Select(current) reports superseding the cancelled future transition"
    );

    drop(control);
    rig.close().await;
}
