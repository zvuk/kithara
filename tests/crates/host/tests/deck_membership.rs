#![cfg(not(target_arch = "wasm32"))]

use std::{
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    task::Waker,
};

use delegate::delegate;
use kithara::{
    effects::{FxSlot, LimiterConfig, LookaheadMs, chorus::ChorusConfig},
    host::{DeckId, HostConfig, HostCore, HostOwned, HostSettings, MetronomeConfig},
    link::{
        LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        LinkedHostDeck, TempoTrajectory, Unlinked,
    },
    platform::{
        sync::{Arc, Mutex},
        thread,
    },
    play::{
        BufferGeometryError, DeckControl, DeckMixerConfig, DeckPass, HostedDeck, Outbox, PlayError,
        PlayWorker, PlayWorkerConfig, PlayerFactory, ResourcePrep, SessionError, SessionEvent,
        TrackReceipt,
    },
    queue::{Queue, QueueConfig},
    warp::WarpConfig,
    worker::DispatcherConfig,
};
use kithara_integration_tests::{offline::OfflineHostHarness, smoothing::consts};
use kithara_test_utils::bufpool::{Pools, TestPools, pools, pools_with_budget};

/// An offline Host at the suite's rate and block, drawing on `region`.
async fn offline_host(region: &Pools) -> OfflineHostHarness<TestPools> {
    let config = HostConfig::offline(region.clone())
        .settings(HostSettings::builder().sample_rate(sample_rate()).build())
        .max_block_frames(block_frames())
        .build();
    OfflineHostHarness::new(config).await.expect("offline host")
}

fn block_frames() -> NonZeroU32 {
    u32::try_from(consts::BLOCK_FRAMES)
        .ok()
        .and_then(NonZeroU32::new)
        .expect("block size")
}

fn sample_rate() -> NonZeroU32 {
    NonZeroU32::new(consts::SAMPLE_RATE).expect("sample rate")
}

#[kithara::test(tokio)]
async fn failed_deck_preparation_releases_host_membership() {
    let region = pools();
    let host = offline_host(&region).await;
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let invalid = Queue::new(
        QueueConfig::builder()
            .prep(
                ResourcePrep::builder()
                    .worker(worker.clone())
                    .warp(
                        WarpConfig::builder()
                            .render_quantum_frames(NonZeroUsize::new(32).expect("quantum"))
                            .build(),
                    )
                    .response_budget_frames(NonZeroUsize::new(1).expect("budget"))
                    .build(),
            )
            .build(),
    );
    assert!(matches!(
        host.insert(invalid).await,
        Err(PlayError::Session(SessionError::BufferGeometry(
            BufferGeometryError::BudgetExceeded { .. }
        )))
    ));
    host.with(|host| {
        assert!(host.is_empty());
        assert!(
            host.output_sample_rate().measured.is_none(),
            "failed preparation must close an otherwise idle stream"
        );
    })
    .await;
    let valid = Queue::new(
        QueueConfig::builder()
            .prep(ResourcePrep::builder().worker(worker).build())
            .build(),
    );
    let deck = host
        .insert(valid)
        .await
        .expect("host can prepare the next deck");
    let control = deck.control().clone();
    host.run(move || control.set_eq_gain(0, -6.0).expect("configure idle EQ"))
        .await;
    host.render(consts::BLOCK_FRAMES).await;
    host.with(move |host| {
        assert_eq!(deck.eq_gain(0), Some(-6.0));
        deck.play();
        assert!(host.output_sample_rate().measured.is_some());
        assert_eq!(deck.eq_gain(0), Some(-6.0));
        deck.pause();
    })
    .await;
    host.close().await;
}

#[kithara::test(tokio)]
#[case::delay(Arc::new(crate::deck_fx::delay_config(1)))]
#[case::reverb(Arc::new(kithara::effects::reverb::ReverbConfig::default()))]
#[case::chorus(Arc::new(ChorusConfig::default()))]
async fn failed_fx_preparation_leaves_the_session_without_a_partial_deck(
    #[case] slot: kithara_integration_tests::offline::host::FxSlot,
) {
    use kithara::effects::FxPrepareError;
    use kithara_integration_tests::offline::fx_slot;

    let region = pools_with_budget(0);
    let host = OfflineHostHarness::new(
        HostConfig::offline(region.clone())
            .fx_rack(vec![
                fx_slot(|| Box::new(crate::deck_fx::Curve(|sample| sample))),
                slot,
            ])
            .build(),
    )
    .await
    .expect("host starts before preparing deck effects");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let deck = Queue::new(
        QueueConfig::builder()
            .prep(ResourcePrep::builder().worker(worker).build())
            .build(),
    );
    assert!(matches!(
        host.insert(deck).await,
        Err(PlayError::Fx(FxPrepareError::Pool(_)))
    ));
    host.with(|host| {
        assert!(host.is_empty());
        assert!(host.output_sample_rate().measured.is_none());
    })
    .await;
    host.close().await;
}

#[kithara::test(tokio)]
async fn a_rack_wider_than_a_deck_node_is_refused_without_holding_a_deck_scope() {
    use kithara_integration_tests::offline::fx_slot;

    let region = pools();
    // A deck node carries at most 64 channels: its main pair and 31 send pairs.
    let wide = 32;
    let host = OfflineHostHarness::new(
        HostConfig::offline(region.clone())
            .fx_rack(
                (0..wide)
                    .map(|_| fx_slot(|| Box::new(crate::deck_fx::Curve(|sample| sample))))
                    .collect(),
            )
            .max_decks(NonZeroU16::MIN)
            .build(),
    )
    .await
    .expect("host starts before preparing deck effects");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    for _ in 0..3 {
        let deck = Queue::new(
            QueueConfig::builder()
                .prep(ResourcePrep::builder().worker(worker.clone()).build())
                .build(),
        );
        assert!(matches!(
            host.insert(deck).await,
            Err(PlayError::Session(SessionError::FxRack { slots, max: 31 }))
                if slots == wide
        ));
    }
    host.with(|host| assert!(host.is_empty())).await;
    host.close().await;
}

/// The deck rack and output chain restart within the session's maximum rate
/// without taking storage from a region sized to their prepared reserve.
#[kithara::test(tokio)]
async fn a_deck_and_the_output_chain_restart_with_exactly_the_session_reserve() {
    let max_rate = NonZeroU32::new(96_000).expect("session maximum");
    let settings = HostSettings::builder()
        .metronome(MetronomeConfig::builder().enabled(true).build())
        .build();
    let chorus = ChorusConfig::default();
    let chorus_region = pools();
    let _effect = chorus
        .prepare(settings.sample_rate(), max_rate, &chorus_region)
        .expect("reference chorus reserve");
    let chorus_bytes = chorus_region.stats().allocated_bytes;
    let limiter = LimiterConfig::builder()
        .lookahead_ms(LookaheadMs::try_from(5.0).expect("fixture lookahead"))
        .build();
    let output_reserve = async |max_sample_rate| {
        let region = pools_with_budget(usize::MAX);
        let reference = OfflineHostHarness::new(
            HostConfig::offline(region.clone())
                .limiter(limiter)
                .max_block_frames(block_frames())
                .max_sample_rate(max_sample_rate)
                .settings(settings)
                .build(),
        )
        .await
        .expect("reference offline host");
        reference.render(consts::BLOCK_FRAMES).await;
        let bytes = region.stats().allocated_bytes;
        reference.close().await;
        bytes
    };
    let output_bytes = output_reserve(max_rate).await;
    let ceiling = NonZeroU32::new(768_000).expect("session ceiling");
    let ceiling_bytes = output_reserve(ceiling).await;
    assert!(
        output_bytes < ceiling_bytes,
        "the output chain reserves {output_bytes} bytes at {max_rate} Hz and {ceiling_bytes} at {ceiling} Hz"
    );
    // The rack prepares one deck insert and one shared session send.
    let budget = output_bytes + 2 * chorus_bytes;

    let region = pools_with_budget(budget);
    let host = OfflineHostHarness::new(
        HostConfig::offline(region.clone())
            .limiter(limiter)
            .fx_rack(vec![Arc::new(chorus)])
            .max_block_frames(block_frames())
            .max_sample_rate(max_rate)
            .settings(settings)
            .build(),
    )
    .await
    .expect("offline host");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let deck = host
        .insert(Queue::new(
            QueueConfig::builder()
                .prep(ResourcePrep::builder().worker(worker).build())
                .build(),
        ))
        .await
        .expect("the rack and output chain fit the exact reserve");
    host.render(consts::BLOCK_FRAMES).await;
    assert_eq!(region.stats().allocated_bytes, budget);
    let prepared = region.stats();

    for hz in [48_000, 44_100, max_rate.get()] {
        let rate = NonZeroU32::new(hz).expect("restart rate");
        let before_restart = region.pool_stats::<f32>();
        host.set_sample_rate(rate)
            .await
            .expect("restart within the session maximum");
        assert_eq!(region.pool_stats::<f32>(), before_restart);
        let frames = usize::try_from(hz / 2).expect("one beat in frames")
            + limiter.latency_frames(rate)
            + consts::BLOCK_FRAMES;
        let rendered = host.render(frames).await;
        assert!(rendered.iter().any(|sample| sample.abs() > 0.1));
        assert_eq!(
            host.with(|host| host.output_sample_rate().measured).await,
            Some(hz)
        );
        assert_eq!(region.stats(), prepared);
        assert_eq!(deck.sample_rate(), hz);
    }
    host.close().await;
}

/// The Host starts a deck as it takes it and stops it as it hands it back, so
/// the deck's output runs for its whole membership with nothing played.
#[kithara::test(tokio)]
async fn a_deck_runs_from_its_insert_to_its_remove() {
    let region = pools();
    let host = offline_host(&region).await;
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let deck = host
        .insert(Queue::new(
            QueueConfig::builder()
                .prep(ResourcePrep::builder().worker(worker).build())
                .build(),
        ))
        .await
        .expect("the Host takes the deck");
    host.with(move |host| {
        assert!(
            host.output_sample_rate().measured.is_some(),
            "the Host starts a deck as it takes it"
        );
        host.remove(&deck).expect("the Host hands the deck back");
        assert!(host.is_empty());
        assert!(
            host.output_sample_rate().measured.is_none(),
            "the last deck the Host hands back takes the output with it"
        );
    })
    .await;
    host.close().await;
}

#[kithara::test(tokio)]
async fn a_route_change_reaches_every_deck_the_host_holds() {
    let region = pools();
    let host = offline_host(&region).await;
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let mut decks = Vec::new();
    for _ in 0..2 {
        let deck = host
            .insert(Queue::new(
                QueueConfig::builder()
                    .prep(ResourcePrep::builder().worker(worker.clone()).build())
                    .build(),
            ))
            .await
            .expect("the Host takes the deck");
        decks.push((deck.subscribe::<SessionEvent>(), deck));
    }

    host.invalidate_audio_route("oldDeviceUnavailable")
        .await
        .expect("the Host restarts its route");

    for (heard, _deck) in &mut decks {
        assert!(
            matches!(
                heard.try_recv().map(|envelope| envelope.event),
                Ok(SessionEvent::RouteChanged { .. })
            ),
            "every deck the Host holds hears the route change"
        );
    }
    host.close().await;
}

/// A close, a drain or a tick of a deck, with the thread it ran on.
#[derive(Clone, Debug, PartialEq)]
enum Call {
    Close(Option<String>),
    Drain(Option<String>),
    Tick(Option<String>),
}

/// A player that notes each close, drain and tick of the player it wraps, in
/// order.
struct ThreadProbe<P> {
    inner: P,
    seen: Arc<Mutex<Vec<Call>>>,
}

impl<P> ThreadProbe<P> {
    fn note(&self, call: fn(Option<String>) -> Call) {
        self.seen
            .lock()
            .push(call(thread::current().name().map(str::to_owned)));
    }
}

impl<S, P: HostedDeck<S>> HostedDeck<S> for ThreadProbe<P> {
    fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError> {
        self.note(Call::Close);
        self.inner.close(out)
    }

    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.note(Call::Drain);
        self.inner.drain(pass, out);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.note(Call::Tick);
        self.inner.tick(pass, out);
    }

    delegate! {
        to self.inner {
            fn accept_tempo(&mut self, trajectory: &TempoTrajectory);
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> kithara::play::TempoBounds;
            fn prepare_tempo(&mut self, proposal: &mut kithara::play::TempoProposal<'_>, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<S>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>);
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }
}

impl<P: DeckControl> DeckControl for ThreadProbe<P> {
    type Control = P::Control;

    fn control(&self) -> Self::Control {
        self.inner.control()
    }
}

/// The name of the session thread a probed Host runs.
const SESSION: &str = "deck-session";

/// An offline Host whose session thread is named [`SESSION`], holding a probe
/// that notes into `seen` each call its session makes on a bare player.
async fn probed_host(
    seen: &Arc<Mutex<Vec<Call>>>,
) -> (
    OfflineHostHarness<TestPools>,
    HostOwned<ThreadProbe<Queue<TestPools>>>,
) {
    let region = pools();
    let config = HostConfig::offline(region.clone())
        .settings(HostSettings::builder().sample_rate(sample_rate()).build())
        .max_block_frames(block_frames())
        .dispatcher(
            DispatcherConfig::builder()
                .name(SESSION)
                .capacity(NonZeroUsize::MIN)
                .build(),
        )
        .build();
    let host = OfflineHostHarness::new(config).await.expect("offline host");
    let deck = host
        .insert(ThreadProbe {
            inner: Queue::new(
                QueueConfig::builder()
                    .prep(
                        ResourcePrep::builder()
                            .worker(PlayWorker::new(PlayWorkerConfig::builder(region).build()))
                            .build(),
                    )
                    .build(),
            ),
            seen: Arc::clone(seen),
        })
        .await
        .expect("the Host takes the deck");
    (host, deck)
}

/// The Host's session thread holds its decks: it runs a deck's commands as it
/// takes the deck and ticks the deck once ahead of each block it renders.
#[kithara::test(tokio)]
async fn the_session_thread_drains_and_ticks_the_decks_it_holds() {
    const BLOCKS: usize = 3;
    let seen = Arc::default();
    let (host, _deck) = probed_host(&seen).await;
    host.render(consts::BLOCK_FRAMES * BLOCKS).await;

    let session = || Some(SESSION.to_owned());
    let mut expected = vec![Call::Drain(session())];
    expected.extend(vec![Call::Tick(session()); BLOCKS]);
    assert_eq!(
        *seen.lock(),
        expected,
        "a drain as the session thread takes the deck, then one tick ahead of each block"
    );
    host.close().await;
}

/// A deck the Host hands back is closed where it is held: on the session
/// thread, which runs every other command to it.
#[kithara::test(tokio)]
async fn removing_a_deck_closes_it_on_the_session_thread() {
    let seen = Arc::default();
    let (host, deck) = probed_host(&seen).await;

    host.with(move |host| host.remove(&deck))
        .await
        .expect("the Host hands the deck back");

    let closes: Vec<_> = seen
        .lock()
        .iter()
        .filter(|call| matches!(call, Call::Close(_)))
        .cloned()
        .collect();
    assert_eq!(
        closes,
        vec![Call::Close(Some(SESSION.to_owned()))],
        "the session thread closes the deck, once"
    );
    host.close().await;
}

#[kithara::test(tokio)]
async fn a_decorated_host_answers_registration_and_holds_both_deck_domains() {
    type LinkedOwner = LinkedHost<TestPools, HostCore<TestPools, LinkedHostDeck<TestPools>>>;
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region.clone()).build());
    let settings = HostSettings::builder().sample_rate(sample_rate()).build();
    let trajectory = settings.trajectory();
    let config = HostConfig::offline(region)
        .settings(settings)
        .max_block_frames(block_frames())
        .build();
    let host: OfflineHostHarness<TestPools, LinkedOwner> =
        OfflineHostHarness::layered(config, None, |core| {
            LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
        })
        .await
        .expect("decorated offline host");
    let invalid = ResourcePrep::builder()
        .worker(worker.clone())
        .warp(
            WarpConfig::builder()
                .render_quantum_frames(NonZeroUsize::new(32).expect("quantum"))
                .build(),
        )
        .response_budget_frames(NonZeroUsize::new(1).expect("invalid budget"))
        .build();
    let invalid = linked_queue(invalid, trajectory.clone());
    assert!(matches!(
        host.with(move |host| host.insert(invalid)).await,
        Err(PlayError::Session(SessionError::BufferGeometry(
            BufferGeometryError::BudgetExceeded { .. }
        )))
    ));
    host.with(|host| {
        assert!(host.is_empty(), "a refused insertion returns no membership");
        assert!(host.output_sample_rate().measured.is_none());
    })
    .await;

    let ordinary = Queue::new(
        QueueConfig::builder()
            .prep(ResourcePrep::builder().worker(worker.clone()).build())
            .build(),
    );
    let linked = linked_queue(ResourcePrep::builder().worker(worker).build(), trajectory);
    let (ordinary, linked) = host
        .with(move |host| {
            let ordinary = host.insert(Unlinked::new(ordinary))?;
            let linked = host.insert(linked)?;
            assert_ne!(ordinary.id(), linked.id());
            assert!(
                !host.is_empty(),
                "both public insertions have been answered"
            );
            assert!(!ordinary.is_closed());
            assert!(!linked.is_closed());
            Ok::<_, PlayError>((ordinary, linked))
        })
        .await
        .expect("ordinary and linked members share the public Host");
    assert!(matches!(
        host.send(LinkedHostCommand::Sync { deck: ordinary.id(), on: true }).await,
        Err(PlayError::InvalidParameter { name, value }) if name == "sync" && value == 1.0
    ));
    let missing = DeckId::allocate().expect("missing deck id");
    assert!(matches!(
        host.send(LinkedHostCommand::Sync { deck: missing, on: true }).await,
        Err(PlayError::Session(SessionError::DeckNotFound(id))) if id == missing
    ));
    let output = host.render(consts::BLOCK_FRAMES).await;
    assert_eq!(output.len(), consts::BLOCK_FRAMES * 2);
    assert!(output.iter().all(|sample| *sample == 0.0));
    host.with(move |host| {
        host.remove(&ordinary)
            .expect("ordinary member releases through HostCore");
        assert!(ordinary.is_closed());
        assert!(!linked.is_closed());
        assert!(!host.is_empty());
        host.remove(&linked)
            .expect("linked member releases through HostCore");
        assert!(linked.is_closed());
        assert!(host.is_empty());
    })
    .await;
    host.close().await;
}

fn linked_queue(
    prep: ResourcePrep<TestPools>,
    trajectory: TempoTrajectory,
) -> Queue<TestPools, LinkedFactory<PlayerFactory>> {
    let factory = LinkedFactory::new(
        LinkedConfig::builder()
            .inner(PlayerFactory)
            .trajectory(trajectory)
            .build(),
    );
    Queue::new(QueueConfig::with_factory(factory).prep(prep).build())
}
