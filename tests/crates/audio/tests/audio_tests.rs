#![cfg(not(target_arch = "wasm32"))]

use std::{fs::File, io::Write, num::NonZeroU32};

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{
        AudioConfig, AudioControl, AudioEvent, AudioRead, AudioSession, ChunkOutcome,
        DecoderBackend, DecoderChangeCause, DecoderEvent, ReadOutcome,
    },
    events::{EventBus, EventReceiver},
    file::{FileConfig, FileSrc},
    platform::time::{self, Duration, Instant},
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    signal::{AudioSpec, SegmentId},
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    kithara,
    reads::blocking_audio,
};
use kithara_test_fixtures::{asset::Asset, assets};
use kithara_test_utils::TestTempDir;
use tempfile::NamedTempFile;

/// Polls `audio.read()` until it returns `Frames`, an unrelated `Eof`,
/// or the deadline expires. Returns the number of frames read on
/// success.
async fn wait_for_frames<R: AudioRead>(audio: &mut R, budget: Duration) -> usize {
    let mut buf = [0.0f32; 256];
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Frames { count, .. }) => return count.get(),
            Ok(ReadOutcome::Eof { .. }) => return 0,
            Ok(ReadOutcome::Pending { .. }) => {
                time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => panic!("decode error while waiting for frames: {error}"),
        }
    }
    panic!("timed out waiting for ReadOutcome::Frames");
}

/// Write test WAV to a temp file and return config for it.
///
/// The returned [`TestTempDir`] owns an isolated cache directory —
/// callers keep it alive for the lifetime of the test so the shared
/// app cache at `env::temp_dir()/kithara` stays untouched, and the
/// directory is auto-deleted when the test returns.
///
/// Every reader in this file pulls off the real-time thread — from a
/// blocking pool thread or from the test task itself, never from a render
/// callback. Reads publish their events inline on that owning thread; deck
/// callbacks consume only PCM packets and report through deck channels.
fn test_wav_config(
    tmp: &NamedTempFile,
    worker: &PlayWorker<TestPools>,
) -> (TestTempDir, AudioConfig<kithara::file::File<TestPools>>) {
    let cache = TestTempDir::new();
    let file_config = FileConfig::for_src(FileSrc::Local(tmp.path().to_path_buf()))
        .store(
            AssetStore::builder(worker.pools().clone())
                .backend(StorageBackend::Disk {
                    root: cache.path().to_path_buf(),
                })
                .build(),
        )
        .build();
    let config = AudioConfig::<kithara::file::File<TestPools>>::for_stream(file_config)
        .hint("wav".to_string())
        .build();
    (cache, config)
}

#[kithara::test(tokio)]
#[case::short(wav_16(); cfg(not(android)))]
#[case::regular(wav_1000(); cfg(not(android)))]
#[case::android_short(platform = android, wav_16())]
#[case::android_regular(platform = android, wav_1000())]
async fn test_audio_new(#[case] wav_input: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_input, &worker);
    let _audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();
}

/// The decoder topic opens with the initial `DecoderChanged`.
///
/// The receiver takes that one topic on purpose. A multi-member set polls its
/// members in declaration order, so a worker that already enqueued
/// `AudioEvent::FormatDetected` on its first pass would preempt this event on
/// a shared receiver no matter which was published first.
#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn test_audio_new_publishes_initial_decoder_changed(wav_1000: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_1000, &worker);
    let bus = EventBus::new(16);
    let mut events: EventReceiver<DecoderEvent> = bus.subscribe();
    let config = AudioConfig::<kithara::file::File<TestPools>>::for_stream(config.stream().clone())
        .maybe_hint(config.hint().map(str::to_owned))
        .events(bus)
        .build();

    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();
    #[cfg(target_os = "android")]
    let expected_backend = DecoderBackend::Android;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let expected_backend = DecoderBackend::Apple;
    #[cfg(not(any(target_os = "android", target_os = "macos", target_os = "ios")))]
    let expected_backend = DecoderBackend::Symphonia;

    match events.try_recv().map(|env| env.event) {
        Ok(DecoderEvent::DecoderChanged {
            backend,
            sample_rate,
            channels,
            cause,
            ..
        }) => {
            assert_eq!(backend, expected_backend);
            assert_eq!(sample_rate, audio.spec().sample_rate.get());
            assert_eq!(channels, audio.spec().channels);
            assert_eq!(cause, DecoderChangeCause::Initial);
        }
        other => panic!("expected initial DecoderChanged event, got {other:?}"),
    }
}

/// A receiver over several topics reports no order between them.
///
/// It polls its members in declaration order and yields the first that holds
/// an event, so `TestEvent`'s `Audio` preempts a `Decoder` event published
/// before it. Publication order survives only inside one topic.
#[kithara::test]
fn a_shared_receiver_prefers_its_earlier_declared_topic() {
    let bus = EventBus::new(16);
    let mut shared: EventReceiver<TestEvent> = bus.subscribe();
    let mut decoder: EventReceiver<DecoderEvent> = bus.subscribe();
    let spec = AudioSpec::new(2, NonZeroU32::new(44_100).expect("test rate"));

    bus.publish(DecoderEvent::TransitionHold {
        source_exhausted: false,
    });
    bus.publish(AudioEvent::FormatDetected { spec });

    assert!(matches!(
        shared.try_recv().map(|env| env.event),
        Ok(TestEvent::Audio(AudioEvent::FormatDetected { .. }))
    ));
    assert!(matches!(
        decoder.try_recv().map(|env| env.event),
        Ok(DecoderEvent::TransitionHold { .. })
    ));
}

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn test_audio_spec(wav_1000: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_1000, &worker);
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();

    let spec = audio.spec();
    assert_eq!(spec.sample_rate.get(), 44100);
    assert_eq!(spec.channels, 2);
}

#[kithara::test(tokio, timeout(Duration::from_secs(20)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn test_audio_read(wav_1000: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_1000, &worker);
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();
    let audio = kithara_integration_tests::mock::with_blocking_reads(audio);

    let (_audio, (total_read, saw_eof)) = blocking_audio(audio, |audio| {
        let mut buf = [0.0f32; 256];
        let mut total_read = 0usize;
        let saw_eof = loop {
            match audio.read(&mut buf).expect("read") {
                ReadOutcome::Pending { .. } => break false,
                ReadOutcome::Frames { count, .. } => total_read += count.get(),
                ReadOutcome::Eof { .. } => break true,
            }
        };
        (total_read, saw_eof)
    })
    .await;

    assert!(total_read > 0);
    assert!(saw_eof);
}

#[kithara::test(tokio)]
#[case::tiny(wav_100(), 4; cfg(not(android)))]
#[case::wide(wav_1000(), 64; cfg(not(android)))]
#[case::android_tiny(platform = android, wav_100(), 4)]
#[case::android_wide(platform = android, wav_1000(), 64)]
async fn test_audio_read_small_buffer(#[case] wav_input: NamedTempFile, #[case] buf_len: usize) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_input, &worker);
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();

    let (_audio, outcome) = blocking_audio(audio, move |audio| {
        let mut buf = vec![0.0f32; buf_len];
        audio.read(&mut buf)
    })
    .await;
    let outcome = outcome.expect("read");
    let ReadOutcome::Frames { count, .. } = outcome else {
        panic!("expected Frames, got {outcome:?}");
    };

    assert_eq!(count.get(), buf_len);
}

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn test_audio_seek(wav_44100: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_44100, &worker);
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();

    let (audio, initial_read) = blocking_audio(audio, |audio| {
        let mut buf = [0.0f32; 256];
        audio.read(&mut buf)
    })
    .await;
    let _ = initial_read;

    let (mut audio, result) =
        blocking_audio(audio, |audio| audio.seek(Duration::from_secs(0))).await;
    assert!(result.is_ok());
    kithara_integration_tests::mock::wait_for_preload(&mut audio, "seek to start").await;

    let (_audio, read_result) = blocking_audio(audio, |audio| {
        let mut buf = [0.0f32; 256];
        audio.read(&mut buf)
    })
    .await;
    assert!(matches!(read_result, Ok(ReadOutcome::Frames { .. })));
}

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn test_audio_playback_progress_uses_output_commit(wav_1024: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_1024, &worker);
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();

    let mut buf = [0.0f32; 256];
    let (audio, read_result) = blocking_audio(audio, move |audio| audio.read(&mut buf)).await;
    assert!(matches!(read_result, Ok(ReadOutcome::Frames { .. })));
    assert!(audio.position().as_millis() > 0);
    assert!(audio.duration().is_some());
    assert_eq!(audio.committed_segment(), Some(SegmentId::FIRST));
    assert!(
        audio.committed_segment().is_some(),
        "playback progress was not observed"
    );
}

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn test_seek_emits_matching_playback_progress(wav_176400: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_176400, &worker);
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();

    let (mut audio, seek_result) =
        blocking_audio(audio, |audio| audio.seek(Duration::from_secs_f64(2.5))).await;
    seek_result.unwrap();
    let expected_segment = audio.segment();
    assert_eq!(expected_segment, SegmentId::FIRST.next());
    kithara_integration_tests::mock::wait_for_preload(&mut audio, "seek commit").await;
    let mut buf = [0.0f32; 256];
    let (audio, read_result) = blocking_audio(audio, move |audio| audio.read(&mut buf)).await;
    assert!(matches!(read_result, Ok(ReadOutcome::Frames { .. })));
    assert_eq!(audio.committed_segment(), Some(expected_segment));
}

#[kithara::test(tokio)]
#[case::read(false; cfg(not(android)))]
#[case::chunk(true; cfg(not(android)))]
#[case::android_read(platform = android, false)]
#[case::android_chunk(platform = android, true)]
async fn test_seek_complete_emitted_only_after_output_commit(
    wav_176400: NamedTempFile,
    #[case] next_chunk: bool,
) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_176400, &worker);
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap();

    let (mut audio, seek_result) =
        blocking_audio(audio, |audio| audio.seek(Duration::from_secs_f64(1.5))).await;
    seek_result.unwrap();
    let expected_segment = audio.segment();
    kithara_integration_tests::mock::wait_for_preload(&mut audio, "seek commit").await;
    assert_ne!(
        audio.committed_segment(),
        Some(expected_segment),
        "seek must not commit before output"
    );
    let (mut audio, committed) = blocking_audio(audio, move |audio| {
        if next_chunk {
            match audio.next_chunk() {
                Ok(ChunkOutcome::Chunk(chunk)) => {
                    assert_eq!(chunk.meta.segment, expected_segment);
                    chunk.frames() > 0
                }
                outcome => panic!("a ready segment must yield a chunk, got {outcome:?}"),
            }
        } else {
            let mut buf = [0.0f32; 512];
            matches!(audio.read(&mut buf), Ok(ReadOutcome::Frames { count, .. }) if count.get() > 0)
        }
    })
    .await;
    assert!(committed, "read must commit PCM output");
    assert_eq!(audio.committed_segment(), Some(expected_segment));
    assert!(
        audio.committed_segment().is_some(),
        "expected committed output"
    );
    assert!(
        audio.current_segment_ready(),
        "expected matching seek readiness receipt"
    );
}

#[kithara::test(tokio, timeout(Duration::from_secs(5)))]
#[case::single(false; cfg(not(android)))]
#[case::idempotent(true; cfg(not(android)))]
#[case::android_single(platform = android, false)]
#[case::android_idempotent(platform = android, true)]
async fn test_audio_preload(wav_1000: NamedTempFile, #[case] second_preload: bool) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_1000, &worker);
    let mut audio = kithara_integration_tests::mock::load_source_audio(&worker, config)
        .await
        .unwrap();

    assert!(
        !audio.is_preloaded(),
        "fresh Audio must not advertise preloaded state"
    );

    audio.preload().expect("preload must succeed");
    if second_preload {
        audio.preload().expect("second preload must succeed");
    }

    assert!(audio.is_preloaded(), "preload must flip the latch");

    let frames = wait_for_frames(&mut audio, Duration::from_secs(2)).await;
    assert!(frames > 0, "preload must produce at least one frame");
}

#[kithara::test(tokio, timeout(Duration::from_secs(5)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn test_audio_preload_rearms_after_seek(wav_44100: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_44100, &worker);
    let mut audio = kithara_integration_tests::mock::load_source_audio(&worker, config)
        .await
        .unwrap();

    audio.preload().expect("preload must succeed");
    let initial = wait_for_frames(&mut audio, Duration::from_secs(2)).await;
    assert!(initial > 0, "initial read must produce samples");

    audio.seek(Duration::from_millis(100)).unwrap();
    audio.preload().expect("preload after seek must succeed");

    let after_seek = wait_for_frames(&mut audio, Duration::from_secs(2)).await;
    assert!(
        after_seek > 0,
        "seek must re-arm preload so the next read produces samples"
    );
}

/// `preloaded` is a one-way latch: once set by `preload()`, it must
/// survive seeks.  If seek resets it, the audio callback switches to
/// blocking recv — parking the thread on every empty ringbuf poll.
#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn preloaded_survives_seek(wav_88200: NamedTempFile) {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region).build());
    let (_cache, config) = test_wav_config(&wav_88200, &worker);
    let mut audio = kithara_integration_tests::mock::load_source_audio(&worker, config)
        .await
        .expect("create audio");

    audio.preload().expect("preload must succeed");
    let initial = wait_for_frames(&mut audio, Duration::from_secs(2)).await;
    assert!(initial > 0, "preload must deliver before seek");
    assert!(audio.is_preloaded());

    audio.seek(Duration::from_millis(100)).unwrap();
    assert!(audio.is_preloaded(), "seek must not reset preloaded");

    let after_seek = wait_for_frames(&mut audio, Duration::from_secs(2)).await;
    assert!(after_seek > 0, "must read samples after seek");
}

fn prepared_wav(asset: &Asset) -> NamedTempFile {
    let tmp = NamedTempFile::new().expect("temporary audio file");
    File::create(tmp.path())
        .expect("open temporary audio file")
        .write_all(asset.bytes())
        .expect("copy prepared audio");
    tmp
}

#[kithara::fixture]
fn wav_16() -> NamedTempFile {
    prepared_wav(&assets::audio_wav_frames_16())
}

#[kithara::fixture]
fn wav_100() -> NamedTempFile {
    prepared_wav(&assets::audio_wav_frames_100())
}

#[kithara::fixture]
fn wav_1000() -> NamedTempFile {
    prepared_wav(&assets::audio_wav_frames_1000())
}

#[kithara::fixture]
fn wav_1024() -> NamedTempFile {
    prepared_wav(&assets::audio_wav_frames_1024())
}

#[kithara::fixture]
fn wav_44100() -> NamedTempFile {
    prepared_wav(&assets::audio_wav_frames_44100())
}

#[kithara::fixture]
fn wav_88200() -> NamedTempFile {
    prepared_wav(&assets::audio_wav_frames_88200())
}

#[kithara::fixture]
fn wav_176400() -> NamedTempFile {
    prepared_wav(&assets::audio_wav_frames_176400())
}
