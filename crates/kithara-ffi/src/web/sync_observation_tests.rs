use std::num::NonZeroU32;

use ::kithara::{
    events::TrackId,
    host::{
        DEFAULT_MAX_SAMPLE_RATE, Host, HostCommand, HostConfig, HostCore, HostSettings,
        HostSettingsChange, production_fx_rack, production_master_fx, wasm,
    },
    link::{
        LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        LinkedHostDeck, Unlinked,
    },
    platform::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::Duration,
    },
    play::{
        Bound, DeckPart, Outbox, PlayError, PlayWorker, PlayWorkerConfig, Player, PlayerConfig,
        PlayerFactory, PlayerImpl, Position, ResourcePrep, Settled, SyncObservation, SyncStatus,
        Tempo, Track, TrackCommand, TrackFactory, TrackReceipt, TrackSettings, TrackSettingsChange,
        TrackSnapshot,
    },
    queue::{Queue, QueueCommand, QueueConfig, QueueControl, TrackSource, Transition},
    render::{LaneFrame, bridge::SlotMark},
    signal::{FrameCount, SessionEpoch, SessionFrame},
    sync::SpeedCurve,
};
use kithara_command::{Refused, Seq, When, mailbox};
use kithara_test_utils::{kithara, wait_until};

use crate::pools::{self, FfiPools, Pools};

type LinkedOwner = LinkedHost<FfiPools, HostCore<FfiPools, LinkedHostDeck<FfiPools>>>;
type LinkedQueue = Queue<FfiPools, LinkedFactory<PlayerFactory>>;
type StaleQueue = Queue<FfiPools, StaleEpochFactory>;

const DEADLINE: Duration = Duration::from_secs(30);

struct StaleEpochFactory {
    seq: Seq,
}

impl TrackFactory for StaleEpochFactory {
    type Track = StaleEpochTrack;

    fn track(&self, config: PlayerConfig) -> Result<Self::Track, PlayError> {
        Ok(StaleEpochTrack {
            inner: PlayerImpl::new(config)?,
            seq: self.seq,
        })
    }
}

struct StaleEpochTrack {
    inner: PlayerImpl,
    seq: Seq,
}

impl Player for StaleEpochTrack {
    type Command = TrackCommand;
    type Snapshot = TrackSnapshot;

    fn apply(
        &mut self,
        command: Self::Command,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        self.inner.apply(command, out)
    }

    fn entry(&self, bound: Bound) -> Option<SessionFrame> {
        self.inner.entry(bound)
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, out: &mut Outbox<'_>) -> Settled {
        self.inner.settle(receipt, out)
    }

    fn snapshot(&self) -> Self::Snapshot {
        let mut snap = self.inner.snapshot();
        snap.mark = Some(SlotMark {
            session: SessionFrame::new(0),
            lane: LaneFrame {
                segment: snap.segment,
                frame: 512,
            },
            position: Duration::from_millis(12),
        });
        snap.consumed_epoch = Some(SessionEpoch::new(999));
        snap.sync = Some(SyncObservation {
            requested: true,
            status: SyncStatus::On,
            accepted: Some((SessionEpoch::new(999), self.seq)),
        });
        snap
    }

    fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>) {
        self.inner.tick(now, out);
    }
}

impl Track for StaleEpochTrack {
    fn admit(
        &mut self,
        change: TrackSettingsChange,
        at: When<SessionFrame>,
        out: &Outbox<'_>,
    ) -> Result<Option<usize>, PlayError> {
        self.inner.admit(change, at, out)
    }

    fn cue(
        &mut self,
        position: Position,
        speed: SpeedCurve,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        self.inner.cue(position, speed, out)
    }

    fn finish_group(&mut self, result: Result<Seq, &mut Vec<DeckPart>>) {
        self.inner.finish_group(result);
    }

    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>> {
        self.inner.lane_receipt()
    }

    fn planned(
        &self,
        at: SessionFrame,
        sample_rate: NonZeroU32,
    ) -> Result<(Position, f64), PlayError> {
        self.inner.planned(at, sample_rate)
    }

    fn planned_end(&self, sample_rate: NonZeroU32) -> Result<Option<SessionFrame>, PlayError> {
        self.inner.planned_end(sample_rate)
    }

    fn planned_law(&self, at: SessionFrame) -> Result<SpeedCurve, PlayError> {
        self.inner.planned_law(at)
    }

    fn prepare_entry(&mut self, at: SessionFrame, out: &mut Outbox<'_>) -> Result<bool, PlayError> {
        self.inner.prepare_entry(at, out)
    }

    fn prepared_speed(&self) -> Option<&SpeedCurve> {
        self.inner.prepared_speed()
    }

    fn projected(&self) -> TrackSettings {
        self.inner.projected()
    }

    fn seek_applied(&mut self, seq: Seq) -> Option<bool> {
        self.inner.seek_applied(seq)
    }

    fn source_closed(&self) -> bool {
        self.inner.source_closed()
    }

    fn source_request(&self) -> Option<Seq> {
        self.inner.source_request()
    }

    fn wants_output(&self) -> bool {
        self.inner.wants_output()
    }
}

fn stale_queue(region: Pools, seq: Seq) -> StaleQueue {
    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(PlayWorkerConfig::builder(region).build()))
        .build();
    StaleQueue::new(
        QueueConfig::with_factory(StaleEpochFactory { seq })
            .prep(prep)
            .build(),
    )
}

#[derive(Clone, Copy)]
enum Step {
    Sync(bool),
    Toggle,
    ResetHostTempo,
}

#[derive(Clone, Default)]
struct Progress {
    posted: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
}

fn linked_host() -> (Host<FfiPools, LinkedOwner>, Pools, HostSettings) {
    let region = pools::build().expect("resource pools");
    let settings = HostSettings::default();
    let config = HostConfig::builder(region.clone())
        .fx_rack(production_fx_rack(
            settings.sample_rate(),
            DEFAULT_MAX_SAMPLE_RATE,
        ))
        .master_fx(production_master_fx())
        .build();
    let host = Host::<FfiPools, LinkedOwner>::layered(config, |core| {
        LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
    })
    .expect("browser Host");
    (host, region, settings)
}

fn linked_queue(region: Pools, settings: HostSettings) -> LinkedQueue {
    let factory = LinkedFactory::new(
        LinkedConfig::builder()
            .inner(PlayerFactory)
            .trajectory(settings.trajectory())
            .build(),
    );
    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(PlayWorkerConfig::builder(region).build()))
        .build();
    LinkedQueue::new(QueueConfig::with_factory(factory).prep(prep).build())
}

fn spawn_worker(
    sender: wasm::HostSender<FfiPools, LinkedOwner>,
    queue: LinkedQueue,
    stale: Option<StaleQueue>,
    steps: &[Step],
    progress: &Progress,
    interleave: bool,
) {
    let steps = steps.to_vec();
    let posted = Arc::clone(&progress.posted);
    let reads = Arc::clone(&progress.reads);
    let done = Arc::clone(&progress.done);
    std::mem::forget(thread::spawn_named(
        "kithara-ffi-linked-worker",
        move || {
            thread::keep_worker_alive();
            let mut host = wasm::remote_host(sender);
            let deck = host.insert(queue).expect("linked queue registration");
            let _stale_deck = stale.map(|queue| {
                host.insert(Unlinked::new(queue))
                    .expect("stale epoch queue registration")
            });
            let id = deck.id();
            for (index, step) in steps.into_iter().enumerate() {
                let command = match step {
                    Step::Sync(on) => LinkedHostCommand::Sync { deck: id, on },
                    Step::Toggle => LinkedHostCommand::ToggleSync { deck: id },
                    Step::ResetHostTempo => LinkedHostCommand::Host(HostCommand::Configure(
                        HostSettingsChange::Tempo(Tempo::new(132.0).expect("valid tempo")),
                        When::Next,
                    )),
                };
                host.send(command).expect("linked owner command");
                let sent = index + 1;
                posted.store(sent, Ordering::Release);
                if interleave {
                    while reads.load(Ordering::Acquire) < sent {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            }
            while reads.load(Ordering::Acquire) == 0 {
                thread::sleep(Duration::from_millis(1));
            }
            done.store(true, Ordering::Release);
        },
    ));
}

async fn drain_until(
    receiver: &wasm::HostReceiver<FfiPools, LinkedOwner>,
    control: &QueueControl<FfiPools>,
    progress: &Progress,
    label: &str,
) {
    wait_until(DEADLINE, label, || {
        let current_posted = progress.posted.load(Ordering::Acquire);
        if current_posted > progress.reads.load(Ordering::Acquire) {
            let pre_tick = control.snapshot();
            let _ = pre_tick.sync_default;
            progress.reads.store(current_posted, Ordering::Release);
        }
        wasm::tick_and_poll(receiver);
        let published = control.snapshot();
        progress.done.load(Ordering::Acquire) && published.session_frame.is_some()
    })
    .await
    .expect("the Worker bridge publishes a session frame");
}

#[kithara::test(wasm, timeout(Long))]
async fn web_linked_worker_bridge_orders_rapid_toggles_and_publishes_sync_default() {
    thread::set_wasm_shim_name("wasm-bindgen-test");
    let (host, region, settings) = linked_host();
    let (sender, receiver) = wasm::worker_host_channel(&host).expect("worker host channel");
    let queue = linked_queue(region, settings);
    let control = queue.control();
    let progress = Progress::default();
    assert_eq!(control.snapshot().sync_default, Some(false));

    spawn_worker(
        sender,
        queue,
        None,
        &[Step::Sync(true), Step::Toggle, Step::Toggle],
        &progress,
        false,
    );
    drain_until(&receiver, &control, &progress, "linked owner publication").await;
    wasm::tick_and_poll(&receiver);

    let published = control.snapshot();
    assert_eq!(progress.posted.load(Ordering::Acquire), 3);
    assert_eq!(
        published.sync_default,
        Some(true),
        "two toggles restore the owner intent"
    );
    assert!(published.session_frame.is_some());
    assert!(
        published.track.is_none(),
        "an empty deck claims no synchronized track"
    );
}

#[kithara::test(wasm, timeout(Long))]
async fn web_linked_worker_bridge_stays_nonblocking_while_engine_is_busy_and_clears_stale_epoch() {
    thread::set_wasm_shim_name("wasm-bindgen-test");
    let (host, region, settings) = linked_host();
    let (sender, receiver) = wasm::worker_host_channel(&host).expect("worker host channel");
    let queue = linked_queue(region.clone(), settings);
    let control = queue.control();
    let (postbox, _mailbox) = mailbox::<(), ()>();
    let seq = postbox.post(()).expect("open post").seq();
    let stale_q = stale_queue(region, seq);
    let stale_control = stale_q.control();
    let progress = Progress::default();

    spawn_worker(
        sender,
        queue,
        Some(stale_q),
        &[
            Step::Toggle,
            Step::Toggle,
            Step::Toggle,
            Step::ResetHostTempo,
        ],
        &progress,
        true,
    );
    drain_until(&receiver, &control, &progress, "linked owner publication").await;
    wasm::tick_and_poll(&receiver);

    assert_eq!(progress.posted.load(Ordering::Acquire), 4);
    assert_eq!(
        progress.reads.load(Ordering::Acquire),
        4,
        "each posted command is acknowledged once by a pre-tick main-thread read"
    );
    let observed_id = TrackId::allocate();
    let _ = control
        .post(QueueCommand::Append {
            id: observed_id,
            source: TrackSource::Opener {
                name: Arc::from("bridge-track"),
                open: Arc::new(|_| Box::pin(std::future::pending())),
            },
            position: Position::ZERO,
        })
        .expect("queue accepts pending track");
    let _ = control
        .post(QueueCommand::Select {
            id: observed_id,
            transition: Transition::None,
        })
        .expect("queue selects pending track");
    wait_until(DEADLINE, "bridge publishes observed track", || {
        wasm::tick_and_poll(&receiver);
        control
            .snapshot()
            .track
            .as_ref()
            .is_some_and(|track| track.item == observed_id)
    })
    .await
    .expect("bridge publishes the selected track");

    let published = control.snapshot();
    assert_eq!(published.sync_default, Some(true));
    let mut snapshot = published
        .track
        .clone()
        .expect("bridge-published observed track");
    assert_eq!(snapshot.item, observed_id);
    assert_eq!(snapshot.consumed_epoch, None);
    let initial_sync = snapshot.sync.expect("bridge-published linked observation");
    assert!(initial_sync.requested);
    assert!(matches!(
        initial_sync.status,
        SyncStatus::WaitingForGrid { .. } | SyncStatus::Preparing
    ));

    let stale_seek = published
        .seek_command(1.0)
        .expect("bound seek on first bridge track");
    let first_frame = published
        .session_frame
        .expect("worker published first session frame");
    wasm::tick_and_poll(&receiver);
    let second_frame = control
        .snapshot()
        .session_frame
        .expect("worker published second session frame");
    assert!(
        second_frame >= first_frame,
        "bridge session frame advances monotonically"
    );

    let stale_track_id = TrackId::allocate();
    let _ = stale_control
        .post(QueueCommand::Append {
            id: stale_track_id,
            source: TrackSource::Opener {
                name: Arc::from("stale-epoch-track"),
                open: Arc::new(|_| Box::pin(std::future::pending())),
            },
            position: Position::ZERO,
        })
        .expect("stale queue accepts track");
    let _ = stale_control
        .post(QueueCommand::Select {
            id: stale_track_id,
            transition: Transition::None,
        })
        .expect("stale queue selects track");
    wait_until(
        DEADLINE,
        "bridge publishes epoch-filtered observation",
        || {
            wasm::tick_and_poll(&receiver);
            stale_control
                .snapshot()
                .track
                .as_ref()
                .is_some_and(|track| track.item == stale_track_id)
        },
    )
    .await
    .expect("bridge publishes stale-epoch track");
    let bridge_filtered = stale_control
        .snapshot()
        .track
        .clone()
        .expect("bridge-published filtered track");
    assert_eq!(bridge_filtered.consumed_epoch, None);
    assert!(bridge_filtered.mark.is_none());
    let filtered_sync = bridge_filtered
        .sync
        .expect("bridge-published filtered sync observation");
    assert_eq!(filtered_sync.accepted, None);
    assert_eq!(filtered_sync.status, SyncStatus::Preparing);

    let mark = SlotMark {
        session: second_frame,
        lane: LaneFrame {
            segment: snapshot.segment,
            frame: 512,
        },
        position: Duration::from_millis(12),
    };
    snapshot.mark = Some(mark);
    snapshot.consumed_epoch = Some(SessionEpoch::new(1));
    snapshot.sync = Some(SyncObservation {
        requested: true,
        status: SyncStatus::On,
        accepted: Some((SessionEpoch::new(1), seq)),
    });
    snapshot.retain_epoch(Some(SessionEpoch::new(1)));
    assert_eq!(snapshot.consumed_epoch, Some(SessionEpoch::new(1)));
    assert_eq!(snapshot.mark, Some(mark));
    let retained = snapshot.sync.expect("linked observation");
    assert_eq!(retained.accepted, Some((SessionEpoch::new(1), seq)));
    assert_eq!(retained.status, SyncStatus::On);

    snapshot.retain_epoch(Some(SessionEpoch::new(2)));
    assert_eq!(snapshot.consumed_epoch, None);
    assert!(snapshot.mark.is_none());
    let stale = snapshot.sync.expect("linked observation");
    assert_eq!(stale.accepted, None);
    assert_eq!(stale.status, SyncStatus::Preparing);

    snapshot.mark = Some(mark);
    snapshot.consumed_epoch = Some(SessionEpoch::new(2));
    snapshot.sync = Some(SyncObservation {
        requested: true,
        status: SyncStatus::Correcting {
            remaining: FrameCount::new(64),
        },
        accepted: Some((SessionEpoch::new(2), seq)),
    });
    snapshot.retain_epoch(None);
    assert_eq!(snapshot.consumed_epoch, None);
    assert!(snapshot.mark.is_none());
    let correcting = snapshot.sync.expect("linked observation");
    assert_eq!(correcting.accepted, None);
    assert_eq!(correcting.status, SyncStatus::Preparing);

    let _ = control
        .post(QueueCommand::RemoveAll)
        .expect("queue clears observed track");
    wait_until(DEADLINE, "bridge clears removed track", || {
        wasm::tick_and_poll(&receiver);
        control.snapshot().track.is_none()
    })
    .await
    .expect("bridge clears the removed track");

    let second_id = TrackId::allocate();
    let _ = control
        .post(QueueCommand::Append {
            id: second_id,
            source: TrackSource::Opener {
                name: Arc::from("bridge-track-2"),
                open: Arc::new(|_| Box::pin(std::future::pending())),
            },
            position: Position::ZERO,
        })
        .expect("queue accepts replacement track");
    let _ = control
        .post(QueueCommand::Select {
            id: second_id,
            transition: Transition::None,
        })
        .expect("queue selects replacement track");
    wait_until(DEADLINE, "bridge publishes replacement track", || {
        wasm::tick_and_poll(&receiver);
        control
            .snapshot()
            .track
            .as_ref()
            .is_some_and(|track| track.item == second_id)
    })
    .await
    .expect("bridge publishes replacement track");

    let stale_ticket = control
        .post(stale_seek)
        .expect("queue accepts stale seek post");
    wasm::tick_and_poll(&receiver);
    let refusal = stale_ticket
        .wait_until_async(::kithara::platform::time::Instant::now() + DEADLINE)
        .await;
    assert!(
        matches!(refusal, Ok(Err(Refused::Owner(_)))),
        "stale seek from replaced track is refused across the Worker bridge"
    );
    let replaced = control.snapshot();
    assert_eq!(
        replaced.track.as_ref().expect("replacement track").item,
        second_id
    );
    assert_eq!(replaced.requested_position, None);
}
