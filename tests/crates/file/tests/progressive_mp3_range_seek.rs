#![cfg(not(any(target_arch = "wasm32", target_os = "android")))]

use std::{
    convert::Infallible,
    io::{Read, Seek, SeekFrom},
    sync::atomic::AtomicU64,
};

use ::kithara::{
    assets::{AssetStore, StorageBackend},
    decode::{DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory},
    file::{File, FileConfig},
    platform::{
        sync::{Arc, Mutex},
        time::{Duration, timeout},
        tokio::task::spawn_blocking,
    },
    resampler::NoResamplerBackend,
    stream::{AudioCodec, MediaInfo, SourcePhase, Stream},
};
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use kithara_integration_tests::{
    ModeledServer,
    bufpool_ext::{TestPools, pools},
};
use kithara_test_utils::{kithara, wait_until};

const HEAD: usize = 65536;
const FRAME_SIZE: usize = 417;
const FRAMES: usize = 6000;
const TOTAL: usize = FRAME_SIZE * FRAMES;
const BACKFILL: usize = 1024;

#[derive(Clone, Default)]
struct RangeState {
    requests: Arc<Mutex<Vec<(usize, usize)>>>,
}

fn mp3_bytes() -> Vec<u8> {
    let mut frame = vec![0; FRAME_SIZE];
    frame[..3].copy_from_slice(&[0xff, 0xfb, 0x90]);
    frame.repeat(FRAMES)
}

fn xing_mp3_bytes(with_bytes_and_toc: bool) -> Vec<u8> {
    let mut frame = vec![0; FRAME_SIZE];
    frame[..3].copy_from_slice(&[0xff, 0xfb, 0x90]);
    let mut xing = frame.clone();
    let frames_u32 = u32::try_from(FRAMES).expect("frame count fits u32");
    xing[36..40].copy_from_slice(b"Xing");
    xing[44..48].copy_from_slice(&frames_u32.to_be_bytes());
    let mut out = xing;
    for _ in 0..FRAMES {
        out.extend_from_slice(&frame);
    }
    if with_bytes_and_toc {
        let total = u32::try_from(out.len()).expect("Xing byte length fits u32");
        out[40..44].copy_from_slice(&7_u32.to_be_bytes());
        out[48..52].copy_from_slice(&total.to_be_bytes());
        for index in 0..100 {
            let offset = FRAME_SIZE + index * (FRAMES / 100) * FRAME_SIZE;
            out[52 + index] = u8::try_from(256 * offset / out.len()).expect("TOC fraction fits u8");
        }
    } else {
        out[40..44].copy_from_slice(&1_u32.to_be_bytes());
    }
    out
}

async fn serve_chunked_unknown_len(bytes: Vec<u8>) -> Response {
    let chunk = Bytes::copy_from_slice(&bytes[..HEAD]);
    let body =
        Body::from_stream(stream::iter(vec![Ok::<_, Infallible>(chunk)]).chain(stream::pending()));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .body(body)
        .expect("chunked unknown-length response")
}

async fn serve(State(state): State<RangeState>, headers: HeaderMap) -> Response {
    let bytes = mp3_bytes();
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
        .and_then(|value| value.split_once('-'))
        .map(|(start, end)| {
            (
                start.parse::<usize>().expect("range start"),
                end.parse::<usize>().unwrap_or(TOTAL - 1),
            )
        });
    let (start, end) = range.unwrap_or((0, TOTAL - 1));
    if range.is_some() {
        state.requests.lock().push((start, end));
    }
    let delivered = if start < HEAD + BACKFILL {
        if start == 0 { HEAD } else { BACKFILL }
    } else {
        2 * HEAD
    };
    let landed_end = (start + delivered).min(end + 1);
    let chunk = Bytes::copy_from_slice(&bytes[start..landed_end]);
    let body = if landed_end <= end {
        Body::from_stream(stream::iter(vec![Ok::<_, Infallible>(chunk)]).chain(stream::pending()))
    } else {
        Body::from(chunk)
    };
    let response = Response::builder().header(header::CONTENT_TYPE, "audio/mpeg");
    if range.is_some() {
        response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{TOTAL}"),
            )
            .body(body)
            .expect("chunked range response")
    } else {
        response
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, TOTAL.to_string())
            .body(body)
            .expect("stalled head response")
    }
}

#[kithara::test(
    tokio,
    multi_thread,
    timeout(Duration::from_secs(20)),
    hang_timeout_secs(5)
)]
#[case::symphonia(DecoderBackend::Symphonia)]
#[case::apple(platform = apple, DecoderBackend::Apple)]
async fn progressive_mp3_seeks_jump_resume_pcm_and_preserve_backfill_coverage(
    #[case] backend: DecoderBackend,
) {
    let state = RangeState::default();
    let server = ModeledServer::new(
        Router::new()
            .route("/podcast.mp3", get(serve))
            .with_state(state.clone()),
    );
    let pools = pools();
    let config = FileConfig::for_src(server.url("/podcast.mp3").into())
        .downloader(server.downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build();
    let mut input = Stream::<File<TestPools>>::new(config)
        .await
        .expect("progressive stream");
    let probe = input.probe();
    let playhead = input.playhead_write();
    playhead.set_duration(Some(Duration::from_secs_f64(
        (f64::from(u32::try_from(FRAMES).expect("frame count fits u32")) * 1152.0 - 529.0)
            / 44100.0,
    )));
    let read = spawn_blocking(move || {
        let mut first = [0; 1];
        input.read_exact(&mut first).expect("initial prefix");
        assert_eq!(
            input.seek(SeekFrom::End(0)).expect("active EOF seek"),
            TOTAL as u64
        );
        assert_eq!(input.read(&mut first).expect("active EOF read"), 0);
        input.seek(SeekFrom::Start(0)).expect("restore head");
        let config: DecoderConfig<NoResamplerBackend, TestPools> = DecoderConfig::builder()
            .backend(backend)
            .gapless(false)
            .pools(pools)
            .build();
        let mut decoder = DecoderFactory::create_from_media_info(
            input,
            &MediaInfo::from(AudioCodec::Mp3),
            config,
        )
        .expect("progressive MPEG decoder");
        assert!(matches!(
            decoder.next_chunk().expect("initial decode"),
            DecoderChunkOutcome::Chunk(_)
        ));
        for seconds in [120, 48, 155] {
            let target = Duration::from_secs(seconds);
            let before = state.requests.lock().len();
            decoder.seek(target).expect("range seek");
            let chunk = match decoder.next_chunk().expect("PCM after seek") {
                DecoderChunkOutcome::Chunk(chunk) => chunk,
                DecoderChunkOutcome::Pending(reason) => {
                    panic!("blocking seek left pending PCM: {reason:?}")
                }
                DecoderChunkOutcome::Advanced => continue,
                DecoderChunkOutcome::Eof => panic!("seek inside podcast reached EOF"),
            };
            assert!(chunk.frames() > 0);
            assert!(chunk.samples.iter().all(|sample| sample.is_finite()));
            assert!(
                chunk.meta.frame_offset.abs_diff(seconds * 44100) <= 1,
                "trim must land PCM at {seconds}s: {:?}",
                chunk.meta
            );
            let expected = usize::try_from(seconds).expect("seek seconds fit usize") * 44100 / 1152
                * FRAME_SIZE;
            let requests = state.requests.lock();
            assert!(
                requests[before..]
                    .iter()
                    .any(|(start, _)| start.abs_diff(expected) < 16384),
                "seek to {seconds}s must jump near byte {expected}: {:?}",
                &requests[before..]
            );
            drop(requests);
        }
        decoder
    });
    let decoder = timeout(Duration::from_secs(10), read)
        .await
        .expect("all seeks must skip stalled gaps")
        .expect("reader task");
    wait_until(Duration::from_secs(2), "prefix backfill landed", || {
        probe.phase_at(HEAD as u64..(HEAD + BACKFILL) as u64) == SourcePhase::Ready
    })
    .await
    .expect("backfill starts after seek tail");
    assert_eq!(
        probe.phase_at(100000..100001),
        SourcePhase::Waiting,
        "skipped prefix stays uncached"
    );
    assert!(
        playhead.cached() >= Duration::from_secs(155),
        "prefix backfill must preserve tail coverage: {:?}",
        playhead.cached()
    );
    drop(decoder);
}

#[kithara::test(
    tokio,
    multi_thread,
    timeout(Duration::from_secs(20)),
    hang_timeout_secs(5)
)]
#[case::symphonia_xing_with_bytes(DecoderBackend::Symphonia, true)]
#[case::symphonia_xing_frames_only(DecoderBackend::Symphonia, false)]
#[case::apple_xing_with_bytes(platform = apple, DecoderBackend::Apple, true)]
#[case::apple_xing_frames_only(platform = apple, DecoderBackend::Apple, false)]
async fn progressive_chunked_mp3_without_content_length_seeks_within_cached_prefix(
    #[case] backend: DecoderBackend,
    #[case] xing_with_bytes: bool,
) {
    let bytes = xing_mp3_bytes(xing_with_bytes);
    let server = ModeledServer::new(Router::new().route(
        "/chunked.mp3",
        get({
            let bytes = bytes.clone();
            move || serve_chunked_unknown_len(bytes.clone())
        }),
    ));
    let pools = pools();
    let config = FileConfig::for_src(server.url("/chunked.mp3").into())
        .downloader(server.downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build();
    let input = Stream::<File<TestPools>>::new(config)
        .await
        .expect("chunked stream");
    let probe = input.probe();
    wait_until(Duration::from_secs(2), "chunked head prefix cached", || {
        probe.phase_at(0..HEAD as u64) == SourcePhase::Ready
    })
    .await
    .expect("head chunk landed");
    let read = spawn_blocking(move || {
        let mut input = input;
        let mut first = [0; 1];
        input.read_exact(&mut first).expect("initial prefix");
        assert!(
            input.len().is_none(),
            "chunked 200 without Content-Length has unknown length"
        );
        input.seek(SeekFrom::Start(0)).expect("restore head");
        let config: DecoderConfig<NoResamplerBackend, TestPools> = DecoderConfig::builder()
            .backend(backend)
            .byte_len_handle(Arc::new(AtomicU64::new(0)))
            .gapless(false)
            .pools(pools)
            .build();
        let mut decoder = DecoderFactory::create_from_media_info(
            input,
            &MediaInfo::from(AudioCodec::Mp3),
            config,
        )
        .expect("chunked MPEG decoder");
        assert!(decoder.duration().is_some());

        let mut decoded = Duration::ZERO;
        while decoded < Duration::from_secs(1) {
            match decoder.next_chunk().expect("initial prefix decode") {
                DecoderChunkOutcome::Chunk(chunk) => decoded = chunk.meta.end_timestamp,
                other => panic!("cached prefix must decode cleanly: {other:?}"),
            }
        }

        decoder
            .seek(Duration::from_millis(500))
            .expect("backward seek within cached prefix must succeed without Content-Length");
        let chunk = match decoder.next_chunk().expect("PCM after cached-prefix seek") {
            DecoderChunkOutcome::Chunk(chunk) => chunk,
            other => panic!("cached-prefix seek left non-chunk outcome: {other:?}"),
        };
        assert!(chunk.frames() > 0);
        assert!(chunk.samples.iter().all(|sample| sample.is_finite()));
        assert!(
            chunk.meta.frame_offset.abs_diff(44100 / 2) <= 1,
            "seek must land near 500 ms: {:?}",
            chunk.meta
        );
    });
    timeout(Duration::from_secs(10), read)
        .await
        .expect("cached-prefix seek must finish without waiting for Content-Length")
        .expect("reader task");
}
