use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Waker,
};

use kithara_bufpool::PoolRegion;
use kithara_command::When;
use kithara_play::{
    DeckControl, DeckMixSettingsChange, DeckMixerConfig, DeckPass, HostedDeck, Outbox, PlayError,
    PlayWorker, PlayWorkerConfig, Position, ResourcePrep, SourceGeneration, StreamShape,
    TrackReceipt, rt::DeckSource,
};
use kithara_queue::{Queue, QueueConfig, QueueControl, QueueError};
use kithara_signal::{FaderValue, FrameCount, SessionFrame};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
    off_thread::OffThread,
};
use kithara_warp::RenderContext;

use crate::{Host, HostConfig, InstrumentDeck, PrepareInstrument, SourceLayout};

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
    let host = OffThread::spawn("instrument-first", move || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let first = host.insert(instrument(SourceLayout::default(), Arc::clone(&prepared)))?;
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
        let host = Host::<TestPools>::new(HostConfig::offline(pools()).build())?;
        Ok::<_, PlayError>(host.insert(Unprepared).err())
    })
    .await
    .expect("the offline host starts");
    assert!(
        matches!(refused, Some(PlayError::InvalidSource)),
        "{refused:?}"
    );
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
    let host = OffThread::spawn("source-admission", move || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let deck = host.insert(player(ResourcePrep::builder().worker(worker).build()))?;
        let handle = host.replace_source(
            deck.id(),
            SourceGeneration::INITIAL,
            When::Next,
            instrument(SourceLayout::default(), Arc::clone(&prepared))?,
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
    let (refused, prepared) = OffThread::spawn("stale-generation", move || {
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
                instrument(SourceLayout::default(), Arc::clone(&prepared))?,
            )
            .err();
        Ok::<_, PlayError>((refused, prepared))
    })
    .await
    .expect("the offline host starts");
    assert!(
        matches!(refused, Some(PlayError::StaleGeneration)),
        "{refused:?}"
    );
    assert_eq!(prepared.load(Ordering::SeqCst), 0);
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
    assert!(
        matches!(refused, Some(PlayError::RouteUnavailable { .. })),
        "{refused:?}"
    );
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
    host.call(|(host, deck)| {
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
