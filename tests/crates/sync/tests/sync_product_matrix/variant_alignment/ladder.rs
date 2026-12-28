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
use kithara_integration_tests::{Content, Delivery, FixtureBehavior, TestServerHelper, kithara};
use kithara_test_fixtures::{
    assets::hls_alignment_truth_indexed_click_track,
    hls_fixtures::load_variant,
    variant_input::{
        AlignmentLadder, TWO_DECK_ALIGNMENT_CHANNELS, TWO_DECK_ALIGNMENT_FRAMES,
        TWO_DECK_ALIGNMENT_SAMPLE_RATE, two_deck_alignment_inputs,
    },
};

use super::super::{PreparedSources, synthetic_sources};

const TARGET_DURATION: u64 = 2;
const PLAYLIST_VERSION: u8 = 7;
pub(super) const THROTTLED_MEDIA: &str = "throttled.m4s";
pub(super) const SAMPLE_BYTES: usize = 16_384;
pub(super) const SAFETY_FACTOR: u32 = 8;
const THROTTLE_FROM_SEGMENT: usize = 5;
pub(super) const THROTTLE_MS: u64 = 250;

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
    const BEAT_PERIOD_SECS: f64 = 0.5;
    const ALIGNMENT_BPM: f64 = 120.0;
    const GRID_REVISION: u64 = 1;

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

/// A free box keeps short media bodies above the network estimator's sample floor.
fn prepare_auto_segment(bytes: &mut Vec<u8>, codec: AudioCodec, index: usize) -> bool {
    let throttled = codec == AudioCodec::Flac && index >= THROTTLE_FROM_SEGMENT;
    let seed = codec != AudioCodec::Flac && index == 0;
    if (throttled || seed) && bytes.len() < SAMPLE_BYTES {
        let size = (SAMPLE_BYTES - bytes.len()).max(8);
        let end = bytes.len() + size;
        bytes.extend(u32::try_from(size).expect("bounded box size").to_be_bytes());
        bytes.extend_from_slice(b"free");
        bytes.resize(end, 0);
    }
    throttled
}

fn throttled_downloader(sources: &PreparedSources) -> Downloader {
    const MIN_SWITCH_MS: u64 = 0;
    const URGENT_BUFFER_SECS: u64 = 5;
    const SOFT_TIMEOUT_MS: u64 = 1_000;

    let abr_settings = AbrSettings::builder()
        .min_switch_interval(Duration::from_millis(MIN_SWITCH_MS))
        .min_buffer_for_up_switch(Duration::ZERO)
        .urgent_downswitch_buffer(Duration::from_secs(URGENT_BUFFER_SECS))
        .throughput_safety_factor(f64::from(SAFETY_FACTOR))
        .throughput_sample_min_interval(Duration::ZERO)
        .bandwidth_emit_min_interval(Duration::ZERO)
        .up_hysteresis_ratio(1.0)
        .down_hysteresis_ratio(1.0)
        .initial_throughput_bps(None)
        .build();
    Downloader::new(
        DownloaderConfig::for_client(
            sources
                .server
                .modeled_client(NetOptions::default(), CancelToken::never()),
        )
        .abr_settings(abr_settings)
        .max_concurrent(1)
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
        for (index, (mut bytes, duration)) in segments.enumerate() {
            let throttled_segment =
                throttled && prepare_auto_segment(&mut bytes, input.codec, index);
            let (name, delivery) = if throttled_segment {
                (
                    THROTTLED_MEDIA,
                    Delivery::Throttle {
                        chunk: bytes.len(),
                        delay_ms: THROTTLE_MS,
                    },
                )
            } else {
                ("segment.m4s", Delivery::Normal)
            };
            let url = serve(&sources.server, bytes, name, delivery);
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
        sources.deck_b_downloader = Some(throttled_downloader(&sources));
    }
    sources
}

/// Source PCM truth for the alignment click track, as interleaved `f32`.
///
/// # Panics
///
/// Panics when the stored truth body is not the authored click-track length.
pub(super) fn truth_pcm() -> Vec<f32> {
    const PCM_SCALE: f32 = 32_768.0;

    let bytes = hls_alignment_truth_indexed_click_track().bytes();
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

#[kithara::test(native)]
fn automatic_demotion_survives_the_incoming_aac_seed() {
    use kithara::abr::{BandwidthSource, Estimator, ThroughputEstimator};

    let inputs = two_deck_alignment_inputs(AlignmentLadder::RealEncoder);
    let estimator = ThroughputEstimator::new();
    let fast = Duration::from_micros(500);
    let threshold = |index: usize| inputs[index].bit_rate * u64::from(SAFETY_FACTOR);
    let sample = |variant: usize, index: usize, duration| {
        let input = &inputs[variant];
        let mut package = load_variant(input).expect("registered alignment click-track package");
        let bytes = &mut package.media_segments[index];
        assert_eq!(
            prepare_auto_segment(bytes, input.codec, index),
            variant == 0
        );
        estimator.push_sample(
            u64::try_from(bytes.len()).expect("sample size fits u64"),
            duration,
            BandwidthSource::Network,
        );
        estimator.estimate_bps().expect("measured throughput")
    };
    assert!(sample(2, 0, fast) >= threshold(0));
    let slow = sample(0, THROTTLE_FROM_SEGMENT, Duration::from_millis(THROTTLE_MS));
    assert!((threshold(3)..threshold(2)).contains(&slow));
    let incoming = sample(3, 0, fast);
    assert!(
        (threshold(3)..threshold(2)).contains(&incoming),
        "{incoming}"
    );
}
