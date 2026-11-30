#![cfg(not(target_arch = "wasm32"))]

use hls_m3u8::{MasterPlaylist, MediaPlaylist, tags::VariantStream};
use kithara_drm::{DecryptContext, aes128_cbc_process_chunk};
use kithara_platform::time::Duration;
#[cfg(all(test, target_os = "android"))]
use kithara_test_dylib as _;
use kithara_test_fixtures::{
    assets,
    hls::{HlsBundle, gapless_drm, gapless_plain, long_drm, long_plain, rss_plain, tones_plain},
};
use kithara_test_utils::kithara;

const LABELS: [&str; 4] = ["slq", "smq", "shq", "slossless"];
const LONG_BANDWIDTHS: [u64; 4] = [66_005, 134_107, 269_930, 988_758];
const LONG_CODECS: [&str; 4] = ["mp4a.40.2", "mp4a.40.2", "mp4a.40.2", "fLaC"];
const LONG_SEGMENTS: usize = 37;

const TONES_BANDWIDTHS: [u64; 5] = [66_000, 132_000, 230_000, 392_000, 988_000];
const TONES_CODECS: [&str; 5] = ["mp4a.40.2", "mp4a.40.2", "mp4a.40.2", "mp4a.40.2", "fLaC"];
const TONES_LABELS: [&str; 5] = ["slq", "smq", "shq", "suhq", "slossless"];
const TONES_SEGMENTS: usize = 10;

fn bytes(bundle: &HlsBundle, route: &str) -> Vec<u8> {
    let resource = bundle
        .get(route)
        .unwrap_or_else(|| panic!("bundle has no `{route}`"));
    std::fs::read(resource.path())
        .unwrap_or_else(|error| panic!("read {}: {error}", resource.path().display()))
}

fn text(bundle: &HlsBundle, route: &str) -> String {
    String::from_utf8(bytes(bundle, route))
        .unwrap_or_else(|error| panic!("`{route}` is not UTF-8: {error}"))
}

fn route(uri: &str) -> String {
    if uri.starts_with('/') {
        uri.to_owned()
    } else {
        format!("/hls/{uri}")
    }
}

fn decrypt_aes128(key: [u8; 16], iv: [u8; 16], encrypted: &[u8]) -> Vec<u8> {
    let mut decrypted = vec![0; encrypted.len()];
    let mut context = DecryptContext::new(key, iv);
    let written = aes128_cbc_process_chunk(encrypted, &mut decrypted, &mut context, true)
        .expect("decrypt AES-128 media");
    decrypted.truncate(written);
    decrypted
}

fn variant_info<'a>(stream: &'a VariantStream<'_>) -> (&'a str, u64, Option<String>) {
    match stream {
        VariantStream::ExtXIFrame { uri, stream_data }
        | VariantStream::ExtXStreamInf {
            uri, stream_data, ..
        } => (
            uri,
            stream_data.bandwidth(),
            stream_data.codecs().map(ToString::to_string),
        ),
    }
}

fn variant_uri<'a>(stream: &'a VariantStream<'_>) -> &'a str {
    variant_info(stream).0
}

fn assert_route(bundle: &HlsBundle, uri: &str) {
    let route = route(uri);
    assert!(bundle.get(&route).is_some(), "bundle has no `{route}`");
}

fn assert_master_ladder(
    master: &MasterPlaylist<'_>,
    expected_bandwidths: &[u64],
    expected_codecs: &[&str],
) {
    assert_eq!(master.variant_streams.len(), expected_bandwidths.len());
    let mut actual_bandwidths = Vec::with_capacity(master.variant_streams.len());
    let mut actual_codecs = Vec::with_capacity(master.variant_streams.len());
    for stream in &master.variant_streams {
        let (_uri, bandwidth, codecs) = variant_info(stream);
        actual_bandwidths.push(bandwidth);
        actual_codecs.push(codecs.expect("variant stream declares CODECS"));
    }
    assert_eq!(actual_bandwidths, expected_bandwidths);
    assert_eq!(
        actual_codecs.iter().map(String::as_str).collect::<Vec<_>>(),
        expected_codecs
    );
    assert!(
        actual_bandwidths.windows(2).all(|pair| pair[0] < pair[1]),
        "bandwidth ladder must strictly increase: {actual_bandwidths:?}"
    );
}

fn assert_bundle_with_labels(
    bundle: &HlsBundle,
    encrypted: bool,
    segments: usize,
    labels: &[&str],
) {
    let master_text = text(bundle, bundle.master_route());
    let master = MasterPlaylist::try_from(master_text.as_str()).expect("parse generated master");
    assert_eq!(master.variant_streams.len(), labels.len());

    for stream in &master.variant_streams {
        let uri = variant_uri(stream);
        assert_route(bundle, uri);
        let playlist_route = route(uri);
        let playlist_text = text(bundle, &playlist_route);
        let playlist = playlist_text
            .parse::<MediaPlaylist>()
            .expect("parse generated media playlist");
        assert!(playlist.has_end_list, "`{playlist_route}` must be VOD");
        assert_eq!(
            playlist.segments.values().count(),
            segments,
            "`{playlist_route}` segment count"
        );
        let mut maps = 0;
        let mut keys = 0;
        for segment in playlist.segments.values() {
            assert_route(bundle, segment.uri());
            if let Some(map) = &segment.map {
                maps += 1;
                assert_route(bundle, map.uri());
            }
            for key in segment.keys.iter().filter_map(|key| key.as_ref()) {
                keys += 1;
                assert_route(bundle, key.uri());
            }
        }
        assert_eq!(maps, 1, "`{playlist_route}` EXT-X-MAP count");
        assert_eq!(
            keys,
            segments * usize::from(encrypted),
            "`{playlist_route}` EXT-X-KEY count"
        );
    }

    for label in labels {
        assert_route(bundle, &format!("index-{label}-a1.m3u8"));
    }
}

fn assert_bundle(bundle: &HlsBundle, encrypted: bool, segments: usize) {
    assert_bundle_with_labels(bundle, encrypted, segments, &LABELS);
}

struct RecordedTopology<'a> {
    bandwidths: &'a [u64],
    codecs: &'a [&'a str],
    first_duration: Option<(f64, f64)>,
    lossless_tolerance: Option<f64>,
    middle_duration: f64,
    middle_tolerance: f64,
    segments: usize,
    tail_range: Option<(f64, f64)>,
    target_duration_secs: u64,
}

fn assert_recorded_topology(bundle: &HlsBundle, encrypted: bool, topology: &RecordedTopology<'_>) {
    let master_text = text(bundle, bundle.master_route());
    let master = MasterPlaylist::try_from(master_text.as_str()).expect("parse generated master");
    assert_master_ladder(&master, topology.bandwidths, topology.codecs);
    assert!(
        master.session_keys.is_empty(),
        "master session_keys must be empty (encrypted={encrypted})"
    );

    for stream in &master.variant_streams {
        let uri = variant_uri(stream);
        let playlist_route = route(uri);
        assert_route(bundle, uri);
        let playlist = text(bundle, &playlist_route)
            .parse::<MediaPlaylist>()
            .unwrap_or_else(|error| panic!("parse `{playlist_route}`: {error}"));
        assert_eq!(
            playlist.target_duration,
            Duration::from_secs(topology.target_duration_secs),
            "{playlist_route}"
        );
        assert_eq!(playlist.media_sequence, 1, "{playlist_route}");
        assert!(playlist.has_end_list, "{playlist_route}");
        let segments: Vec<_> = playlist.segments.values().collect();
        assert_eq!(segments.len(), topology.segments, "{playlist_route}");
        let variant_tol = if uri.contains("slossless") {
            topology
                .lossless_tolerance
                .unwrap_or(topology.middle_tolerance)
        } else {
            topology.middle_tolerance
        };
        let mut maps = 0usize;
        let mut keys = 0usize;
        for (index, segment) in segments.iter().enumerate() {
            assert_route(bundle, segment.uri());
            if let Some(map) = &segment.map {
                maps += 1;
                assert_route(bundle, map.uri());
            }
            for key in segment.keys.iter().filter_map(|key| key.as_ref()) {
                keys += 1;
                assert_route(bundle, key.uri());
            }
            let actual = segment.duration.duration().as_secs_f64();
            if index + 1 == topology.segments {
                match topology.tail_range {
                    Some((min, max)) => assert!(
                        (min..=max).contains(&actual),
                        "{playlist_route} tail duration {actual:.3}"
                    ),
                    None => assert!(
                        (actual - 4.2).abs() < variant_tol,
                        "{playlist_route} segment {index} duration {actual:.3} differs from 4.200"
                    ),
                }
                continue;
            }
            let (expected, tol) = if index == 0 {
                topology
                    .first_duration
                    .unwrap_or((topology.middle_duration, variant_tol))
            } else {
                (topology.middle_duration, variant_tol)
            };
            assert!(
                (actual - expected).abs() < tol,
                "{playlist_route} segment {index} duration {actual:.3} differs from {expected:.3}"
            );
        }
        assert_eq!(maps, 1, "{playlist_route} EXT-X-MAP count");
        assert_eq!(
            keys,
            topology.segments * usize::from(encrypted),
            "{playlist_route} EXT-X-KEY count"
        );
    }
}

#[kithara::test(native, flash(false))]
fn generated_plain_and_drm_bundles_are_complete() {
    let plain = long_plain();
    let drm = long_drm();

    assert_bundle(plain, false, LONG_SEGMENTS);
    assert_bundle(drm, true, LONG_SEGMENTS);

    let key: [u8; 16] = bytes(drm, "/hls/slq.key")
        .try_into()
        .expect("16-byte AES key");

    let plain_init = bytes(plain, "/hls/init-slq-a1.mp4");
    let encrypted_init = bytes(drm, "/hls/init-slq-a1.mp4");
    assert_ne!(encrypted_init, plain_init);

    let plain_media = bytes(plain, "/hls/segment-1-slq-a1.m4s");
    let encrypted_media = bytes(drm, "/hls/segment-1-slq-a1.m4s");
    assert_ne!(encrypted_media, plain_media);

    assert_eq!(decrypt_aes128(key, [0; 16], &encrypted_media), plain_media);
}

#[kithara::test(native, flash(false))]
fn generated_long_bundles_match_recorded_topology() {
    let topology = RecordedTopology {
        bandwidths: &LONG_BANDWIDTHS,
        codecs: &LONG_CODECS,
        first_duration: None,
        lossless_tolerance: Some(0.11),
        middle_duration: 6.0,
        middle_tolerance: 0.03,
        segments: LONG_SEGMENTS,
        tail_range: None,
        target_duration_secs: 6,
    };
    assert_recorded_topology(long_plain(), false, &topology);
    assert_recorded_topology(long_drm(), true, &topology);
}

#[kithara::test(native, flash(false))]
fn generated_gapless_bundles_have_the_live_segment_topology() {
    for (bundle, encrypted) in [(gapless_plain(), false), (gapless_drm(), true)] {
        assert_bundle(bundle, encrypted, 9);

        for label in LABELS {
            let tolerance = if label == "slossless" { 0.11 } else { 0.03 };
            let playlist = text(bundle, &format!("/hls/index-{label}-a1.m3u8"))
                .parse::<MediaPlaylist>()
                .expect("parse generated gapless playlist");
            let durations = playlist
                .segments
                .values()
                .map(|segment| segment.duration.duration().as_secs_f64())
                .collect::<Vec<_>>();
            assert_eq!(durations.len(), 9);
            for (actual, expected) in durations
                .iter()
                .zip([4.0, 4.0, 10.0, 10.0, 10.0, 10.0, 10.0, 10.0])
            {
                assert!(
                    (actual - expected).abs() < tolerance,
                    "{label} segment duration {actual:.3} differs from {expected:.3}"
                );
            }
            assert!(
                (3.0..4.0).contains(&durations[8]),
                "{label} tail duration must mirror the short live tail: {:.3}",
                durations[8]
            );
        }
    }
}

#[kithara::test(native, flash(false))]
fn generated_rss_bundle_keeps_the_measured_workload() {
    assert_bundle(rss_plain(), false, 25);
}

#[kithara::test(native, flash(false))]
fn generated_tones_bundle_has_five_distinct_variants_and_monotonic_ladder() {
    let tones = tones_plain();
    assert_bundle_with_labels(tones, false, TONES_SEGMENTS, &TONES_LABELS);
    assert!(
        tones
            .iter()
            .all(|(bundle_route, _)| !bundle_route.ends_with(".key")),
        "plain tones bundle must carry no key resources"
    );

    let master_text = text(tones, tones.master_route());
    let master = MasterPlaylist::try_from(master_text.as_str()).expect("parse tones master");
    assert_master_ladder(&master, &TONES_BANDWIDTHS, &TONES_CODECS);

    for label in TONES_LABELS {
        let tolerance = if label == "slossless" { 0.11 } else { 0.03 };
        let playlist = text(tones, &format!("/hls/index-{label}-a1.m3u8"))
            .parse::<MediaPlaylist>()
            .expect("parse tones variant playlist");
        assert_eq!(playlist.target_duration, Duration::from_secs(6), "{label}");
        assert_eq!(playlist.media_sequence, 1, "{label}");
        assert_eq!(
            playlist.segments.values().count(),
            TONES_SEGMENTS,
            "{label}"
        );
        for segment in playlist.segments.values() {
            let duration = segment.duration.duration().as_secs_f64();
            assert!(
                (duration - 6.0).abs() < tolerance,
                "tones `{label}` segment duration {duration:.3} differs from 6.0"
            );
            assert!(
                segment.keys.is_empty(),
                "tones `{label}` must be unencrypted"
            );
        }
    }
}

#[kithara::test(native, flash(false))]
fn preparation_has_no_silvercomet_or_remote_tones_assets() {
    assert!(
        assets::MANIFEST
            .iter()
            .all(|entry| !entry.name.contains("silvercomet")),
        "manifest must not declare any silvercomet asset"
    );
    assert!(
        assets::tones_hls_plain().entry().unavailable.is_none(),
        "tones bundle must be built locally without network fetch"
    );
}

#[cfg(not(target_os = "android"))]
mod tones_decode {
    use std::{io::Cursor, ops::Range};

    use kithara_decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory};
    use kithara_platform::{sync::Arc, time::Duration};
    use kithara_resampler::NoResamplerBackend;
    use kithara_stream::{AudioCodec, ByteMap, ContainerFormat, MediaInfo, SegmentDescriptor};
    use kithara_test_fixtures::{
        hls::{HlsBundle, tones_plain},
        signal::{deinterleave_left, goertzel_magnitude, rms},
    };
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };

    use super::{TONES_LABELS, bytes};

    #[derive(Clone)]
    struct SingleSegmentMap {
        descriptor: SegmentDescriptor,
        init_range: Range<u64>,
        total_len: u64,
    }

    impl SingleSegmentMap {
        fn new(init_len: usize, seg_len: usize, duration: Duration) -> Self {
            let init_len = u64::try_from(init_len).expect("init fits u64");
            let seg_len = u64::try_from(seg_len).expect("segment fits u64");
            let total_len = init_len + seg_len;
            Self {
                descriptor: SegmentDescriptor::builder()
                    .byte_range(init_len..total_len)
                    .decode_time(Duration::ZERO)
                    .duration(duration)
                    .segment_index(0)
                    .variant_index(0)
                    .build(),
                init_range: 0..init_len,
                total_len,
            }
        }
    }

    impl ByteMap for SingleSegmentMap {
        fn init_segment_range(&self) -> Range<u64> {
            self.init_range.clone()
        }

        fn len(&self) -> Option<u64> {
            Some(self.total_len)
        }

        fn segment_after_byte(&self, byte_offset: u64) -> Option<SegmentDescriptor> {
            (byte_offset <= self.descriptor.byte_range.start).then(|| self.descriptor.clone())
        }

        fn segment_at_index(&self, segment_index: u32) -> Option<SegmentDescriptor> {
            (segment_index == 0).then(|| self.descriptor.clone())
        }

        fn segment_at_time(&self, time: Duration) -> Option<SegmentDescriptor> {
            (time < self.descriptor.duration).then(|| self.descriptor.clone())
        }

        fn segment_count(&self) -> Option<u32> {
            Some(1)
        }
    }

    fn decode_first_segment_left(
        bundle: &HlsBundle,
        label: &str,
        codec: AudioCodec,
        duration: Duration,
    ) -> (u32, Vec<f32>) {
        let init = bytes(bundle, &format!("/hls/init-{label}-a1.mp4"));
        let segment = bytes(bundle, &format!("/hls/segment-1-{label}-a1.m4s"));
        let map = SingleSegmentMap::new(init.len(), segment.len(), duration);
        let mut blob = init;
        blob.extend_from_slice(&segment);

        let media_info = MediaInfo::builder()
            .codec(codec)
            .container(ContainerFormat::Fmp4)
            .sample_rate(44_100)
            .channels(2)
            .build();
        let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
            .pools(pools())
            .byte_map(Arc::new(map))
            .build();
        let mut decoder =
            DecoderFactory::create_from_media_info(Cursor::new(blob), &media_info, config)
                .unwrap_or_else(|error| panic!("open tones variant `{label}`: {error}"));
        let mut samples = Vec::new();
        let mut channels = 2usize;
        let sample_rate = decoder.spec().sample_rate;
        loop {
            match decoder
                .next_chunk()
                .unwrap_or_else(|error| panic!("decode tones variant `{label}`: {error}"))
            {
                DecoderChunkOutcome::Chunk(chunk) => {
                    channels = usize::from(chunk.spec().channels);
                    samples.extend_from_slice((*chunk).as_ref());
                }
                DecoderChunkOutcome::Pending(_) => continue,
                DecoderChunkOutcome::Eof => break,
            }
        }
        (sample_rate.get(), deinterleave_left(&samples, channels))
    }

    #[kithara::test(native, flash(false))]
    fn generated_tones_variants_decode_with_distinct_signals() {
        const TONE_FREQS: [f64; 4] = [220.0, 330.0, 440.0, 550.0];
        let tones = tones_plain();
        let mut min_tone_peak = f64::INFINITY;
        let mut noise_max = 0.0_f64;

        for (index, label) in TONES_LABELS.iter().enumerate() {
            let codec = if *label == "slossless" {
                AudioCodec::Flac
            } else {
                AudioCodec::AacLc
            };
            let (sample_rate, left) =
                decode_first_segment_left(tones, label, codec, Duration::from_secs(6));
            let skip = 4_096;
            let len = usize::try_from(sample_rate).expect("sample rate fits usize");
            assert!(
                left.len() >= skip + len,
                "tones `{label}` decoded only {} samples",
                left.len()
            );
            let window = &left[skip..skip + len];
            let measured_rms = rms(window);
            let rms_band = if index == 0 {
                // 64 kbps AAC-LC lowpasses broadband white noise above ~11.6 kHz (~0.09 RMS).
                0.070..=0.155
            } else {
                0.095..=0.155
            };
            assert!(
                rms_band.contains(&measured_rms),
                "tones `{label}` decoded RMS {measured_rms:.4} outside expected band {rms_band:?}"
            );
            let bins: Vec<f64> = TONE_FREQS
                .iter()
                .map(|&hz| goertzel_magnitude(window, hz, sample_rate))
                .collect();
            if index == 0 {
                noise_max = bins.iter().copied().fold(0.0_f64, f64::max);
                assert!(
                    noise_max < 250.0,
                    "tones white-noise variant `{label}` unexpectedly concentrated at tone bins: {bins:?}"
                );
            } else {
                let target_idx = index - 1;
                let target_mag = bins[target_idx];
                min_tone_peak = min_tone_peak.min(target_mag);
                for (bin_idx, &other) in bins.iter().enumerate() {
                    if bin_idx != target_idx {
                        assert!(
                            target_mag > other * 5.0,
                            "tones `{label}` ({} Hz) failed Goertzel separation: {bins:?}",
                            TONE_FREQS[target_idx]
                        );
                    }
                }
            }
        }
        assert!(
            min_tone_peak > noise_max * 10.0,
            "noise bin {noise_max:.1} was not well below minimum tone peak {min_tone_peak:.1}"
        );
    }
}

#[cfg(feature = "remote")]
mod remote {
    use hls_m3u8::{MasterPlaylist, MediaPlaylist};
    use kithara_test_fixtures::{
        asset::AssetError,
        assets,
        hls::{HlsBundle, HlsBundleError, zvuk_112355726_drm, zvuk_112355726_plain},
        store,
    };
    use kithara_test_utils::kithara;

    use super::{
        RecordedTopology, assert_recorded_topology, bytes, decrypt_aes128, route, text,
        variant_info,
    };

    const REAL_TRACK_TOPOLOGY: RecordedTopology<'static> = RecordedTopology {
        bandwidths: &[64_769, 129_439, 257_468, 808_906],
        codecs: &["mp4a.40.29", "mp4a.40.2", "mp4a.40.2", "fLaC"],
        first_duration: Some((2.05, 0.15)),
        lossless_tolerance: None,
        middle_duration: 10.031,
        middle_tolerance: 0.05,
        segments: 23,
        tail_range: Some((5.3, 5.8)),
        target_duration_secs: 10,
    };

    fn variant_routes_by_bandwidth(bundle: &HlsBundle) -> Vec<(u64, String)> {
        let master_text = text(bundle, bundle.master_route());
        let master = MasterPlaylist::try_from(master_text.as_str()).expect("parse master");
        master
            .variant_streams
            .iter()
            .map(|stream| {
                let (uri, bandwidth, _) = variant_info(stream);
                (bandwidth, route(uri))
            })
            .collect()
    }

    fn assert_drm_decrypts_to_plain(drm: &HlsBundle, plain: &HlsBundle) {
        let key_count = drm
            .iter()
            .filter(|(bundle_route, _)| bundle_route.ends_with(".key"))
            .count();
        assert_eq!(key_count, 4, "DRM bundle must hold 4 variant keys");
        assert_eq!(
            plain
                .iter()
                .filter(|(bundle_route, _)| bundle_route.ends_with(".key"))
                .count(),
            0,
            "plain bundle must hold zero key resources"
        );

        let drm_variants = variant_routes_by_bandwidth(drm);
        let plain_variants = variant_routes_by_bandwidth(plain);
        assert_eq!(drm_variants.len(), plain_variants.len());

        for ((drm_bw, drm_route), (plain_bw, plain_route)) in
            drm_variants.iter().zip(&plain_variants)
        {
            assert_eq!(drm_bw, plain_bw);
            let drm_playlist = text(drm, drm_route)
                .parse::<MediaPlaylist>()
                .expect("parse drm playlist");
            let plain_playlist = text(plain, plain_route)
                .parse::<MediaPlaylist>()
                .expect("parse plain playlist");
            let drm_seg = drm_playlist
                .segments
                .values()
                .next()
                .expect("drm first segment");
            let plain_seg = plain_playlist
                .segments
                .values()
                .next()
                .expect("plain first segment");
            let key_meta = drm_seg
                .keys
                .iter()
                .filter_map(|key| key.as_ref())
                .next()
                .expect("drm segment has EXT-X-KEY");
            let key_bytes: [u8; 16] = bytes(drm, &route(key_meta.uri()))
                .try_into()
                .expect("16-byte AES key");
            let iv = key_meta.iv.to_slice().expect("explicit IV on 112355726_1");

            let drm_init_route = route(drm_seg.map.as_ref().expect("drm map").uri());
            let plain_init_route = route(plain_seg.map.as_ref().expect("plain map").uri());
            let drm_init = bytes(drm, &drm_init_route);
            let plain_init = bytes(plain, &plain_init_route);
            assert_ne!(drm_init, plain_init);
            assert_eq!(decrypt_aes128(key_bytes, iv, &drm_init), plain_init);
            assert!(
                plain_init.windows(4).any(|window| window == b"ftyp"),
                "decrypted init `{plain_init_route}` must contain ISO BMFF ftyp box"
            );

            let drm_media = bytes(drm, &route(drm_seg.uri()));
            let plain_media = bytes(plain, &route(plain_seg.uri()));
            assert_ne!(drm_media, plain_media);
            assert_eq!(decrypt_aes128(key_bytes, iv, &drm_media), plain_media);
        }
    }

    #[kithara::test(native, flash(false))]
    fn hydrated_zvuk_112355726_bundles_match_recorded_topology_and_decrypt_to_plain() {
        let all_creds_present = [
            "KITHARA_DRM_PROD_AUTH_TOKEN",
            "KITHARA_DRM_PROD_KEY",
            "KITHARA_DRM_PROD_SP_ZV_TOKEN",
        ]
        .iter()
        .all(|name| std::env::var(name).is_ok_and(|value| !value.is_empty()));
        let hydration_disabled = std::env::var_os("KITHARA_DISABLE_REMOTE_FIXTURES")
            .is_some_and(|value| !value.is_empty());

        match (zvuk_112355726_drm(), zvuk_112355726_plain()) {
            (Ok(drm), Ok(plain)) => {
                assert_recorded_topology(drm, true, &REAL_TRACK_TOPOLOGY);
                assert_recorded_topology(plain, false, &REAL_TRACK_TOPOLOGY);
                assert_drm_decrypts_to_plain(drm, plain);
            }
            (
                Err(HlsBundleError::Asset(AssetError::Unavailable {
                    reason: drm_reason, ..
                })),
                Err(HlsBundleError::Asset(AssetError::Unavailable {
                    reason: plain_reason,
                    ..
                })),
            ) if !all_creds_present || hydration_disabled => {
                for reason in [drm_reason, plain_reason] {
                    assert!(
                        reason.contains("KITHARA_DRM_PROD_")
                            || reason.contains("KITHARA_DISABLE_REMOTE_FIXTURES"),
                        "unexpected unavailable reason: {reason}"
                    );
                }
                let root = store::runtime_root().expect("fixture runtime root");
                for asset in [
                    assets::remote_hls_bundle_zvuk_112355726_1_drm(),
                    assets::remote_hls_bundle_zvuk_112355726_1_plain(),
                ] {
                    assert!(
                        !root.join(asset.entry().path).exists(),
                        "unavailable real-track bundle must not write a partial manifest at {}",
                        asset.entry().path
                    );
                }
            }
            (drm_res, plain_res) => panic!(
                "unexpected real-track bundle state (creds={all_creds_present}, disabled={hydration_disabled}): drm={}, plain={}",
                drm_res.map_or_else(ToString::to_string, |_| "Ok".to_owned()),
                plain_res.map_or_else(ToString::to_string, |_| "Ok".to_owned()),
            ),
        }
    }
}
