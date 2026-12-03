#![cfg(feature = "hls")]

use std::{borrow::Cow, io, sync::OnceLock};

use aes::Aes128;
use cbc::{
    Encryptor,
    cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7},
};
use kithara_encode::{EncodedTrack, EncoderFactory, PackagedEncodeRequest};
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
use kithara_test_macros as kithara;
use rayon::prelude::*;

use crate::{
    context::BuildContext,
    defs::packaged::pools,
    fmp4::{Fmp4Package, GaplessEncoding, mux_audio_track_at},
    hls_manifest::{Manifest, Resource},
    signal::{Pcm, Wave},
};

mod consts {
    use super::{AudioCodec, VariantSpec};

    pub(super) const CHANNELS: u16 = 2;
    pub(super) const ENCODERS: usize = 4;
    pub(super) const GAPLESS_BOUNDARY_MILLIS: [u64; 9] = [
        4_000, 8_000, 18_000, 28_000, 38_000, 48_000, 58_000, 68_000, 71_250,
    ];
    pub(super) const GAPLESS_TARGET_DURATION: u8 = 10;
    pub(super) const IV: [u8; 16] = [0; 16];
    pub(super) const KEY: [u8; 16] = *b"0123456789abcdef";
    pub(super) const MILLIS_PER_SECOND: u64 = 1_000;
    pub(super) const RSS_SEGMENTS: usize = 25;
    pub(super) const RSS_SEGMENT_MILLIS: u64 = 4_000;
    pub(super) const RSS_TARGET_DURATION: u8 = 4;
    pub(super) const SAMPLE_RATE: u32 = 44_100;
    pub(super) const SEGMENTS: usize = 37;
    pub(super) const SEGMENT_MILLIS: u64 = 6_000;
    pub(super) const TARGET_DURATION: u8 = 6;
    pub(super) const TOTAL_MILLIS: u64 = 220_200;
    pub(super) const VARIANTS: [VariantSpec; 4] = [
        VariantSpec {
            bandwidth: 66_005,
            bit_rate: 64_000,
            codec: AudioCodec::AacLc,
            codecs: "mp4a.40.2",
            label: "slq",
        },
        VariantSpec {
            bandwidth: 134_107,
            bit_rate: 128_000,
            codec: AudioCodec::AacLc,
            codecs: "mp4a.40.2",
            label: "smq",
        },
        VariantSpec {
            bandwidth: 269_930,
            bit_rate: 256_000,
            codec: AudioCodec::AacLc,
            codecs: "mp4a.40.2",
            label: "shq",
        },
        VariantSpec {
            bandwidth: 988_758,
            bit_rate: 512_000,
            codec: AudioCodec::Flac,
            codecs: "fLaC",
            label: "slossless",
        },
    ];
}

#[derive(Clone, Copy)]
pub(super) struct VariantSpec {
    pub(super) codecs: &'static str,
    pub(super) label: &'static str,
    pub(super) codec: AudioCodec,
    pub(super) bandwidth: u64,
    pub(super) bit_rate: u64,
}

pub(super) struct Variant {
    pub(super) package: Fmp4Package,
    pub(super) spec: VariantSpec,
}

struct EncodedVariant {
    track: EncodedTrack,
    spec: VariantSpec,
}

pub(super) fn encode_pcm_track(
    spec: VariantSpec,
    pcm: &Pcm,
    packets_per_segment: usize,
) -> EncodedTrack {
    let media_info = MediaInfo::builder()
        .codec(spec.codec)
        .container(ContainerFormat::Fmp4)
        .sample_rate(pcm.sample_rate())
        .channels(pcm.channels())
        .build();
    let pools = pools();
    EncoderFactory::encode_packaged(
        &pools,
        &PackagedEncodeRequest::builder()
            .pcm(pcm)
            .media_info(media_info)
            .timescale(pcm.sample_rate())
            .bit_rate(spec.bit_rate)
            .packets_per_segment(packets_per_segment)
            .encoder_delay(0)
            .trailing_delay(0)
            .build(),
    )
    .unwrap_or_else(|error| {
        panic!(
            "kithara-test-fixtures: {:?} HLS encode failed: {error}",
            spec.codec
        )
    })
}

fn encode_track(
    spec: VariantSpec,
    total_frames: usize,
    packets_per_segment: usize,
) -> EncodedTrack {
    let pcm = Pcm::new(
        consts::SAMPLE_RATE,
        consts::CHANNELS,
        total_frames,
        Wave::Sawtooth,
    );
    encode_pcm_track(spec, &pcm, packets_per_segment)
}

/// `FFmpeg` emits one native AAC priming access unit before the source frames, which the total frame
/// count must subtract.
fn encode(spec: VariantSpec) -> EncodedVariant {
    let frame_samples = EncoderFactory::frame_samples(spec.codec).unwrap_or_else(|error| {
        panic!(
            "kithara-test-fixtures: {:?} frame size failed: {error}",
            spec.codec
        )
    });
    let segment_frames = usize::try_from(consts::SAMPLE_RATE)
        .expect("invariant: sample rate fits usize")
        * usize::try_from(consts::SEGMENT_MILLIS).expect("invariant: duration fits usize")
        / usize::try_from(consts::MILLIS_PER_SECOND)
            .expect("invariant: millisecond scale fits usize");
    let packets_per_segment = segment_frames.div_ceil(frame_samples);
    let encoded_frames = usize::try_from(consts::SAMPLE_RATE)
        .expect("invariant: sample rate fits usize")
        * usize::try_from(consts::TOTAL_MILLIS).expect("invariant: duration fits usize")
        / usize::try_from(consts::MILLIS_PER_SECOND)
            .expect("invariant: millisecond scale fits usize");
    let total_frames = if spec.codec == AudioCodec::AacLc {
        encoded_frames
            .checked_sub(frame_samples)
            .expect("invariant: AAC fixture includes native priming")
    } else {
        encoded_frames
    };
    let track = encode_track(spec, total_frames, packets_per_segment);
    EncodedVariant { track, spec }
}

fn encoded_variants() -> &'static [EncodedVariant] {
    static ENCODED: OnceLock<Vec<EncodedVariant>> = OnceLock::new();
    ENCODED.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(consts::ENCODERS)
            .build()
            .expect("invariant: fixture encoder pool builds")
            .install(|| consts::VARIANTS.par_iter().copied().map(encode).collect())
    })
}

pub(super) fn boundaries_at(
    track: &EncodedTrack,
    target_millis: impl IntoIterator<Item = u64>,
) -> Vec<usize> {
    let mut boundaries = Vec::new();
    let mut targets = target_millis.into_iter();
    let mut target = targets.next();
    let mut duration = 0u64;

    for (index, unit) in track.access_units.iter().enumerate() {
        let next_duration = duration.saturating_add(u64::from(unit.duration));
        while let Some(millis) = target {
            let target_duration = millis * u64::from(track.timescale) / consts::MILLIS_PER_SECOND;
            if next_duration < target_duration {
                break;
            }
            let before = index;
            let after = index + 1;
            let boundary = if before > boundaries.last().copied().unwrap_or(0)
                && target_duration - duration <= next_duration - target_duration
            {
                before
            } else {
                after
            };
            boundaries.push(boundary);
            target = targets.next();
        }
        duration = next_duration;
    }
    assert!(
        target.is_none(),
        "invariant: gapless HLS reaches every boundary"
    );
    boundaries
}

fn long_boundaries(track: &EncodedTrack) -> Vec<usize> {
    boundaries_at(
        track,
        (1..consts::SEGMENTS)
            .map(|index| {
                u64::try_from(index).expect("invariant: segment index fits u64")
                    * consts::SEGMENT_MILLIS
            })
            .chain(std::iter::once(consts::TOTAL_MILLIS)),
    )
}

fn gapless_boundaries(track: &EncodedTrack) -> Vec<usize> {
    boundaries_at(track, consts::GAPLESS_BOUNDARY_MILLIS)
}

fn rss_boundaries(track: &EncodedTrack) -> Vec<usize> {
    boundaries_at(
        track,
        (1..=consts::RSS_SEGMENTS).map(|index| {
            u64::try_from(index).expect("invariant: RSS segment index fits u64")
                * consts::RSS_SEGMENT_MILLIS
        }),
    )
}

pub(super) fn mux_variant(
    spec: VariantSpec,
    track: &EncodedTrack,
    boundaries: &[usize],
    encoding: GaplessEncoding,
    label: &str,
) -> Variant {
    let package = mux_audio_track_at(track, encoding, boundaries).unwrap_or_else(|error| {
        panic!(
            "kithara-test-fixtures: {:?} {label} HLS mux failed: {error}",
            spec.codec
        )
    });
    Variant { package, spec }
}

fn package_variants(
    boundaries_for: impl Fn(&EncodedTrack) -> Vec<usize>,
    encoding: GaplessEncoding,
    label: &str,
) -> Vec<Variant> {
    encoded_variants()
        .iter()
        .map(|variant| {
            let boundaries = boundaries_for(&variant.track);
            mux_variant(variant.spec, &variant.track, &boundaries, encoding, label)
        })
        .collect()
}

fn variants() -> &'static [Variant] {
    static PACKAGED: OnceLock<Vec<Variant>> = OnceLock::new();
    PACKAGED.get_or_init(|| package_variants(long_boundaries, GaplessEncoding::None, "long"))
}

fn gapless_variants() -> &'static [Variant] {
    static PACKAGED: OnceLock<Vec<Variant>> = OnceLock::new();
    PACKAGED.get_or_init(|| package_variants(gapless_boundaries, GaplessEncoding::Both, "gapless"))
}

fn rss_variants() -> &'static [Variant] {
    static PACKAGED: OnceLock<Vec<Variant>> = OnceLock::new();
    PACKAGED.get_or_init(|| package_variants(rss_boundaries, GaplessEncoding::None, "RSS"))
}

fn encrypt(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len() + 16);
    output.extend_from_slice(bytes);
    output.resize(bytes.len() + 16, 0);
    Encryptor::<Aes128>::new((&consts::KEY).into(), (&consts::IV).into())
        .encrypt_padded::<Pkcs7>(&mut output, bytes.len())
        .expect("invariant: one padding block is reserved")
        .to_vec()
}

fn body(bytes: &[u8], encrypted: bool) -> Cow<'_, [u8]> {
    if encrypted {
        Cow::Owned(encrypt(bytes))
    } else {
        Cow::Borrowed(bytes)
    }
}

fn add(
    context: &BuildContext<'_>,
    resources: &mut Vec<Resource>,
    name: &str,
    content_type: &str,
    bytes: &[u8],
) -> io::Result<()> {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .ok_or_else(|| io::Error::other(format!("HLS resource `{name}` has no extension")))?;
    resources.push(Resource {
        content_type: content_type.to_owned(),
        file: context.store(name, ext, bytes)?,
        route: format!("/hls/{name}"),
    });
    Ok(())
}

fn media_playlist(variant: &Variant, encrypted: bool, target_duration: u8) -> String {
    let label = variant.spec.label;
    let mut playlist = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:{}\n#EXT-X-ALLOW-CACHE:YES\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-VERSION:6\n#EXT-X-MEDIA-SEQUENCE:1\n",
        target_duration
    );
    if encrypted {
        playlist.push_str(&format!(
            "#EXT-X-KEY:METHOD=AES-128,URI=\"{label}.key\",IV=0x{}\n",
            hex::encode_upper(consts::IV)
        ));
    }
    playlist.push_str(&format!("#EXT-X-MAP:URI=\"init-{label}-a1.mp4\"\n"));
    for (index, duration) in variant.package.segment_durations_secs.iter().enumerate() {
        playlist.push_str(&format!(
            "#EXTINF:{duration:.3},\nsegment-{}-{label}-a1.m4s\n",
            index + 1
        ));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    playlist
}

fn master_playlist(variants: &[Variant]) -> String {
    let mut master = String::from("#EXTM3U\n");
    for variant in variants {
        let spec = variant.spec;
        master.push_str(&format!(
            "#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH={},CODECS=\"{}\",AVERAGE-BANDWIDTH={}\n\
             index-{}-a1.m3u8\n",
            spec.bandwidth, spec.codecs, spec.bandwidth, spec.label
        ));
    }
    master
}

pub(super) fn bundle(
    context: &BuildContext<'_>,
    encrypted: bool,
    variants: &[Variant],
    target_duration: u8,
) -> io::Result<Vec<u8>> {
    let mut resources = Vec::new();
    for variant in variants {
        let label = variant.spec.label;
        if encrypted {
            add(
                context,
                &mut resources,
                &format!("{label}.key"),
                "application/octet-stream",
                &consts::KEY,
            )?;
        }
        add(
            context,
            &mut resources,
            &format!("init-{label}-a1.mp4"),
            "audio/mp4",
            &body(&variant.package.init_segment, encrypted),
        )?;
        for (index, segment) in variant.package.media_segments.iter().enumerate() {
            add(
                context,
                &mut resources,
                &format!("segment-{}-{label}-a1.m4s", index + 1),
                "audio/mp4",
                &body(segment, encrypted),
            )?;
        }
        add(
            context,
            &mut resources,
            &format!("index-{label}-a1.m3u8"),
            "application/vnd.apple.mpegurl",
            media_playlist(variant, encrypted, target_duration).as_bytes(),
        )?;
    }
    add(
        context,
        &mut resources,
        "master.m3u8",
        "application/vnd.apple.mpegurl",
        master_playlist(variants).as_bytes(),
    )?;
    resources.sort_by(|left, right| left.route.cmp(&right.route));
    toml::to_string(&Manifest {
        resources,
        master: "/hls/master.m3u8".to_owned(),
    })
    .map(String::into_bytes)
    .map_err(io::Error::other)
}

fn long_format() -> Vec<u8> {
    ffmpeg_next::codec::version().to_le_bytes().to_vec()
}

#[kithara::asset(
    ext = "toml",
    content_type = "application/x-kithara-hls-bundle",
    format = long_format,
    context
)]
#[case::plain(false)]
#[case::aes128(true)]
fn long_hls(context: &BuildContext<'_>, encrypted: bool) -> Vec<u8> {
    bundle(context, encrypted, variants(), consts::TARGET_DURATION)
        .unwrap_or_else(|error| panic!("kithara-test-fixtures: long HLS bundle failed: {error}"))
}

fn gapless_sample(
    sample_rate: u32,
    timescale: u32,
    encoder_delay: u32,
    trailing_delay: u32,
) -> EncodedTrack {
    let duration = 1_024 * timescale / sample_rate;
    EncodedTrack {
        media_info: MediaInfo::builder()
            .codec(AudioCodec::AacLc)
            .container(ContainerFormat::Fmp4)
            .sample_rate(sample_rate)
            .channels(2)
            .build(),
        access_units: (0..8_u64)
            .map(|index| kithara_encode::EncodedAccessUnit {
                bytes: vec![0],
                is_sync: true,
                duration,
                dts: index * u64::from(duration),
                pts: index * u64::from(duration),
            })
            .collect(),
        codec_config: Vec::new(),
        encoder_delay,
        codec_delay: 1_024,
        timescale,
        trailing_delay,
        bit_rate: 128_000,
        packets_per_segment: 8,
    }
}

fn gapless_format() -> Vec<u8> {
    let mut format = Vec::new();
    for (rate, timescale, leading, trailing) in
        [(44_100, 44_100, 0, 0), (48_000, 24_000, 2_112, 960)]
    {
        let track = gapless_sample(rate, timescale, leading, trailing);
        format.extend_from_slice(
            &mux_audio_track_at(&track, GaplessEncoding::Both, &[8])
                .expect("representable gapless format sample")
                .init_segment,
        );
    }
    format
}

#[kithara::asset(
    ext = "toml",
    content_type = "application/x-kithara-hls-bundle",
    format = gapless_format,
    context
)]
#[case::plain(false)]
#[case::aes128(true)]
fn gapless_hls(context: &BuildContext<'_>, encrypted: bool) -> Vec<u8> {
    bundle(
        context,
        encrypted,
        gapless_variants(),
        consts::GAPLESS_TARGET_DURATION,
    )
    .unwrap_or_else(|error| panic!("kithara-test-fixtures: gapless HLS bundle failed: {error}"))
}

#[kithara::asset(
    ext = "toml",
    content_type = "application/x-kithara-hls-bundle",
    context
)]
#[case::plain(false)]
fn rss_hls(context: &BuildContext<'_>, encrypted: bool) -> Vec<u8> {
    bundle(
        context,
        encrypted,
        rss_variants(),
        consts::RSS_TARGET_DURATION,
    )
    .unwrap_or_else(|error| panic!("kithara-test-fixtures: RSS HLS bundle failed: {error}"))
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::{temp_dir, tracing};

    use super::*;
    use crate::{registry::AssetDef, store};

    #[kithara::test(native)]
    fn long_hls_keys_follow_encoder_version() {
        let version = ffmpeg_next::codec::version();
        let format = version.to_le_bytes();
        let other = (version ^ 1).to_le_bytes();
        let mut cases = 0;
        for def in inventory::iter::<AssetDef>
            .into_iter()
            .filter(|def| def.func == "long_hls")
        {
            let actual = def.format.expect("long HLS producer identity")();
            assert_eq!(actual, format);
            let key = store::formatted_asset_id(def.func, def.case, &actual);
            assert_ne!(
                key,
                store::formatted_asset_id(def.func, def.case, &other),
                "a different encoder must not reuse the media"
            );
            let legacy = store::asset_id(def.func, def.case);
            assert_ne!(key, legacy);
            let private = temp_dir();
            store::write_entry(private.path(), &legacy, "toml", b"old manifest")
                .expect("old parent");
            let previous = BuildContext::new(private.path(), &legacy)
                .store("segment.m4s", "m4s", b"old media")
                .expect("old side file");
            let current = BuildContext::new(private.path(), &key)
                .store("segment.m4s", "m4s", b"current media")
                .expect("new side file");
            assert_ne!(previous, current);
            assert_eq!(
                store::read_entry(private.path(), &legacy, "toml").expect("old parent retained"),
                b"old manifest"
            );
            cases += 1;
        }
        assert_eq!(cases, 2, "both plain and AES-128 use the producer identity");
    }

    #[kithara::test(native)]
    fn gapless_format_keys_follow_actual_wire() {
        let format = gapless_format();
        let mut controls = Vec::new();
        for rate in [44_100, 48_000] {
            let track = gapless_sample(rate, rate, 2_112, 960);
            for encoding in [
                GaplessEncoding::None,
                GaplessEncoding::Edts,
                GaplessEncoding::ItunSmpb,
                GaplessEncoding::Both,
            ] {
                controls.extend(Vec::<u8>::from(
                    mux_audio_track_at(&track, encoding, &[8]).expect("unchanged clock domain"),
                ));
            }
        }
        let control_key = store::formatted_asset_id("unchanged_mux", "equal_clocks", &controls);
        assert_eq!(control_key, "1b741cc8a23d0d4dd45952f455f1f65c");
        for def in inventory::iter::<AssetDef>
            .into_iter()
            .filter(|def| def.func == "gapless_hls")
        {
            assert_eq!(def.format.expect("gapless wire callback")(), format);
            let key = store::formatted_asset_id(def.func, def.case, &format);
            let old_wire = match def.case {
                "plain" => "cc0ff3ad7ed51c840d5cf9ddd921d15a",
                "aes128" => "ce58984b8e636490ccb71a00159f8bd6",
                other => panic!("unrecorded gapless case {other}"),
            };
            assert_ne!(
                key, old_wire,
                "actual serialized format must drive identity"
            );
            let private = tempfile::tempdir().expect("private fixture store");
            let legacy = store::asset_id(def.func, def.case);
            for previous in [legacy.as_str(), old_wire] {
                store::write_entry(private.path(), previous, "toml", b"old manifest")
                    .expect("old parent");
                BuildContext::new(private.path(), previous)
                    .store("init.mp4", "mp4", b"old init")
                    .expect("old side file");
            }
            let child = store::asset_id(&key, "init.mp4");
            assert!(!store::has_entry(private.path(), &key, "toml"));
            assert!(!store::has_entry(private.path(), &child, "mp4"));
            let context = BuildContext::new(private.path(), &key);
            let init = context
                .store("init.mp4", "mp4", &format)
                .expect("new side file");
            assert_eq!(init, format!("{child}.mp4"));
            let playlist = context
                .store("index.m3u8", "m3u8", b"#EXTM3U\n#EXT-X-ENDLIST\n")
                .expect("new playlist");
            let manifest = Manifest {
                master: "/hls/index.m3u8".to_owned(),
                resources: vec![
                    Resource {
                        route: "/hls/init.mp4".to_owned(),
                        file: init.clone(),
                        content_type: "audio/mp4".to_owned(),
                    },
                    Resource {
                        route: "/hls/index.m3u8".to_owned(),
                        file: playlist,
                        content_type: "application/vnd.apple.mpegurl".to_owned(),
                    },
                ],
            };
            let bytes = toml::to_string(&manifest).expect("new manifest");
            store::write_entry(private.path(), &key, "toml", bytes.as_bytes()).expect("new parent");
            let loaded: Manifest = toml::from_str(
                std::str::from_utf8(
                    &store::read_entry(private.path(), &key, "toml").expect("new parent body"),
                )
                .expect("manifest UTF8"),
            )
            .expect("manifest references");
            assert_eq!(loaded.resources[0].file, init);
            for previous in [legacy.as_str(), old_wire] {
                assert_eq!(
                    store::read_entry(private.path(), previous, "toml")
                        .expect("old parent retained"),
                    b"old manifest"
                );
            }
            tracing::warn!(
                case = def.case,
                key,
                control_key,
                bytes = format.len(),
                "MP4 wire identity sample"
            );
        }
        assert_eq!(
            format.windows(4).filter(|bytes| *bytes == b"elst").count(),
            2
        );
        assert_eq!(
            store::asset_id("library_flac", "c343"),
            "7bcf6835cac64b2d2c10afda93030067"
        );
        assert_eq!(store::CACHE_VERSION.trim(), "v1");
    }
}
