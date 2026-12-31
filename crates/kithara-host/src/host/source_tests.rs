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
use kithara_command::When;
use kithara_output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError};
use kithara_platform::CancelScope;
use kithara_play::{
    DeckControl, DeckMixSettingsChange, DeckMixerConfig, DeckPass, DeckSource, HostedDeck, Outbox,
    PlayError, PlayWorker, PlayWorkerConfig, Position, ResourcePrep, SourceGeneration,
    SourceLayout, StreamShape, TrackReceipt,
};
use kithara_queue::{Queue, QueueConfig, QueueControl, QueueError};
use kithara_signal::{AudioSpec, FaderValue, FrameCount, SessionFrame};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
    off_thread::OffThread,
};
use kithara_warp::RenderContext;

use crate::{Host, HostConfig, InstrumentDeck, PrepareInstrument};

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

#[kithara::test(native, tokio, cfg(feature = "offline"))]
#[kithara::hang_watchdog]
async fn retired_dispatcher_completion_cannot_load_the_new_source() {
    let rig = OffThread::spawn("retired-dispatcher", || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let deck = host.insert(player(ResourcePrep::builder().worker(worker).build()))?;
        let old = deck.control().clone();
        deck.control()
            .append("file:///unopened.wav")
            .expect("the dispatcher load starts");
        let (swap, ticket) = host.post_replace_source(
            deck.id(),
            SourceGeneration::INITIAL,
            When::Next,
            instrument(SourceLayout::default(), Arc::new(AtomicUsize::new(0)))?,
        )?;
        crate::session::protocol::settle(ticket).expect("the swap is admitted");
        Ok::<_, PlayError>((host, old, swap))
    })
    .await
    .expect("a worker-backed queue stages a pending swap");
    rig.call(|(host, old, swap)| {
        assert!(
            matches!(swap.try_activation(), Ok(None)),
            "the swap stays pending without a render"
        );
        let alive = old.append("file:///unopened.wav");
        assert!(
            alive.is_ok(),
            "the incumbent keeps its lanes until the swap settles"
        );
        let mut position = 0_u64;
        advance(host, &mut position);
        advance(host, &mut position);
    })
    .await;
    rig.call(|(_, old, swap)| {
        let next = SourceGeneration::INITIAL
            .checked_next()
            .expect("the next generation");
        let applied = swap
            .try_activation()
            .expect("the swap activation answers after settlement");
        assert!(
            matches!(applied, Some(activation) if activation.generation == next),
            "the replacement applies at the next generation"
        );
        let stale = old.append("file:///unopened.wav");
        assert!(
            matches!(stale, Err(QueueError::Play(PlayError::StaleGeneration))),
            "the retired incumbent cannot load a track after the swap settles"
        );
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
