use std::{fs, future::Future, num::NonZeroUsize, path::Path};

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioControl, AudioRead, AudioSession, ChunkOutcome},
    download::DownloaderEvent,
    events::{Event, EventBus, EventReceiver, RecvError},
    file::{File, FileConfig, FileEvent},
    platform::{
        thread,
        time::Duration,
        tokio::{
            join,
            task::{spawn, spawn_blocking},
        },
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    signal::AudioChunk,
    stream::Stream,
};
use kithara_integration_tests::{
    TestServerHelper,
    bufpool_ext::{TestPools, pools},
    hls_fixture::create_test_downloader,
    mock::LaneAudio,
    served_mp3,
};
use kithara_test_utils::{TestTempDir, Xorshift64, temp_dir};
use tracing::info;
use url::Url;

mod consts {
    pub(super) const WARMUP_CHUNKS: usize = 4;
    pub(super) const RANDOM_SEEK_OPS_MAX: usize = 256;
    pub(super) const MIN_RANDOM_CHUNKS: usize = 384;
    pub(super) const CHUNKS_PER_RANDOM_SEEK: usize = 2;
    pub(super) const FAST_SEEK_BURST: usize = 64;
    pub(super) const SEQUENTIAL_CHUNKS_AFTER_BURST: usize = 48;
    pub(super) const REVISIT_SEEKS: usize = 64;
}

type TestAudio = LaneAudio<Stream<File<TestPools>>, TestPools>;

#[derive(Debug, Default)]
struct LiveStats {
    request_started_events: usize,
    request_completed_events: usize,
    errors: usize,
}

fn observe_transfers(bus: &EventBus) -> impl Future<Output = LiveStats> + Send + 'static {
    let file_events = bus.subscribe::<FileEvent>();
    let downloader_events = bus.subscribe::<DownloaderEvent>();
    async move {
        let (file, downloader) = join!(
            collect_stats(file_events, "file", LiveStats::record_file),
            collect_stats(downloader_events, "downloader", LiveStats::record_download),
        );
        LiveStats {
            request_started_events: downloader.request_started_events,
            request_completed_events: downloader.request_completed_events,
            errors: file.errors.saturating_add(downloader.errors),
        }
    }
}

async fn collect_stats<E: Event>(
    mut events: EventReceiver<E>,
    topic: &'static str,
    record: fn(&mut LiveStats, &E),
) -> LiveStats {
    let mut stats = LiveStats::default();
    loop {
        let event = match events.recv().await {
            Ok(envelope) => envelope.event,
            Err(RecvError::Closed) => break,
            Err(error) => panic!("{topic} stats receiver lost events: {error}"),
        };
        record(&mut stats, &event);
    }
    stats
}

impl LiveStats {
    fn record_download(&mut self, event: &DownloaderEvent) {
        match event {
            DownloaderEvent::RequestStarted { .. } => {
                self.request_started_events = self.request_started_events.saturating_add(1);
            }
            DownloaderEvent::RequestCompleted { .. } => {
                self.request_completed_events = self.request_completed_events.saturating_add(1);
            }
            DownloaderEvent::RequestFailed { .. } => self.errors = self.errors.saturating_add(1),
            _ => {}
        }
    }

    fn record_file(&mut self, event: &FileEvent) {
        if matches!(event, FileEvent::Error { .. }) {
            self.errors = self.errors.saturating_add(1);
        }
    }
}

#[kithara::test(tokio)]
async fn transfer_stats_ignore_unobserved_topic_overflow() {
    use std::num::NonZeroU64;

    use kithara::{
        audio::AudioEvent,
        download::RequestId,
        events::{DEFAULT_EVENT_BUS_CAPACITY, TryRecvError},
        file::{FileError, FileReaderEvent},
        net::NetError,
    };

    let bus = EventBus::default();
    let mut audio_events = bus.subscribe::<AudioEvent>();
    let stats_task = spawn(observe_transfers(&bus));
    bus.publish(FileEvent::Error {
        error: FileError::Io("before reader burst".into()),
    });
    let mut reader_events = bus.subscribe::<FileReaderEvent>();
    for _ in 0..=DEFAULT_EVENT_BUS_CAPACITY {
        bus.publish(AudioEvent::OutputAvailable);
        bus.publish(FileReaderEvent::ReadProgress {
            position: 64,
            total: Some(128),
        });
    }
    assert!(matches!(
        audio_events.try_recv(),
        Err(TryRecvError::Lagged(1))
    ));
    assert!(matches!(
        reader_events.try_recv(),
        Err(TryRecvError::Lagged(1))
    ));
    drop(audio_events);
    drop(reader_events);
    bus.publish(FileEvent::Error {
        error: FileError::Io("after reader burst".into()),
    });
    let request_id = RequestId::new(NonZeroU64::MIN);
    bus.publish(DownloaderEvent::RequestStarted {
        request_id,
        wait_in_queue: Duration::ZERO,
    });
    bus.publish(DownloaderEvent::RequestCompleted {
        request_id,
        bytes_transferred: 128,
        duration: Duration::from_secs(1),
        bandwidth_bps: 1024,
    });
    bus.publish(DownloaderEvent::RequestFailed {
        request_id,
        error: NetError::Network("observer fixture".into()),
        retryable: true,
    });
    drop(bus);

    let stats = stats_task.await.expect("transfer collection must complete");
    assert_eq!(stats.request_started_events, 1);
    assert_eq!(stats.request_completed_events, 1);
    assert_eq!(stats.errors, 3);
}

#[kithara::test(tokio)]
#[case::file(true)]
#[case::downloader(false)]
async fn transfer_stats_reject_observed_topic_overflow(#[case] file_topic: bool) {
    use std::num::NonZeroU64;

    use kithara::{download::RequestId, events::DEFAULT_EVENT_BUS_CAPACITY, file::FileError};

    let bus = EventBus::default();
    let observing = observe_transfers(&bus);
    let expected: &'static [&'static str] = if file_topic {
        &["file stats receiver lost events: channel lagged"]
    } else {
        &["downloader stats receiver lost events: channel lagged"]
    };
    let stats_task = spawn(async move {
        let mut observing = std::pin::pin!(observing);
        std::future::poll_fn(|cx| {
            kithara_test_utils::hang::with_expected_panic_dump_suppressed(expected, || {
                observing.as_mut().poll(cx)
            })
        })
        .await
    });
    for _ in 0..=DEFAULT_EVENT_BUS_CAPACITY {
        if file_topic {
            bus.publish(FileEvent::Error {
                error: FileError::Io("observer fixture".into()),
            });
        } else {
            bus.publish(DownloaderEvent::RequestStarted {
                request_id: RequestId::new(NonZeroU64::MIN),
                wait_in_queue: Duration::ZERO,
            });
        }
    }
    drop(bus);

    let error = stats_task
        .await
        .expect_err("transfer loss must fail collection");
    let topic = if file_topic { "file" } else { "downloader" };
    assert!(
        error.to_string().contains(&format!(
            "{topic} stats receiver lost events: channel lagged"
        )),
        "{error}"
    );
}

fn file_count_and_size(path: &Path) -> (u64, u64) {
    fn walk(path: &Path, files: &mut u64, bytes: &mut u64) {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                walk(&path, files, bytes);
            } else if meta.is_file() {
                *files += 1;
                *bytes = bytes.saturating_add(meta.len());
            }
        }
    }

    let mut files = 0;
    let mut bytes = 0;
    walk(path, &mut files, &mut bytes);
    (files, bytes)
}

fn next_chunk(audio: &mut TestAudio, stage: &str) -> Option<AudioChunk> {
    loop {
        match AudioRead::next_chunk(audio) {
            Ok(ChunkOutcome::Chunk(chunk)) => return Some(*chunk),
            Ok(ChunkOutcome::Eof { .. }) => return None,
            Ok(ChunkOutcome::Pending { .. }) => {}
            Err(e) => panic!("next_chunk decode error at stage='{stage}': {e}"),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

struct RandomSeekResult {
    seek_positions: Vec<f64>,
    random_ops_done: usize,
    chunks_read: usize,
}

fn phase1_warmup(audio: &mut TestAudio, ephemeral: bool) {
    info!(ephemeral, "Phase 1: warmup");
    for _ in 0..consts::WARMUP_CHUNKS {
        if next_chunk(audio, "warmup").is_none() {
            break;
        }
    }
}

fn phase2_random_seek_stress(
    audio: &mut TestAudio,
    rng: &mut Xorshift64,
    max_seek_secs: f64,
) -> RandomSeekResult {
    let mut seek_positions = Vec::with_capacity(consts::RANDOM_SEEK_OPS_MAX);
    for _ in 0..consts::RANDOM_SEEK_OPS_MAX {
        seek_positions.push(rng.range_f64(1.0, max_seek_secs));
    }

    info!(
        operations_max = consts::RANDOM_SEEK_OPS_MAX,
        chunks_per_seek = consts::CHUNKS_PER_RANDOM_SEEK,
        "Phase 2: random seek/read stress"
    );
    let mut random_ops_done = 0usize;
    let mut chunks_read = 0usize;
    for (idx, pos_secs) in seek_positions.iter().copied().enumerate() {
        audio
            .seek(Duration::from_secs_f64(pos_secs))
            .expect("seek must not fail");
        audio.preload().expect("preload must succeed");
        random_ops_done = random_ops_done.saturating_add(1);

        for read_idx in 0..consts::CHUNKS_PER_RANDOM_SEEK {
            let stage = format!("random_seek_{idx}_chunk_{read_idx}");
            let Some(_chunk) = next_chunk(audio, &stage) else {
                break;
            };
            chunks_read = chunks_read.saturating_add(1);
        }
    }

    RandomSeekResult {
        seek_positions,
        random_ops_done,
        chunks_read,
    }
}

fn phase3_fast_seek_burst(audio: &mut TestAudio, rng: &mut Xorshift64, max_seek_secs: f64) {
    info!(seeks = consts::FAST_SEEK_BURST, "Phase 3: fast seek burst");
    for _ in 0..consts::FAST_SEEK_BURST {
        let pos_secs = rng.range_f64(1.0, max_seek_secs);
        audio
            .seek(Duration::from_secs_f64(pos_secs))
            .expect("fast seek must not fail");
    }
    audio.preload().expect("preload must succeed");

    let sequential_seek_max = (max_seek_secs - 20.0).max(5.0);
    let final_seek = rng.range_f64(1.0, sequential_seek_max);
    audio
        .seek(Duration::from_secs_f64(final_seek))
        .expect("final seek before sequential read must not fail");
    audio.preload().expect("preload must succeed");
}

fn phase4_sequential_after_burst(audio: &mut TestAudio) {
    info!(
        sequential_chunks = consts::SEQUENTIAL_CHUNKS_AFTER_BURST,
        "Phase 4: sequential read after fast seeks"
    );
    let mut seq_epoch = None;
    let mut seq_end_frame = None;
    for idx in 0..consts::SEQUENTIAL_CHUNKS_AFTER_BURST {
        let stage = format!("sequential_after_burst_{idx}");
        let chunk = next_chunk(audio, &stage)
            .unwrap_or_else(|| panic!("sequential read stopped early at chunk {idx}"));
        if let Some(epoch) = seq_epoch {
            assert_eq!(
                chunk.meta.segment.get(),
                epoch,
                "sequential read changed epoch unexpectedly after final seek"
            );
        } else {
            seq_epoch = Some(chunk.meta.segment.get());
        }
        if let Some(prev_end) = seq_end_frame {
            assert!(
                chunk.meta.frame_offset >= prev_end,
                "frame_offset regressed after burst seek (prev_end={}, current={})",
                prev_end,
                chunk.meta.frame_offset
            );
        }
        seq_end_frame = Some(chunk.meta.frame_offset + chunk.frames() as u64);
    }
}

fn phase5_revisit_seeks(audio: &mut TestAudio, seek_positions: &[f64], random_ops_done: usize) {
    info!(
        seeks = consts::REVISIT_SEEKS,
        "Phase 5: revisit same positions"
    );
    let revisit_limit = consts::REVISIT_SEEKS.min(random_ops_done);
    assert!(
        revisit_limit > 0,
        "random phase completed without seek operations"
    );
    for (idx, pos_secs) in seek_positions.iter().take(revisit_limit).enumerate() {
        audio
            .seek(Duration::from_secs_f64(*pos_secs))
            .expect("revisit seek must not fail");
        audio.preload().expect("preload must succeed");
        let stage = format!("revisit_{idx}");
        let _ = next_chunk(audio, &stage);
    }
}

#[kithara::test(
    tokio,
    browser,
    serial,
    timeout(Long),
    hang_timeout_secs(1),
    tracing("kithara_audio=info,kithara_file=info")
)]
#[cfg_attr(
    target_arch = "wasm32",
    ignore = "PlayWorker::load bootstrap hangs in wasm-bindgen headless runner"
)]
#[case::mmap(false; cfg(not(wasm)))]
#[case::ephemeral(true)]
async fn live_stress_real_mp3_seek_read_cache(
    #[future(awt)] served_mp3: (TestServerHelper, Url),
    #[case] ephemeral: bool,
    temp_dir: TestTempDir,
) {
    let (_server, url) = served_mp3;
    let pools = pools();
    let store = if ephemeral {
        AssetStore::builder(pools.clone())
            .backend(StorageBackend::Memory)
            .cache_capacity(NonZeroUsize::new(8).expect("nonzero"))
            .max_assets(10)
            .build()
    } else {
        AssetStore::builder(pools.clone())
            .backend(StorageBackend::Disk {
                root: temp_dir.path().into(),
            })
            .build()
    };

    let bus = EventBus::default();
    let events_task = spawn(observe_transfers(&bus));
    let file_config = FileConfig::for_src(url.into())
        .downloader(create_test_downloader())
        .store(store)
        .events(bus)
        .build();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
    let mut audio = kithara_integration_tests::mock::load_audio(
        &worker,
        (
            AudioConfig::<File<TestPools>>::for_stream(file_config)
                .hint(("mp3").to_string())
                .build(),
            TrackConfig::builder().block_on_underrun(true).build(),
        ),
    )
    .await
    .expect("audio creation");
    // The blocking read phases must NOT run on the test runtime thread: with
    // block_on_underrun the read parks the thread, and on the current-thread
    // runtime that starves the drive/fetch tasks that feed it. preload()
    // primes through the same parking recv, so it belongs here too.
    let audio = spawn_blocking(move || {
        audio.preload().expect("preload must succeed");
        phase1_warmup(&mut audio, ephemeral);

        let duration_secs = audio.duration().map_or(220.0, |d| d.as_secs_f64());
        let max_seek_secs = (duration_secs - 2.0).max(20.0);
        let mut rng = Xorshift64::new(0xa11c_5eed_0000_0101);
        let random_seek = phase2_random_seek_stress(&mut audio, &mut rng, max_seek_secs);
        assert!(
            random_seek.chunks_read >= consts::MIN_RANDOM_CHUNKS,
            "stress read underflow: expected at least {} chunks, got {} (random_ops_done={})",
            consts::MIN_RANDOM_CHUNKS,
            random_seek.chunks_read,
            random_seek.random_ops_done
        );

        phase3_fast_seek_burst(&mut audio, &mut rng, max_seek_secs);
        phase4_sequential_after_burst(&mut audio);
        phase5_revisit_seeks(
            &mut audio,
            &random_seek.seek_positions,
            random_seek.random_ops_done,
        );

        audio
    })
    .await
    .expect("read phase join");

    if !ephemeral {
        let (files, bytes) = file_count_and_size(temp_dir.path());
        assert!(files > 0, "expected cache files on disk, found none");
        assert!(bytes > 0, "expected non-empty cache files");
    }

    drop(audio);
    let final_stats = events_task.await.expect("event collection must complete");
    assert_eq!(
        final_stats.errors, 0,
        "expected no file download/read errors during stress"
    );
    let transfer_events = final_stats
        .request_started_events
        .saturating_add(final_stats.request_completed_events);
    assert!(
        transfer_events > 0,
        "the stats task must observe the file's transfer events"
    );
}
