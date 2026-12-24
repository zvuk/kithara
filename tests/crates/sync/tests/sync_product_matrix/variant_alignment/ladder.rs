use std::num::NonZeroU16;

use kithara::{
    abr::AbrSettings,
    beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION},
    download::{Downloader, DownloaderConfig},
    net::NetOptions,
    platform::{CancelToken, sync::Arc, time::Duration, tokio::runtime::Handle},
    stream::AudioCodec,
    sync::Meter,
};
use kithara_integration_tests::{Content, Delivery, FixtureBehavior, TestServerHelper};
use kithara_test_fixtures::{
    assets::hls_alignment_truth_click_track,
    hls_fixtures::load_variant,
    variant_input::{
        AlignmentLadder, TWO_DECK_ALIGNMENT_CHANNELS, TWO_DECK_ALIGNMENT_FRAMES,
        TWO_DECK_ALIGNMENT_SAMPLE_RATE, two_deck_alignment_inputs,
    },
};

use super::super::{PreparedSources, synthetic_sources};

const TARGET_DURATION: u64 = 2;
const PLAYLIST_VERSION: u8 = 7;
const BEAT_PERIOD_SECS: f64 = 0.5;
const ALIGNMENT_BPM: f64 = 120.0;
const GRID_REVISION: u64 = 1;
const THROTTLE_BIT_RATE: u64 = 64_000;
const THROTTLE_FROM_SEGMENT: usize = 2;
const THROTTLE_CHUNK: usize = 4_096;
const THROTTLE_DELAY_MS: u64 = 60;
const MIN_SWITCH_MS: u64 = 250;
const URGENT_BUFFER_SECS: u64 = 5;
const INITIAL_THROUGHPUT_BPS: u64 = 2_000_000;
const SOFT_TIMEOUT_MS: u64 = 500;
const PCM_SCALE: f32 = 32_768.0;

fn serve(server: &TestServerHelper, bytes: Vec<u8>, name: &str, delivery: Delivery) -> String {
    server
        .register_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(bytes),
                content_type: None,
            },
            delivery,
        })
        .child_url(name)
        .to_string()
}

fn codec_string(codec: AudioCodec) -> &'static str {
    match codec {
        AudioCodec::Flac => "fLaC",
        AudioCodec::AacLc => "mp4a.40.2",
        AudioCodec::AacHe => "mp4a.40.5",
        AudioCodec::AacHeV2 => "mp4a.40.29",
        other => panic!("unexpected alignment codec {other:?}"),
    }
}

fn click_track_grid() -> Arc<BeatGridModel> {
    let seconds = num_traits::cast::<usize, f64>(TWO_DECK_ALIGNMENT_FRAMES)
        .expect("bounded source frames")
        / f64::from(TWO_DECK_ALIGNMENT_SAMPLE_RATE);
    let beat_count = num_traits::cast::<f64, i32>((seconds / BEAT_PERIOD_SECS).ceil())
        .expect("bounded beat count");
    let beats = (0..beat_count)
        .map(|ordinal| GridBeat {
            at: f64::from(ordinal) * BEAT_PERIOD_SECS,
            ordinal: i64::from(ordinal),
        })
        .collect();
    let raw = RawBeatGrid {
        state: BeatGridState::Final,
        duration: Some(seconds),
        meter: Some(Meter {
            beats_per_bar: NonZeroU16::new(4).expect("four beats fit a bar"),
            origin_beat_ordinal: 1,
        }),
        model_id: "two-deck-alignment".to_owned(),
        beats,
        bpm: ALIGNMENT_BPM,
        schema_version: SCHEMA_VERSION,
        revision: GRID_REVISION,
    };
    Arc::new(BeatGridModel::try_from(raw).expect("click-track beat grid"))
}

fn throttled_downloader(sources: &PreparedSources) -> Downloader {
    let abr_settings = AbrSettings::builder()
        .min_switch_interval(Duration::from_millis(MIN_SWITCH_MS))
        .min_buffer_for_up_switch(Duration::ZERO)
        .urgent_downswitch_buffer(Duration::from_secs(URGENT_BUFFER_SECS))
        .throughput_safety_factor(1.0)
        .up_hysteresis_ratio(1.0)
        .down_hysteresis_ratio(1.0)
        .initial_throughput_bps(Some(INITIAL_THROUGHPUT_BPS))
        .build();
    Downloader::new(
        DownloaderConfig::for_client(
            sources
                .server
                .modeled_client(NetOptions::default(), CancelToken::never()),
        )
        .abr_settings(abr_settings)
        .soft_timeout(Duration::from_millis(SOFT_TIMEOUT_MS))
        .runtime(Handle::current())
        .build(),
    )
}

/// Serves one alignment ladder and attaches the click-track grid.
pub(super) async fn sources(ladder_kind: AlignmentLadder, throttled: bool) -> PreparedSources {
    let mut sources = synthetic_sources().await;
    let mut master = format!("#EXTM3U\n#EXT-X-VERSION:{PLAYLIST_VERSION}\n");
    for input in &two_deck_alignment_inputs(ladder_kind) {
        let package = load_variant(input).expect("registered alignment click-track package");
        let init = serve(
            &sources.server,
            package.init_segment,
            "init.mp4",
            Delivery::Normal,
        );
        let mut media = format!(
            "#EXTM3U\n#EXT-X-VERSION:{PLAYLIST_VERSION}\n#EXT-X-TARGETDURATION:{TARGET_DURATION}\n\
             #EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"{init}\"\n"
        );
        assert_eq!(
            package.media_segments.len(),
            package.segment_durations_secs.len()
        );
        let segments = package
            .media_segments
            .into_iter()
            .zip(package.segment_durations_secs);
        for (index, (bytes, duration)) in segments.enumerate() {
            let delivery = if throttled
                && input.bit_rate > THROTTLE_BIT_RATE
                && index >= THROTTLE_FROM_SEGMENT
            {
                Delivery::Throttle {
                    chunk: THROTTLE_CHUNK,
                    delay_ms: THROTTLE_DELAY_MS,
                }
            } else {
                Delivery::Normal
            };
            let url = serve(&sources.server, bytes, "segment.m4s", delivery);
            media.push_str(&format!("#EXTINF:{duration:.9},\n{url}\n"));
        }
        media.push_str("#EXT-X-ENDLIST\n");
        let url = serve(
            &sources.server,
            media.into_bytes(),
            "media.m3u8",
            Delivery::Normal,
        );
        master.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{}\"\n{url}\n",
            input.bit_rate,
            codec_string(input.codec)
        ));
    }
    let url = serve(
        &sources.server,
        master.into_bytes(),
        "master.m3u8",
        Delivery::Normal,
    );
    sources.paths = vec![url.clone(), url];
    sources = sources.with_grid(click_track_grid());
    if throttled {
        let downloader = throttled_downloader(&sources);
        sources = sources.with_downloader(downloader);
    }
    sources
}

/// Source PCM truth for the alignment click track, as interleaved `f32`.
///
/// # Panics
///
/// Panics when the stored truth body is not the authored click-track length.
pub(super) fn truth_pcm() -> Vec<f32> {
    let bytes = hls_alignment_truth_click_track().bytes();
    let expected =
        TWO_DECK_ALIGNMENT_FRAMES * usize::from(TWO_DECK_ALIGNMENT_CHANNELS) * size_of::<i16>();
    assert_eq!(bytes.len(), expected, "stored truth PCM length");
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&sample| f32::from(i16::from_le_bytes(sample)) / PCM_SCALE)
        .collect()
}
