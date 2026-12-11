use std::num::NonZeroUsize;

use async_trait::async_trait;
use bytes::Bytes;
use http::{Request, Response};
use kithara_assets::{AcquisitionResult, AssetResource, AssetStore, StorageBackend, WriteSide};
use kithara_audio::AudioObserverSlot;
use kithara_command::{ScopedReceipt, Seq};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_events::TrackId;
use kithara_net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions};
use kithara_platform::{
    CancelToken,
    time::{Duration, timeout},
};
use kithara_play::{
    DeckMixSettings, DeckMixerConfig, DeckPart, DeckPass, HostedDeck, Outbox, PlayWorker, Player,
    ResourceConfig, ResourceLoad, ResourcePrep, ResourceSrc, TrackReceipt, mock, mock::DeckRig,
};
use kithara_render::{Dispatched, DispatcherCommand, PcmPacket, mock::PacketRing};
use kithara_signal::{AudioChunk, FrameCount, SessionFrame};
pub(crate) use kithara_test_utils::bufpool::{TestPools, pools};
use kithara_test_utils::{TestTempDir, bufpool::sample_buffer, kithara};
use kithara_warp::WarpConfig;
use kithara_worker::Worker;

pub(crate) use super::fixture::QueueFixture;
use crate::{Queue, QueueCommand, QueueConfig, TrackSource};

/// Fixtures are seeded into the store under `.invalid` hosts, so no request
/// has a server to reach and none needs a real HTTP stack.
struct NoNetwork;

#[async_trait]
impl HttpTransport for NoNetwork {
    async fn open(&self, request: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        Err(NetError::Refused(format!(
            "queue fixtures have no network: {}",
            request.uri()
        )))
    }
}

pub(crate) fn downloader() -> Downloader {
    let config = DownloaderConfig::for_client(HttpClient::new_with_transport(
        NetOptions::default(),
        NoNetwork,
        CancelToken::never(),
    ));
    #[cfg(not(target_arch = "wasm32"))]
    let config = config.runtime(kithara_platform::tokio::runtime::Handle::current());
    Downloader::new(config.build())
}

pub(crate) fn fixture_uri(directory: &std::path::Path, name: &str) -> String {
    let namespace = directory.file_name().expect("fixture namespace");
    format!(
        "https://queue.invalid/{}/{name}",
        namespace.to_str().expect("UTF-8 fixture namespace")
    )
}

pub(crate) fn fixture_key(store: &AssetStore<TestPools>, uri: &str) -> kithara_assets::ResourceKey {
    let config: ResourceConfig<TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(uri).expect("fixture URI"))
            .store(store.clone())
            .build();
    let extension = uri.rsplit_once('.').expect("fixture extension").1;
    config
        .asset_key(&AssetResource::Source {
            extension: extension.to_owned(),
        })
        .expect("fixture source key")
}

pub(crate) fn seed_fixture(store: &AssetStore<TestPools>, uri: &str, bytes: &[u8]) {
    let key = fixture_key(store, uri);
    let AcquisitionResult::Pending(writer) =
        store.acquire_resource(&key, None).expect("new fixture")
    else {
        panic!("fixture URI is already seeded");
    };
    writer
        .write_at(0, bytes)
        .expect("seed prepared fixture bytes");
    writer
        .commit(Some(
            u64::try_from(bytes.len()).expect("fixture length fits u64"),
        ))
        .expect("commit prepared fixture");
}

/// Runs a queue operation with the fixture's deck scope and dispatcher.
///
/// # Panics
/// Panics if the fixture's deck scope is absent or the operation panics.
pub(crate) fn with_outbox<Value, Run>(
    queue: &mut Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    run: Run,
) -> Value
where
    Run: FnOnce(&mut Queue<TestPools>, &mut Outbox<'_>) -> Value,
{
    let output = mock::output(None).get();
    let deck = queue.deck.mixer.clone();
    let pass = DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output: &output,
        deck: &deck,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
    let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
    run(queue, &mut out)
}

/// Creates two queued fixture tracks with the first selection awaiting its load.
///
/// # Panics
/// Panics if fixture creation, path conversion, or command admission fails.
#[must_use]
pub(crate) fn pending_selection(
    worker: &Worker,
) -> (
    Queue<TestPools>,
    TrackId,
    TrackId,
    DeckRig<TestPools>,
    QueueFixture,
) {
    let (mut queue, mut rig, dir) = empty_queue(worker);
    let source = fixture_uri(dir.path(), "entry.wav");
    let first = TrackId::allocate();
    let second = TrackId::allocate();
    with_outbox(&mut queue, &mut rig, |queue, out| {
        for id in [first, second] {
            Player::apply(
                queue,
                QueueCommand::Append {
                    position: kithara_play::Position::ZERO,
                    id,
                    source: TrackSource::Uri(source.clone()),
                },
                out,
            )
            .expect("append fixture");
        }
        Player::apply(
            queue,
            QueueCommand::Select {
                id: first,
                transition: crate::Transition::None,
            },
            out,
        )
        .expect("select first");
    });
    (queue, first, second, rig, dir)
}

/// Frames in the prepared fixture WAV.
const FIXTURE_FRAMES: u64 = 1_024;
/// Frames Warp renders per fixture chunk.
const FIXTURE_QUANTUM: u64 = 256;

/// Where a hosted test's opened track comes from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FixtureSource {
    /// The prepared WAV, decoded and rendered through Warp on the fixture worker.
    Decoded,
    /// In-memory PCM with the decoded fixture's first-chunk facts; no decoder or Warp runs.
    Synthetic,
}

/// Source facts of the first chunk Warp renders from the prepared fixture WAV.
///
/// # Panics
/// Panics if the fixture geometry has no source span.
#[must_use]
pub(crate) fn fixture_chunk() -> kithara_signal::AudioChunkInfo {
    let rate = mock::SAMPLE_RATE;
    let at = |frames: u64| Duration::from_nanos(frames * 1_000_000_000 / u64::from(rate.get()));
    let unit = std::num::NonZeroU128::MIN;
    kithara_signal::AudioChunkInfo {
        spec: kithara_signal::AudioSpec::stereo(rate),
        end_timestamp: at(FIXTURE_QUANTUM),
        media_origin: Some(Duration::ZERO),
        media_end: Some(at(FIXTURE_FRAMES)),
        visible_origin: Some(Duration::ZERO),
        source_span: Some(
            kithara_signal::SourceSpan::try_from((0, 1, unit, rate, FIXTURE_QUANTUM))
                .expect("fixture source span"),
        ),
        frames: u32::try_from(FIXTURE_QUANTUM).expect("fixture quantum fits u32"),
        ..kithara_signal::AudioChunkInfo::default()
    }
}

fn fixture_prep(worker: PlayWorker<TestPools>) -> ResourcePrep<TestPools> {
    let block = |frames: u64| {
        NonZeroUsize::new(usize::try_from(frames).expect("fixture block fits usize"))
            .expect("fixture block")
    };
    let warp = WarpConfig::builder()
        .source_block_frames(block(FIXTURE_FRAMES))
        .render_quantum_frames(block(FIXTURE_QUANTUM))
        .build();
    ResourcePrep::builder().worker(worker).warp(warp).build()
}

/// Opens the fixture source for the owner's load `seq` from `source`.
///
/// A decoded fixture opens through the retained decoder dispatcher, whose lane
/// identity is its own; a synthetic one answers on the lane `seq` admits.
///
/// # Panics
/// Panics if fixture preparation or opening fails, or opening makes no progress.
pub(crate) async fn loaded_fixture(
    worker: &PlayWorker<TestPools>,
    rig: &mut DeckRig<TestPools>,
    dir: &TestTempDir,
    seq: Seq,
    source: FixtureSource,
) -> kithara_render::Loaded<kithara_play::OpenedTrack> {
    let mut loaded = match source {
        FixtureSource::Decoded => decoded_fixture(worker, rig, dir).await,
        FixtureSource::Synthetic => {
            synthetic_loaded(seq, &fixture_uri(dir.path(), "entry.wav"), fixture_chunk()).0
        }
    };
    loaded.opened.metadata.title = Some("Loaded fixture".to_owned());
    loaded
}

#[kithara::flash(io)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn decoded_fixture(
    worker: &PlayWorker<TestPools>,
    rig: &mut DeckRig<TestPools>,
    dir: &TestTempDir,
) -> kithara_render::Loaded<kithara_play::OpenedTrack> {
    let prep = fixture_prep(worker.clone());
    let store = AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .build();
    let source = fixture_uri(dir.path(), "entry.wav");
    seed_fixture(
        &store,
        &source,
        kithara_test_fixtures::assets::fixed_constant_wav_cd_half_1024().bytes(),
    );
    let config =
        ResourceConfig::<TestPools>::for_src(ResourceSrc::parse(&source).expect("fixture URI"))
            .downloader(downloader())
            .store(store)
            .build();
    let (_, item) = prep
        .prepare(
            config,
            &mock::output(None).get(),
            Box::new(AudioObserverSlot::default().relay()),
        )
        .expect("prepared fixture");
    let mut opening = std::pin::pin!(rig.load_fixture(worker, item, Duration::ZERO));
    loop {
        hang_tick!();
        if let Ok(loaded) = timeout(Duration::from_millis(10), opening.as_mut()).await {
            hang_reset!();
            break loaded.expect("opened fixture");
        }
    }
}

/// Answers load `seq` of `src` with one in-memory chunk carrying `source`'s
/// facts, returning the producer that can feed it more.
///
/// # Panics
/// Panics for invalid chunk geometry or exhausted fixture pools.
pub(crate) fn synthetic_loaded(
    seq: Seq,
    src: &str,
    source: kithara_signal::AudioChunkInfo,
) -> (
    kithara_render::Loaded<kithara_play::OpenedTrack>,
    PacketRing,
) {
    let frames = usize::try_from(source.frames).expect("fixture frames fit usize");
    let samples = vec![0.5; frames * usize::from(source.spec.channels())];
    let region = pools();
    let mut packets = PacketRing::with_duration(source.spec, source.media_end, 2);
    packets.push(PcmPacket::Chunk(Box::new(AudioChunk::new(
        source,
        sample_buffer(&region, &samples),
    ))));
    let receiver = packets.receiver.take().expect("fixture receiver");
    let pcm = Box::new(receiver);
    let opened = kithara_play::OpenedTrack {
        pcm,
        src: src.into(),
        playhead: packets.playhead(),
        abr: None,
        metadata: kithara_decode::TrackMetadata::default(),
    };
    (kithara_render::mock::loaded(seq, opened), packets)
}

/// Opens and settles the queue's pending fixture load.
///
/// # Panics
/// Panics if the fixture cannot open or the pending dispatcher command cannot settle.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) async fn answer_load(
    queue: &mut Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    source: FixtureSource,
) {
    hang_tick!();
    let seq = selected_load_seq(queue);
    let mut loaded = loaded_request(queue, rig, seq, source).await;
    loaded.opened.metadata.title = Some("Loaded fixture".to_owned());
    hang_reset!();
    answer_loaded(queue, rig, loaded);
}

/// The sequence of the load the owner holds for its selection target.
///
/// # Panics
/// Panics if the selection target is not loading.
pub(crate) fn selected_load_seq(queue: &Queue<TestPools>) -> Seq {
    queue
        .target
        .and_then(|target| queue.incoming_index(target.to))
        .and_then(|index| queue.active.get(index))
        .and_then(|active| active.load)
        .expect("the selection target is loading")
        .seq()
}

/// The sequence of the load the owner holds for track `id`.
///
/// # Panics
/// Panics if the track has no load.
pub(crate) fn load_seq(queue: &Queue<TestPools>, id: TrackId) -> Seq {
    queue
        .active
        .iter()
        .find(|active| active.item == id)
        .and_then(|active| active.load)
        .or_else(|| {
            queue
                .active
                .parked_iter()
                .find(|parked| parked.item == id)
                .and_then(|parked| parked.load)
        })
        .expect("track has a load")
        .seq()
}

/// The load request the owner dispatched for `seq`, taken from its lane inbox.
///
/// # Panics
/// Panics if the requested load is missing or stalls.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) fn requested_load(
    rig: &mut DeckRig<TestPools>,
    seq: Seq,
) -> kithara_render::LoadRequest<ResourceLoad> {
    rig.opens.drain();
    while let Some(due) = rig.opens.next_due((), 1) {
        hang_tick!();
        due.defer();
        hang_reset!();
    }
    let mut due = rig.opens.resume(seq, (), ()).expect("owner load request");
    let DispatcherCommand::Load(request) = due.commands_mut().pop().expect("load command") else {
        panic!("owner requested a load");
    };
    assert!(due.commands().is_empty(), "one load per batch");
    due.defer();
    *request
}

/// Opens the owner's requested source from `source`; a decoded open retains
/// its lane inbox on the fixture worker.
///
/// # Panics
/// Panics if the requested load is missing, refused, or stalls.
#[kithara::flash(io)]
pub(crate) async fn loaded_request(
    queue: &Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    seq: Seq,
    source: FixtureSource,
) -> kithara_render::Loaded<kithara_play::OpenedTrack> {
    match source {
        FixtureSource::Decoded => {
            let request = requested_load(rig, seq);
            rig.load_request_fixture(queue.worker().expect("fixture worker"), request)
                .await
                .expect("opened owner source")
        }
        FixtureSource::Synthetic => synthetic_request(queue, rig, seq, fixture_chunk()).0,
    }
}

/// Takes the owner's request `seq` and answers it in memory with `source`'s facts.
///
/// # Panics
/// Panics if the requested load or its track source is missing.
pub(crate) fn synthetic_request(
    queue: &Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    seq: Seq,
    source: kithara_signal::AudioChunkInfo,
) -> (
    kithara_render::Loaded<kithara_play::OpenedTrack>,
    PacketRing,
) {
    let request = requested_load(rig, seq);
    rig.hold_lane(request.inbox);
    synthetic_loaded(seq, &load_src(queue, seq), source)
}

/// The resource source the owner's load `seq` opens, as its opener names it.
fn load_src(queue: &Queue<TestPools>, seq: Seq) -> String {
    let id = queue
        .active
        .iter()
        .find(|active| active.load.is_some_and(|load| load.seq() == seq))
        .map(|active| active.item)
        .or_else(|| {
            queue
                .active
                .parked_iter()
                .find(|parked| parked.load.is_some_and(|load| load.seq() == seq))
                .map(|parked| parked.item)
        })
        .expect("load has a track");
    match queue.tracks.load_spec(id).expect("queued track source").0 {
        TrackSource::Uri(uri) => ResourceSrc::parse(&uri).expect("fixture URI").to_string(),
        TrackSource::Config(config) => config.source().to_string(),
    }
}

/// Settles pending dispatcher commands through the first fixture load.
///
/// # Panics
/// Panics if a command, fixture, or receipt is missing, unsupported, or stalls.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) fn answer_loaded(
    queue: &mut Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    loaded: kithara_render::Loaded<kithara_play::OpenedTrack>,
) {
    let wanted = selected_load_seq(queue);
    answer_open(queue, rig, wanted, loaded);
}

/// Settles the owner's load `wanted` with `opened`, after the dispatcher's
/// maintenance commands queued before it.
///
/// # Panics
/// Panics if a command, fixture, or receipt is missing, unsupported, or stalls.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) fn answer_open(
    queue: &mut Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    wanted: Seq,
    loaded: kithara_render::Loaded<kithara_play::OpenedTrack>,
) {
    rig.opens.drain();
    loop {
        hang_tick!();
        let Some(mut due) = rig.opens.next_due((), 1) else {
            break;
        };
        if matches!(due.commands_mut().as_slice(), [DispatcherCommand::Load(_)]) {
            due.defer();
            hang_reset!();
            continue;
        }
        match due.commands_mut().as_slice() {
            [DispatcherCommand::Release(_)] => due.apply(Dispatched::Released),
            [DispatcherCommand::SetPriority(_, _)] => due.apply(Dispatched::Prioritized),
            _ => panic!("one dispatcher command per batch"),
        }
        let receipt = rig
            .dispatcher
            .receipts()
            .next()
            .expect("dispatcher receipt");
        with_outbox(queue, rig, |queue, out| {
            Player::settle(queue, TrackReceipt::Loaded(receipt), out)
        });
        hang_reset!();
    }
    rig.opens
        .resume(wanted, (), ())
        .expect("owner dispatcher command")
        .apply(Dispatched::Loaded(loaded));
    let receipt = rig
        .dispatcher
        .receipts()
        .next()
        .expect("owner load receipt");
    with_outbox(queue, rig, |queue, out| {
        Player::settle(queue, TrackReceipt::Loaded(receipt), out)
    });
    hang_reset!();
}

/// Applies and settles the pending deck entry, returning its sequence.
///
/// # Panics
/// Panics if publication, deck scope, entry batch, or receipt is missing or invalid.
pub(crate) fn answer_deck(
    queue: &mut Queue<TestPools>,
    rig: &mut DeckRig<TestPools>,
    at: SessionFrame,
) -> Seq {
    rig.ring.publish().expect("publish deck batch");
    rig.inbox.drain();
    rig.inbox
        .scope(rig.scope)
        .expect("deck scope")
        .next_due(at, 1)
        .expect("pending deck batch")
        .apply(());
    let ScopedReceipt::Scope(_, receipt) = rig.ring.receipt().expect("deck receipt") else {
        panic!("entry must answer on its deck scope");
    };
    let seq = receipt.seq();
    let (outcome, mut batch) = receipt.into();
    assert!(
        batch
            .commands
            .iter()
            .any(|part| matches!(part, DeckPart::Attach { .. } | DeckPart::Start { .. }))
    );
    with_outbox(queue, rig, |queue, out| {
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
    seq
}

/// Creates an empty queue, command rig, and temporary PCM fixture.
///
/// # Panics
/// Panics if the PCM fixture cannot be written or the command rig cannot be created.
#[must_use]
pub(crate) fn empty_queue(worker: &Worker) -> (Queue<TestPools>, DeckRig<TestPools>, QueueFixture) {
    queue_with_load_settings(worker, NonZeroUsize::new(3).expect("default cap"), false)
}

/// Creates an empty queue with the given loader cap and autoplay setting, its
/// command rig, and a temporary PCM fixture.
///
/// # Panics
/// Panics if the PCM fixture cannot be written or the command rig cannot be created.
#[must_use]
pub(crate) fn queue_with_load_settings(
    worker: &Worker,
    max_concurrent_loads: NonZeroUsize,
    should_autoplay: bool,
) -> (Queue<TestPools>, DeckRig<TestPools>, QueueFixture) {
    let dir = QueueFixture::new(worker);
    let prep = fixture_prep(dir.worker().clone());
    let store = AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .build();
    seed_fixture(
        &store,
        &fixture_uri(dir.path(), "entry.wav"),
        kithara_test_fixtures::assets::fixed_constant_wav_cd_half_1024().bytes(),
    );
    let mut queue = Queue::new(
        QueueConfig::builder()
            .downloader(downloader())
            .prep(prep)
            .store(store)
            .max_concurrent_loads(max_concurrent_loads)
            .should_autoplay(should_autoplay)
            .build(),
    );
    queue.clock = Some((SessionFrame::new(0), FrameCount::new(128)));
    queue.deck.mixer.sample_rate = mock::SAMPLE_RATE.get();
    let rig = DeckRig::new(DeckMixerConfig::default()).expect("fixture command ring");
    (queue, rig, dir)
}

/// Settles fixture events and ticks the queue at frame zero.
///
/// # Panics
/// Panics if the fixture's deck scope is absent or event settlement stalls.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) fn tick_fixture(queue: &mut Queue<TestPools>, rig: &mut DeckRig<TestPools>) {
    let events = rig.events.drain();
    let output = mock::output(None).get();
    let mut deck = queue.deck.mixer.clone();
    deck.metrics = rig.mixer.metrics();
    let pass = DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output: &output,
        deck: &deck,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
    let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
    for event in events {
        hang_tick!();
        HostedDeck::settle(queue, TrackReceipt::Event(event), pass, &mut out);
        hang_reset!();
    }
    HostedDeck::tick(queue, pass, &mut out);
}

/// Applies the fixture deck block and settles its receipts at the supplied frame.
///
/// # Panics
/// Panics if the deck block fails, its scope is absent, or receipt settlement stalls.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) fn settle(queue: &mut Queue<TestPools>, rig: &mut DeckRig<TestPools>, at: SessionFrame) {
    for receipt in rig.block(at, 0.0).expect("deck block") {
        hang_tick!();
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        with_outbox(queue, rig, |queue, out| {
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
        hang_reset!();
    }
}

/// Settles the fixture's three entry blocks without changing their frame positions.
///
/// # Panics
/// Panics if a fixture deck block or its receipt settlement fails or stalls.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) fn finish(queue: &mut Queue<TestPools>, rig: &mut DeckRig<TestPools>) {
    for at in [0, 128, 256] {
        hang_tick!();
        settle(queue, rig, SessionFrame::new(at));
        hang_reset!();
    }
}

/// Creates a queue whose first fixture track has completed selection.
///
/// # Panics
/// Panics if fixture creation, load admission, or deck entry fails or stalls.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
pub(crate) async fn selected(
    worker: &Worker,
    source: FixtureSource,
) -> (
    Queue<TestPools>,
    TrackId,
    TrackId,
    DeckRig<TestPools>,
    QueueFixture,
) {
    let (mut queue, first, second, mut rig, dir) = pending_selection(worker);
    hang_tick!();
    answer_load(&mut queue, &mut rig, source).await;
    hang_reset!();
    finish(&mut queue, &mut rig);
    (queue, first, second, rig, dir)
}
