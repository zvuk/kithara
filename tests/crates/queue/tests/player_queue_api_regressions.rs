#![cfg(not(target_arch = "wasm32"))]

use ::kithara::{
    assets::{AssetStore, StorageBackend},
    command::Seq,
    events::TrackId,
    platform::time::{self, Duration, WallInstant},
    play::{
        DeckMixSettings, DeckPart, DeckPass, DeckSnapshot, HostedDeck, Outbox, OutputSnapshot,
        PlayWorker, PlayWorkerConfig, PlayerEvent, Position, ResourceConfig, ResourceLoad,
        ResourcePrep, ResourceSrc, SessionSampleRate, TrackReceipt, mock,
    },
    queue::{Queue, QueueCommand, QueueConfig, QueueControl, TrackSource, Transition},
    render::{Dispatched, DispatcherCommand, LoadRequest, PcmPacket},
    signal::{AudioSpec, FrameCount, SessionFrame},
    sync::TempoTrajectory,
};
use kithara_integration_tests::{
    TestServerHelper,
    hls_fixture::create_test_downloader,
    offline::{OfflinePlayer, OfflinePlayerOptions, TimedPlayerEvent},
};
use kithara_test_fixtures::SignalAsset;
use kithara_test_utils::{TestTempDir, kithara, temp_dir};
use url::Url;

#[kithara::fixture]
async fn queue_sources() -> (TestServerHelper, [Url; 2]) {
    let server = TestServerHelper::new().await;
    let urls = [
        SignalAsset::WAV_SINE440_120MS,
        SignalAsset::WAV_SINE880_240MS,
    ]
    .map(|asset| server.signal(asset));
    (server, urls)
}

use crate::bufpool_ext::TestPools;

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;

#[kithara::test(native, tokio, timeout(Long), hang_timeout_secs(1), platform = all)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
async fn auto_advance_starts_next_track_without_explicit_play(
    temp_dir: TestTempDir,
    #[future(awt)] queue_sources: (TestServerHelper, [Url; 2]),
) {
    const STARTUP_CLEAR_TIMEOUT: Duration = Duration::from_secs(5);

    let (_server, [first_url, second_url]) = queue_sources;
    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .build(),
        SAMPLE_RATE,
    )
    .await;
    let sources = [first_url, second_url].map(|url| {
        TrackSource::Config(Box::new(
            ResourceConfig::<TestPools>::for_src(
                ResourceSrc::parse(url.as_str()).expect("valid signal fixture URL"),
            )
            .downloader(create_test_downloader())
            .store(kithara_integration_tests::disk_asset_store(temp_dir.path()))
            .build(),
        ))
    });
    let [first_id, second_id] = harness
        .with_queue(move |queue| {
            sources.map(|source| queue.append(source).expect("append signal fixture"))
        })
        .await;
    harness.with_queue(QueueControl::play).await;
    let _ = harness.tick_and_drain().await;

    let deadline = WallInstant::now() + STARTUP_CLEAR_TIMEOUT;
    let block_frames = u32::try_from(BLOCK_FRAMES).expect("render block fits u32");
    let block_budget = Duration::from_secs_f64(f64::from(block_frames) / f64::from(SAMPLE_RATE));
    let mut events = Vec::new();
    let mut rendered_frames = 0usize;
    let mut second_current_item_changed = None;
    let mut first_item_finished = None;
    let mut observed = (None, None, 0);

    while WallInstant::now() <= deadline {
        let _real_io = ::kithara::platform::flash::real_io();
        hang_tick!(format!(
            "automatic successor after {first_id:?}: {observed:?}"
        ));
        let block = harness.render(BLOCK_FRAMES).await;
        let drained = harness.tick_and_drain().await;
        let progress = (
            harness.player().current_index(),
            harness.player().position_seconds(),
            events.len() + drained.len(),
        );
        if progress != observed {
            observed = progress;
            hang_reset!();
        }
        rendered_frames = rendered_frames.saturating_add(block.len() / 2);
        events.extend(
            drained
                .into_iter()
                .map(|event| TimedPlayerEvent::new(rendered_frames, event)),
        );

        if first_item_finished.is_none() {
            first_item_finished = events.iter().find_map(|timed| {
                matches!(
                    &timed.event,
                    PlayerEvent::ItemDidPlayToEnd { item } if item.id() == first_id
                )
                .then_some(timed.frame_end)
            });
        }

        if harness.player().current_index() == Some(1) && second_current_item_changed.is_none() {
            second_current_item_changed = events.iter().find_map(|timed| {
                matches!(&timed.event, PlayerEvent::CurrentItemChanged { item: Some(item) } if *item == second_id)
                    .then_some(timed.frame_end)
            });
        }

        if first_item_finished.is_some()
            && harness.player().current_index() == Some(1)
            && second_current_item_changed.is_some()
            && harness.player().position_seconds().unwrap_or(0.0) > 0.05
            && block.iter().any(|sample| sample.abs() > 0.0)
        {
            break;
        }

        time::sleep(block_budget).await;
    }

    let first_item_finished = first_item_finished.unwrap_or_else(|| {
        panic!("first item must emit ItemDidPlayToEnd before timeout; events={events:?}")
    });
    let second_current_item_changed = second_current_item_changed.unwrap_or_else(|| {
        panic!("queue must emit CurrentItemChanged when second item takes over; events={events:?}")
    });

    assert_eq!(
        harness.player().current_index(),
        Some(1),
        "current_index() must move to the second item after auto-advance"
    );
    assert!(
        harness.player().position_seconds().unwrap_or(0.0) > 0.05,
        "second track must make positive position progress without an extra play(); \
         events={events:?}"
    );
    assert!(
        first_item_finished <= second_current_item_changed,
        "first track must reach terminal playback before or at the second-track takeover \
         in the zero-crossfade API path; events={events:?}"
    );
    harness.close().await;
}

const RESAMPLED_RATE: u32 = 48_000;
const FIXTURE_WAV_FRAMES: usize = 4_096;
const PASS_FRAMES: usize = 128;

fn write_test_wav(dir: &TestTempDir) -> std::path::PathBuf {
    let spec = AudioSpec::stereo(std::num::NonZeroU32::new(SAMPLE_RATE).expect("44.1 kHz"));
    let samples = vec![0.25_f32; FIXTURE_WAV_FRAMES * 2];
    let path = dir.path().join("entry.wav");
    mock::write_pcm_wav(&path, &samples, spec).expect("write 44.1 kHz WAV");
    path
}

fn rate_pass<'a>(
    output: &'a OutputSnapshot,
    deck: &'a DeckSnapshot,
    tempo: &'a TempoTrajectory,
    suspended: bool,
) -> DeckPass<'a> {
    DeckPass {
        mix: DeckMixSettings::default(),
        suspended,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(PASS_FRAMES),
        deck_delivery: FrameCount::new(PASS_FRAMES),
        output,
        deck,
        planned_tempo: tempo,
    }
}

fn wav_source(path: std::path::PathBuf) -> TrackSource<TestPools> {
    TrackSource::Config(Box::new(
        ResourceConfig::<TestPools>::for_src(ResourceSrc::Path(path))
            .store(
                AssetStore::builder(crate::bufpool_ext::pools())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .build(),
    ))
}

fn build_hosted_queue() -> (
    PlayWorker<TestPools>,
    Queue<TestPools>,
    mock::DeckRig<TestPools>,
) {
    let worker = PlayWorker::new(PlayWorkerConfig::builder(crate::bufpool_ext::pools()).build());
    let prep = ResourcePrep::builder().worker(worker.clone()).build();
    let queue = Queue::new(QueueConfig::builder().prep(prep).build());
    let rig = mock::DeckRig::new(HostedDeck::mixer_config(&queue)).expect("deck rig");
    (worker, queue, rig)
}

fn next_load(rig: &mut mock::DeckRig<TestPools>) -> (Seq, LoadRequest<ResourceLoad>) {
    rig.opens.drain();
    let mut due = rig.opens.next_due((), 1).expect("load batch");
    let seq = due.seq();
    let DispatcherCommand::Load(request) = due.commands_mut().pop().expect("load command") else {
        panic!("expected DispatcherCommand::Load");
    };
    due.defer();
    (seq, *request)
}

fn drain_queue(
    queue: &mut Queue<TestPools>,
    rig: &mut mock::DeckRig<TestPools>,
    output: &OutputSnapshot,
    deck: &DeckSnapshot,
    suspended: bool,
    attach_pass: bool,
) {
    let tempo = mock::planned_tempo();
    let pass = rate_pass(output, deck, &tempo, suspended);
    let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
    let outbox = Outbox::new(&mut scope, &mut rig.dispatcher);
    let mut out = if attach_pass {
        outbox.in_pass(pass)
    } else {
        outbox
    };
    HostedDeck::drain(queue, pass, &mut out);
}

#[kithara::test(tokio)]
async fn suspended_output_prepares_new_loads_at_the_last_measured_rate(temp_dir: TestTempDir) {
    let wav_path = write_test_wav(&temp_dir);
    let (worker, mut queue, mut rig) = build_hosted_queue();
    let deck = DeckSnapshot::default();
    let mut live_output = mock::output(None).get();
    live_output.sample_rate = SessionSampleRate::new(Some(RESAMPLED_RATE), SAMPLE_RATE);
    drain_queue(&mut queue, &mut rig, &live_output, &deck, false, true);

    let id = TrackId::allocate();
    let _append = queue
        .control()
        .post(QueueCommand::Append {
            id,
            source: wav_source(wav_path),
            position: Position::ZERO,
        })
        .expect("post append");
    let _select = queue
        .control()
        .post(QueueCommand::Select {
            id,
            transition: Transition::None,
        })
        .expect("post select");

    let mut suspended_output = mock::output(None).get();
    suspended_output.sample_rate = SessionSampleRate::new(None, SAMPLE_RATE);
    drain_queue(&mut queue, &mut rig, &suspended_output, &deck, true, false);

    let (_seq, request) = next_load(&mut rig);
    let loaded = rig
        .load_request_fixture(&worker, request)
        .await
        .expect("opened 48 kHz fixture");
    assert_eq!(
        loaded.opened.pcm.spec().sample_rate.get(),
        RESAMPLED_RATE,
        "a load prepared while suspended must keep the last measured rate"
    );
    drop((queue, rig, worker));
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(5))]
async fn host_rate_change_during_loading_rebuilds_opened_track_at_the_new_rate(
    temp_dir: TestTempDir,
) {
    let wav_path = write_test_wav(&temp_dir);
    let (worker, mut queue, mut rig) = build_hosted_queue();
    let deck = DeckSnapshot::default();
    let mut output_44 = mock::output(None).get();
    output_44.sample_rate = SessionSampleRate::new(Some(SAMPLE_RATE), SAMPLE_RATE);

    let id = TrackId::allocate();
    let _append = queue
        .control()
        .post(QueueCommand::Append {
            id,
            source: wav_source(wav_path),
            position: Position::ZERO,
        })
        .expect("post append");
    let _select = queue
        .control()
        .post(QueueCommand::Select {
            id,
            transition: Transition::None,
        })
        .expect("post select");
    drain_queue(&mut queue, &mut rig, &output_44, &deck, false, true);

    let (seq, request) = next_load(&mut rig);
    let loaded = rig
        .load_request_fixture(&worker, request)
        .await
        .expect("opened 44.1 kHz fixture");
    assert_eq!(loaded.opened.pcm.spec().sample_rate.get(), SAMPLE_RATE);

    let mut output_48 = mock::output(None).get();
    output_48.sample_rate = SessionSampleRate::new(Some(RESAMPLED_RATE), SAMPLE_RATE);
    drain_queue(&mut queue, &mut rig, &output_48, &deck, false, true);

    rig.opens
        .resume(seq, (), ())
        .expect("owner load command")
        .apply(Dispatched::Loaded(loaded));
    let receipt = rig.dispatcher.receipts().next().expect("load receipt");
    let tempo = mock::planned_tempo();
    {
        let pass = rate_pass(&output_48, &deck, &tempo, false);
        let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
        HostedDeck::settle(&mut queue, TrackReceipt::Loaded(receipt), pass, &mut out);
    }

    rig.ring.publish().expect("publish attach batch");
    rig.inbox.drain();
    let mut scope = rig.inbox.scope(rig.scope).expect("deck scope");
    let mut due = scope
        .next_due(SessionFrame::new(0), 1)
        .expect("attach batch");
    let Some(DeckPart::Attach {
        mut pcm, segment, ..
    }) = due
        .commands_mut()
        .drain(..)
        .find(|part| matches!(part, DeckPart::Attach { .. }))
    else {
        panic!("expected DeckPart::Attach");
    };
    drop(due);

    let mut rebuilt_chunk = None;
    for _ in 0..500 {
        hang_tick!();
        let pass = rate_pass(&output_48, &deck, &tempo, false);
        let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
        HostedDeck::tick(&mut queue, pass, &mut out);
        drop(out);
        while let Some(packet) = pcm.pop() {
            if let PcmPacket::Chunk(chunk) = packet
                && chunk.meta.segment == segment
            {
                rebuilt_chunk = Some(chunk);
                break;
            }
        }
        if rebuilt_chunk.is_some() {
            hang_reset!();
            break;
        }
        time::sleep(Duration::from_millis(5)).await;
        hang_reset!();
    }
    let chunk = rebuilt_chunk.expect("track must produce PCM for the attached segment");
    assert_eq!(chunk.spec().sample_rate.get(), RESAMPLED_RATE);
    assert_eq!(chunk.meta.timestamp, Duration::ZERO);
    drop(pcm);
    drop((queue, rig, worker));
}
