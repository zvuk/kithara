use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Waker,
};

use kithara_bufpool::PoolRegion;
use kithara_command::{Outcome, Receipt, Ticket, When};
use kithara_output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError};
use kithara_platform::{
    CancelScope,
    time::{Duration, Instant, WallInstant},
    tokio::task::yield_now,
};
use kithara_play::{
    DeckControl, DeckMixSettingsChange, DeckMixerConfig, DeckPass, DeckSource, HostedDeck, Outbox,
    PlayError, PlayWorker, PlayWorkerConfig, Position, ResourcePrep, SourceGeneration,
    SourceLayout, StreamShape, TrackReceipt,
};
use kithara_queue::{Queue, QueueConfig, QueueControl, QueueError};
use kithara_render::{Dispatched, DispatcherProtocol};
use kithara_signal::{AudioSpec, FaderValue, FrameCount, SessionFrame};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
    off_thread::OffThread,
};
use kithara_warp::RenderContext;

use crate::{Host, HostConfig, HostOwner, InstrumentDeck, PrepareInstrument};

const LEVEL: f32 = 0.25;

struct Dc {
    level: [f32; 2],
}

impl DeckSource for Dc {
    fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        _context: Option<&RenderContext<'_>>,
        _bypass: Option<[&mut [f32]; 2]>,
    ) -> bool {
        for index in range {
            bus[0][index] = self.level[0];
            bus[1][index] = self.level[1];
        }
        self.level != [0.0; 2]
    }

    fn release_notes(&mut self, _at: SessionFrame) {}
}

struct Fixture {
    layout: SourceLayout,
    prepared: Arc<AtomicUsize>,
}

impl PrepareInstrument<TestPools, ()> for Fixture {
    type Source = Dc;

    fn prepare(
        self,
        _sequencer: (),
        _shape: StreamShape,
        _pools: &PoolRegion<TestPools>,
    ) -> Result<(Dc, SourceLayout), PlayError> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        Ok((Dc { level: [LEVEL; 2] }, self.layout))
    }
}

fn instrument(
    layout: SourceLayout,
    prepared: Arc<AtomicUsize>,
) -> Result<InstrumentDeck<(), Fixture>, PlayError> {
    let config = DeckMixerConfig::builder().slots(0usize).build();
    InstrumentDeck::try_new((), Fixture { layout, prepared }, config)
}

fn player(prep: ResourcePrep<TestPools>) -> Queue<TestPools> {
    Queue::new(QueueConfig::builder().prep(prep).build())
}

struct Discard;

impl RenderSink for Discard {
    fn write(&mut self, _samples: &[f32]) -> Result<(), RenderSinkError> {
        Ok(())
    }
}

fn advance(host: &mut Host<TestPools>, position: &mut u64) {
    let rate = host.output_sample_rate().output();
    let request = OfflineRenderRequest::builder()
        .spec(AudioSpec::stereo(
            NonZeroU32::new(rate).expect("the session reports an output rate"),
        ))
        .frames(*position..*position + 512)
        .build();
    let cancel = CancelScope::new(None);
    let report = host
        .render(&request, &cancel.token(), &mut Discard)
        .expect("the offline session advances");
    *position += report.frames;
}

struct Unprepared;

impl DeckControl for Unprepared {
    type Control = ();

    fn control(&self) {}
}

impl HostedDeck<TestPools> for Unprepared {
    fn close(&mut self, _out: &mut Outbox<'_>) -> Result<(), PlayError> {
        Ok(())
    }

    fn drain(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn hold(&mut self, _waker: Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::default()
    }

    fn release(&mut self) {}

    fn settle(&mut self, _receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn tick(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn wants_output(&self) -> bool {
        false
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        None
    }
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
#[kithara::hang_watchdog]
async fn instrument_first_preserves_the_player_dispatcher_inbox() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let staged = Arc::clone(&prepared);
    let host = OffThread::spawn("instrument-first", move || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let first = host.insert(instrument(SourceLayout::default(), staged)?)?;
        let prep = ResourcePrep::builder().worker(worker).build();
        let second = host.insert(player(prep))?;
        Ok::<_, PlayError>((host, first.id(), second.id()))
    })
    .await
    .expect("an instrument and then a player register");
    host.call(|(host, first, second)| {
        assert!(!host.is_empty());
        assert_ne!(first, second);
    })
    .await;
    assert_eq!(prepared.load(Ordering::SeqCst), 1);
    host.close().await;
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
async fn workerless_audio_requires_a_prepared_stereo_source() {
    let refused = OffThread::spawn("workerless-slots", || {
        let mut host = Host::<TestPools>::new(HostConfig::offline(pools()).build())?;
        Ok::<_, PlayError>(host.insert(Unprepared).err())
    })
    .await
    .expect("the offline host starts");
    let verdict = refused.call(|refused| refused.clone()).await;
    assert!(
        matches!(verdict, Some(PlayError::InvalidSource)),
        "{verdict:?}"
    );
    refused.close().await;
}

#[kithara::test(native)]
fn replacement_mints_a_new_control_and_retires_all_old_clones() {
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut queue = player(ResourcePrep::builder().worker(worker).build());
    let held = queue.control();
    let clone = held.clone();
    HostedDeck::source_binding(&mut queue)
        .expect("a queue stages replacements")
        .retire();
    let stale = |control: &QueueControl<TestPools>| {
        matches!(
            control.append("file:///unopened.wav"),
            Err(QueueError::Play(PlayError::StaleGeneration))
        )
    };
    assert!(stale(&held));
    assert!(stale(&clone));
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
#[kithara::hang_watchdog]
async fn source_admission_and_application_have_distinct_results() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let staged = Arc::clone(&prepared);
    let host = OffThread::spawn("source-admission", move || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let deck = host.insert(player(ResourcePrep::builder().worker(worker).build()))?;
        let handle = host.replace_source(
            deck.id(),
            SourceGeneration::INITIAL,
            When::Next,
            instrument(SourceLayout::default(), staged)?,
        )?;
        Ok::<_, PlayError>((host, handle))
    })
    .await
    .expect("the owner admits the replacement");
    host.call(|(_, handle)| {
        assert_eq!(
            handle.generation(),
            SourceGeneration::INITIAL
                .checked_next()
                .expect("the next generation")
        );
        assert!(matches!(handle.try_activation(), Ok(None)));
        assert!(matches!(
            handle.control().seek(Position::ZERO),
            Err(PlayError::Unsupported)
        ));
    })
    .await;
    assert_eq!(prepared.load(Ordering::SeqCst), 1);
    host.close().await;
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
async fn stale_expected_generation_does_not_prepare_or_send() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let staged = Arc::clone(&prepared);
    let refused = OffThread::spawn("stale-generation", move || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let deck = host.insert(player(ResourcePrep::builder().worker(worker).build()))?;
        let expected = SourceGeneration::INITIAL
            .checked_next()
            .expect("the next generation");
        let refused = host
            .replace_source(
                deck.id(),
                expected,
                When::Next,
                instrument(SourceLayout::default(), staged)?,
            )
            .err();
        Ok::<_, PlayError>(refused)
    })
    .await
    .expect("the offline host starts");
    let verdict = refused.call(|refused| refused.clone()).await;
    assert!(
        matches!(verdict, Some(PlayError::StaleGeneration)),
        "{verdict:?}"
    );
    assert_eq!(prepared.load(Ordering::SeqCst), 0);
    refused.close().await;
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
async fn unavailable_latency_and_layout_changes_fail_before_transfer() {
    let refused = OffThread::spawn("route-unavailable", move || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let deck = host.insert(player(ResourcePrep::builder().worker(worker).build()))?;
        let mut layout = SourceLayout::default();
        layout.latency_frames = FrameCount::new(1);
        let refused = host
            .replace_source(
                deck.id(),
                SourceGeneration::INITIAL,
                When::Next,
                instrument(layout, Arc::new(AtomicUsize::new(0)))?,
            )
            .err();
        Ok::<_, PlayError>(refused)
    })
    .await
    .expect("the offline host starts");
    let verdict = refused.call(|refused| refused.clone()).await;
    assert!(
        matches!(verdict, Some(PlayError::RouteUnavailable { .. })),
        "{verdict:?}"
    );
    refused.close().await;
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
async fn unsupported_seek_leaves_instrument_mix_and_transport_unchanged() {
    let host = OffThread::spawn("instrument-seek", move || {
        let mut host = Host::new(HostConfig::offline(pools()).build())?;
        let deck = host.insert(instrument(
            SourceLayout::default(),
            Arc::new(AtomicUsize::new(0)),
        )?)?;
        Ok::<_, PlayError>((host, deck))
    })
    .await
    .expect("an instrument registers");
    host.call(|(_, deck)| {
        assert!(matches!(
            deck.seek(Position::ZERO),
            Err(PlayError::Unsupported)
        ));
        assert!(
            deck.post_mix(
                When::Next,
                DeckMixSettingsChange::Volume(FaderValue::from(0.5))
            )
            .is_ok()
        );
        assert!(matches!(
            deck.seek(Position::ZERO),
            Err(PlayError::Unsupported)
        ));
    })
    .await;
    host.close().await;
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
#[kithara::hang_watchdog]
async fn full_lane_and_rejected_swap_preserve_old_control() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let staged = Arc::clone(&prepared);
    let host = OffThread::spawn("full-lane", move || {
        let capacity = NonZeroUsize::new(1).expect("one batch");
        let mut host = Host::new(HostConfig::offline(pools()).deck_capacity(capacity).build())?;
        let deck = host.insert(instrument(
            SourceLayout::default(),
            Arc::new(AtomicUsize::new(0)),
        )?)?;
        let old = deck.control().clone();
        let ticket = old
            .post_mix(
                When::Next,
                DeckMixSettingsChange::Volume(FaderValue::from(0.5)),
            )
            .expect("the old control posts before the lane fills");
        crate::session::protocol::settle(ticket).expect("the mix batch fills the deck scope");
        let refused = host
            .replace_source(
                deck.id(),
                SourceGeneration::INITIAL,
                When::Next,
                instrument(SourceLayout::default(), staged)?,
            )
            .err();
        let still_posts = old
            .post_mix(
                When::Next,
                DeckMixSettingsChange::Volume(FaderValue::from(0.5)),
            )
            .is_ok();
        Ok::<_, PlayError>((refused, still_posts))
    })
    .await
    .expect("a full deck scope");
    host.call(|(refused, still_posts)| {
        assert!(
            matches!(refused, Some(PlayError::Full("deck"))),
            "{refused:?}"
        );
        assert!(*still_posts, "the old control keeps accepting posts");
    })
    .await;
    assert_eq!(prepared.load(Ordering::SeqCst), 1);
    host.close().await;
}

struct HeldLoad {
    state: crate::mock::TestState,
    directory: kithara_test_utils::TestTempDir,
    id: kithara_warp::BeatGridId,
    old: QueueControl<TestPools>,
    candidate: Option<Queue<TestPools>>,
    queued: Option<Ticket<QueueError>>,
    activation: Option<kithara_play::SourceCompletion>,
    held: Option<Receipt<DispatcherProtocol<ResourceLoad>>>,
}

fn loaded_lane(receipt: &Receipt<DispatcherProtocol<ResourceLoad>>) -> kithara_render::LaneId {
    match receipt.outcome() {
        Outcome::Applied {
            data: Dispatched::Loaded(value),
            ..
        } => value.lane,
        other => panic!("a successful dispatcher load is required: {other:?}"),
    }
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
#[kithara::hang_watchdog]
async fn retired_dispatcher_completion_cannot_load_the_new_source() {
    let rig = OffThread::spawn("held-dispatcher-load", || {
        let mut state = crate::mock::test_state(crate::session::offline::mock::start);
        let id = kithara_warp::BeatGridId::allocate().map_err(kithara_play::SessionError::from)?;
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let store = kithara_assets::AssetStore::builder(pools())
            .backend(kithara_assets::StorageBackend::Memory)
            .build();
        let mut queue = Queue::new(QueueConfig::builder().prep(prep).store(store).build());
        let old = queue.control();
        state.owner.register(id, Box::new(queue))?;
        let directory = crate::mock::constant_fixture();
        let item = kithara_events::TrackId::allocate();
        let config = kithara_play::ResourceConfig::for_src(kithara_play::ResourceSrc::Path(
            directory.path().join("constant.wav"),
        ))
        .store(
            kithara_assets::AssetStore::builder(pools())
                .backend(kithara_assets::StorageBackend::Memory)
                .build(),
        )
        .build();
        state.owner.begin_pass();
        state.owner.pass();
        state.owner.begin_pass();
        state.owner.with_deck(id, &mut |deck, out, pass| {
            deck.tick(pass, out);
            for command in [
                kithara_queue::QueueCommand::Append {
                    position: Position::ZERO,
                    id: item,
                    source: kithara_queue::TrackSource::Config(Box::new(config)),
                },
                kithara_queue::QueueCommand::Select {
                    id: item,
                    transition: kithara_queue::Transition::None,
                },
                kithara_queue::QueueCommand::Play { at: When::Next },
            ] {
                kithara_play::Player::apply(deck, command, out).expect("fixture queue command");
            }
        })?;
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut candidate = Queue::new(QueueConfig::builder().prep(prep).build());
        let next = candidate.control();
        Ok::<_, HeldLoad>(HeldLoad {
            state,
            directory,
            id,
            old,
            candidate: Some(candidate),
            queued: None,
            activation: None,
            held: None,
        })
    })
    .await
    .expect("a worker-backed queue starts a dispatcher load");

    let deadline = WallInstant::now() + Duration::from_secs(2);
    loop {
        kithara_test_utils::hang_tick!();
        let held = rig
            .call(|held| {
                if held.held.is_none() {
                    held.held = held.state.owner.dispatcher.receipts().next();
                }
                held.state.owner.pass();
                held.held.is_some()
            })
            .await;
        assert!(
            WallInstant::now() < deadline,
            "the worker did not answer the load"
        );
        if held {
            break;
        }
        yield_now().await;
    }
    let (load_seq, lane) = rig
        .call(|held| {
            let receipt = held.held.as_ref().expect("the load receipt is held");
            let lane = loaded_lane(receipt);
            let seq = receipt.seq();
            assert!(held.state.owner.decks.0[0].1.dispatches.owns(seq));
            (seq, lane)
        })
        .await;

    let next = SourceGeneration::INITIAL
        .checked_next()
        .expect("the next generation");
    rig.call(|held| {
        let (request, activation) =
            kithara_play::SourceRequest::new(SourceGeneration::INITIAL, When::Next);
        held.activation = Some(activation);
        held.queued = Some(
            held.next
                .post(kithara_queue::QueueCommand::Pause { at: When::Next })
                .expect("the candidate queues a post before activation"),
        );
        let candidate = held.candidate.take().expect("the candidate is held");
        held.state
            .owner
            .admit_source(held.id, Box::new(candidate), request)
            .expect("the swap is admitted");
        held.state.owner.pass();
        assert!(
            held.state.owner.decks.0[0].1.dispatches.owns(load_seq),
            "the withheld load stays owned by the incumbent"
        );
    })
    .await;
    let deadline = WallInstant::now() + Duration::from_secs(2);
    loop {
        kithara_test_utils::hang_tick!();
        let applied = rig
            .call(|held| {
                held.state.owner.pass();
                matches!(
                    held.activation
                        .as_mut()
                        .expect("the activation is held")
                        .try_activation(),
                    Ok(Some(activation)) if activation.generation == next
                )
            })
            .await;
        assert!(
            WallInstant::now() < deadline,
            "the swap did not apply across the held load"
        );
        if applied {
            break;
        }
        yield_now().await;
    }
    rig.call(|held| {
        assert!(
            matches!(
                held.old
                    .post(kithara_queue::QueueCommand::Pause { at: When::Next }),
                Err(QueueError::Play(PlayError::StaleGeneration))
            ),
            "the incumbent control retired with the applied swap"
        );
        let receipt = held.held.take().expect("the load receipt is held");
        held.state.owner.route_dispatch(receipt);
        held.state.owner.pass();
        let work = &held.state.owner.decks.0[0].1.dispatches;
        assert!(!work.owns(load_seq));
        assert!(
            work.pending.iter().any(|(_, sent)| *sent == Some(lane)),
            "the displaced lane has a release"
        );
    })
    .await;

    let deadline = WallInstant::now() + Duration::from_secs(2);
    loop {
        kithara_test_utils::hang_tick!();
        let released = rig
            .call(|held| {
                let Some(receipt) = held.state.owner.dispatcher.receipts().next() else {
                    held.state.owner.pass();
                    return false;
                };
                let released = matches!(
                    receipt.outcome(),
                    Outcome::Applied {
                        data: Dispatched::Released,
                        ..
                    }
                );
                held.state.owner.route_dispatch(receipt);
                held.state.owner.pass();
                released
            })
            .await;
        assert!(
            WallInstant::now() < deadline,
            "the dispatcher did not acknowledge the release"
        );
        if released {
            break;
        }
        yield_now().await;
    }
    rig.call(|held| {
        let record = &held.state.owner.decks.0[0].1;
        assert_eq!(record.generation, next);
        assert!(record.pending_source.is_none());
        assert!(record.dispatches.finished());
        assert!(held.state.owner.retired.finished());
        let ticket = held.queued.take().expect("the candidate post is held");
        assert!(matches!(
            ticket.wait_until(Instant::now() + Duration::from_secs(2)),
            Ok(Ok(()))
        ));
    })
    .await;
    rig.close().await;
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
#[kithara::hang_watchdog]
async fn closing_a_pending_swap_returns_all_owners() {
    let rig = OffThread::spawn("pending-swap-close", || {
        let mut host = Host::new(HostConfig::offline(pools()).build())?;
        let deck = host.insert(instrument(
            SourceLayout::default(),
            Arc::new(AtomicUsize::new(0)),
        )?)?;
        let old = deck.control().clone();
        let (swap, _) = host.post_replace_source(
            deck.id(),
            SourceGeneration::INITIAL,
            When::Next,
            instrument(SourceLayout::default(), Arc::new(AtomicUsize::new(0)))?,
        )?;
        Ok::<_, PlayError>((Some(host), old, swap))
    })
    .await
    .expect("a pending swap stages");
    rig.call(|(host, old, swap)| {
        drop(host.take());
        let activation = swap.try_activation();
        assert!(
            matches!(activation, Err(PlayError::Closed)),
            "{activation:?}"
        );
        assert!(matches!(
            old.post_mix(When::Next, mix()),
            Err(PlayError::Closed)
        ));
        assert!(matches!(
            swap.post_mix(When::Next, mix()),
            Err(PlayError::Closed)
        ));
    })
    .await;
    rig.close().await;
}

#[kithara::test(native, tokio, cfg(feature = "offline"))]
#[kithara::hang_watchdog]
async fn bypass_and_slot_capacity_changes_fail_before_transfer() {
    let refused = OffThread::spawn("route-changes-refused", || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let stripped = host.insert(instrument(
            SourceLayout::default(),
            Arc::new(AtomicUsize::new(0)),
        )?)?;
        let seated = host.insert(instrument(
            SourceLayout::default(),
            Arc::new(AtomicUsize::new(0)),
        )?)?;
        let layout = SourceLayout {
            bypass: true,
            ..SourceLayout::default()
        };
        let bypass = host
            .replace_source(
                stripped.id(),
                SourceGeneration::INITIAL,
                When::Next,
                instrument(layout, Arc::new(AtomicUsize::new(0)))?,
            )
            .err();
        let slots = host
            .replace_source(
                seated.id(),
                SourceGeneration::INITIAL,
                When::Next,
                player(ResourcePrep::builder().worker(worker).build()),
            )
            .err();
        Ok::<_, PlayError>((bypass, slots))
    })
    .await
    .expect("the offline host starts");
    let (bypass, slots) = refused
        .call(|(bypass, slots)| (bypass.clone(), slots.clone()))
        .await;
    assert!(
        matches!(bypass, Some(PlayError::RouteUnavailable { .. })),
        "{bypass:?}"
    );
    assert!(
        matches!(slots, Some(PlayError::RouteUnavailable { .. })),
        "{slots:?}"
    );
    refused.close().await;
}

fn mix() -> DeckMixSettingsChange {
    DeckMixSettingsChange::Volume(FaderValue::from(0.5))
}
