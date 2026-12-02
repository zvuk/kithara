#![cfg(feature = "hls")]

use std::{f64::consts::TAU, io, sync::OnceLock};

use kithara_encode::{EncodedTrack, EncoderFactory, PcmSource};
use kithara_stream::AudioCodec;
use kithara_test_macros as kithara;
use num_traits::cast;
use rayon::prelude::*;

use super::hls::{Variant, VariantSpec, boundaries_at, bundle, encode_pcm_track, mux_variant};
use crate::{
    context::BuildContext,
    fmp4::GaplessEncoding,
    signal::{Pcm, Wave, deinterleave_left, peak, rms},
};

mod consts {
    use super::{AudioCodec, SignalKind, ToneVariant, VariantSpec};

    pub(super) const CHANNELS: u16 = 2;
    pub(super) const ENCODERS: usize = 5;
    pub(super) const MAX_PEAK: f32 = 0.9;
    pub(super) const MILLIS_PER_SECOND: u64 = 1_000;
    pub(super) const RMS_TOLERANCE: f32 = 0.005;
    pub(super) const SAMPLE_RATE: u32 = 44_100;
    pub(super) const SEGMENT_MILLIS: u64 = 6_000;
    pub(super) const SEGMENTS: usize = 10;
    /// Amplitude `TARGET_RMS * sqrt(2) * i16::MAX` (~5792.4) yields 0.125 RMS.
    pub(super) const SINE_PEAK: i16 = 5_793;
    pub(super) const SQRT_3: f64 = 1.732_050_807_568_877_2;
    pub(super) const TARGET_DURATION: u8 = 6;
    pub(super) const TARGET_RMS: f32 = 0.125;
    pub(super) const TOTAL_MILLIS: u64 = 60_000;
    pub(super) const VARIANTS: [ToneVariant; 5] = [
        ToneVariant {
            signal: SignalKind::WhiteNoise,
            spec: VariantSpec {
                bandwidth: 66_000,
                bit_rate: 64_000,
                codec: AudioCodec::AacLc,
                codecs: "mp4a.40.2",
                label: "slq",
            },
        },
        ToneVariant {
            signal: SignalKind::Square { hz: 220.0 },
            spec: VariantSpec {
                bandwidth: 132_000,
                bit_rate: 128_000,
                codec: AudioCodec::AacLc,
                codecs: "mp4a.40.2",
                label: "smq",
            },
        },
        ToneVariant {
            signal: SignalKind::Triangle { hz: 330.0 },
            spec: VariantSpec {
                bandwidth: 230_000,
                bit_rate: 224_000,
                codec: AudioCodec::AacLc,
                codecs: "mp4a.40.2",
                label: "shq",
            },
        },
        ToneVariant {
            signal: SignalKind::Sawtooth { hz: 440.0 },
            spec: VariantSpec {
                bandwidth: 392_000,
                bit_rate: 384_000,
                codec: AudioCodec::AacLc,
                codecs: "mp4a.40.2",
                label: "suhq",
            },
        },
        ToneVariant {
            signal: SignalKind::SineDithered { hz: 550.0 },
            spec: VariantSpec {
                bandwidth: 988_000,
                bit_rate: 512_000,
                codec: AudioCodec::Flac,
                codecs: "fLaC",
                label: "slossless",
            },
        },
    ];
}

#[derive(Clone, Copy)]
enum SignalKind {
    Sawtooth { hz: f64 },
    SineDithered { hz: f64 },
    Square { hz: f64 },
    Triangle { hz: f64 },
    WhiteNoise,
}

#[derive(Clone, Copy)]
struct ToneVariant {
    signal: SignalKind,
    spec: VariantSpec,
}

fn splitmix64(mut state: u64) -> u64 {
    state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    state = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    state = (state ^ (state >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    state ^ (state >> 31)
}

fn uniform_01(seed: u64) -> f64 {
    let top = u32::try_from(splitmix64(seed) >> 32).expect("invariant: shifted u64 fits u32");
    f64::from(top) / f64::from(u32::MAX)
}

fn quantize_unit(unit: f64) -> i16 {
    let scaled = (unit * f64::from(i16::MAX))
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX));
    cast(scaled).unwrap_or(0)
}

fn phase_at(frame: usize, hz: f64, sample_rate: u32) -> f64 {
    let frame = f64::from(u32::try_from(frame).expect("invariant: frame fits u32"));
    (frame * hz / f64::from(sample_rate)).fract()
}

fn sample_signal(signal: SignalKind, frame: usize, sample_rate: u32) -> i16 {
    let scale = f64::from(consts::TARGET_RMS) * consts::SQRT_3;
    match signal {
        SignalKind::WhiteNoise => {
            let seed = u64::try_from(frame).expect("invariant: frame fits u64");
            let unit = 2.0 * uniform_01(seed) - 1.0;
            quantize_unit(unit * scale)
        }
        SignalKind::Square { hz } => {
            let phase = phase_at(frame, hz, sample_rate);
            let unit = if (TAU * phase).sin() >= 0.0 {
                1.0
            } else {
                -1.0
            };
            quantize_unit(unit * f64::from(consts::TARGET_RMS))
        }
        SignalKind::Triangle { hz } => {
            let phase = phase_at(frame, hz, sample_rate);
            let unit = 1.0 - 4.0 * (phase - 0.5).abs();
            quantize_unit(unit * scale)
        }
        SignalKind::Sawtooth { hz } => {
            let phase = phase_at(frame, hz, sample_rate);
            let unit = 2.0 * phase - 1.0;
            quantize_unit(unit * scale)
        }
        SignalKind::SineDithered { hz } => {
            let base = Wave::Sine {
                hz,
                peak: consts::SINE_PEAK,
            }
            .sample(frame, sample_rate);
            let frame_u64 = u64::try_from(frame).expect("invariant: frame fits u64");
            let dither_a = uniform_01(frame_u64.wrapping_add(1));
            let dither_b = uniform_01(frame_u64.wrapping_mul(0x9e37_79b9).wrapping_add(7));
            let dither = cast::<f64, i16>((dither_a - dither_b).round()).unwrap_or(0);
            base.saturating_add(dither)
        }
    }
}

fn render_pcm(signal: SignalKind, total_frames: usize) -> Pcm {
    Pcm::from_fn(
        consts::SAMPLE_RATE,
        consts::CHANNELS,
        total_frames,
        |frame| sample_signal(signal, frame, consts::SAMPLE_RATE),
    )
}

fn assert_pcm_levels(label: &str, pcm: &Pcm) {
    let channels = usize::from(pcm.channels());
    let chunk_frames =
        usize::try_from(pcm.sample_rate()).expect("invariant: sample rate fits usize");
    let chunk_bytes = chunk_frames * channels * size_of::<i16>();
    let mut raw = vec![0_u8; chunk_bytes];
    let mut offset = 0usize;
    let total = pcm
        .total_byte_len()
        .expect("invariant: rendered PCM reports byte length");

    while offset < total {
        let read = pcm.read_pcm_at(offset, &mut raw);
        if read == 0 {
            break;
        }
        let samples: Vec<f32> = raw[..read]
            .as_chunks::<{ size_of::<i16>() }>()
            .0
            .iter()
            .map(|&pair| f32::from(i16::from_le_bytes(pair)) / f32::from(i16::MAX))
            .collect();
        let left = deinterleave_left(&samples, channels);
        let measured_rms = rms(&left);
        let measured_peak = peak(&left);
        assert!(
            (measured_rms - consts::TARGET_RMS).abs() <= consts::RMS_TOLERANCE,
            "tones variant `{label}` RMS {measured_rms:.4} drifted from target {:.4}",
            consts::TARGET_RMS
        );
        assert!(
            measured_peak < consts::MAX_PEAK,
            "tones variant `{label}` peak {measured_peak:.4} exceeded {:.4}",
            consts::MAX_PEAK
        );
        offset += read;
    }
}

fn encode_variant(variant: ToneVariant) -> (VariantSpec, EncodedTrack) {
    let frame_samples = EncoderFactory::frame_samples(variant.spec.codec).unwrap_or_else(|error| {
        panic!(
            "kithara-test-fixtures: {:?} frame size failed: {error}",
            variant.spec.codec
        )
    });
    let sample_rate =
        usize::try_from(consts::SAMPLE_RATE).expect("invariant: sample rate fits usize");
    let segment_frames = sample_rate
        * usize::try_from(consts::SEGMENT_MILLIS).expect("invariant: duration fits usize")
        / usize::try_from(consts::MILLIS_PER_SECOND).expect("invariant: scale fits usize");
    let packets_per_segment = segment_frames.div_ceil(frame_samples);
    let encoded_frames = sample_rate
        * usize::try_from(consts::TOTAL_MILLIS).expect("invariant: total duration fits usize")
        / usize::try_from(consts::MILLIS_PER_SECOND).expect("invariant: scale fits usize");
    let total_frames = if variant.spec.codec == AudioCodec::AacLc {
        encoded_frames
            .checked_sub(frame_samples)
            .expect("invariant: AAC fixture includes native priming")
    } else {
        encoded_frames
    };
    let pcm = render_pcm(variant.signal, total_frames);
    assert_pcm_levels(variant.spec.label, &pcm);
    let track = encode_pcm_track(variant.spec, &pcm, packets_per_segment);
    (variant.spec, track)
}

fn build_variants() -> io::Result<Vec<Variant>> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(consts::ENCODERS)
        .build()
        .map_err(|source| io::Error::other(format!("tones encoder thread pool: {source}")))?;
    let encoded: Vec<_> = pool.install(|| {
        consts::VARIANTS
            .par_iter()
            .copied()
            .map(encode_variant)
            .collect()
    });
    Ok(encoded
        .iter()
        .map(|(spec, track)| {
            let boundaries = boundaries_at(
                track,
                (1..=consts::SEGMENTS).map(|index| {
                    u64::try_from(index).expect("invariant: segment index fits u64")
                        * consts::SEGMENT_MILLIS
                }),
            );
            mux_variant(*spec, track, &boundaries, GaplessEncoding::None, "tones")
        })
        .collect())
}

fn variants() -> io::Result<&'static [Variant]> {
    static PACKAGED: OnceLock<Vec<Variant>> = OnceLock::new();
    if let Some(variants) = PACKAGED.get() {
        return Ok(variants.as_slice());
    }
    let built = build_variants()?;
    Ok(PACKAGED.get_or_init(|| built).as_slice())
}

fn tones_format() -> Vec<u8> {
    let mut format = b"tones-hls-v1".to_vec();
    format.extend_from_slice(&ffmpeg_next::codec::version().to_le_bytes());
    format
}

fn build_tones_bundle(context: &BuildContext<'_>) -> io::Result<Vec<u8>> {
    bundle(context, false, variants()?, consts::TARGET_DURATION)
}

#[kithara::asset(
    ext = "toml",
    content_type = "application/x-kithara-hls-bundle",
    format = tones_format,
    context
)]
#[case::plain()]
fn tones_hls(context: &BuildContext<'_>) -> Vec<u8> {
    build_tones_bundle(context)
        .unwrap_or_else(|error| panic!("kithara-test-fixtures: tones HLS bundle failed: {error}"))
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::registry::AssetDef;

    #[kithara::test(native, flash(false))]
    fn tones_hls_requires_no_network_or_credentials() {
        let def = inventory::iter::<AssetDef>
            .into_iter()
            .find(|def| def.func == "tones_hls")
            .expect("tones_hls asset is registered");
        assert!(
            !def.optional,
            "tones_hls must be synthesized deterministically"
        );
        assert!(def.env.is_empty(), "tones_hls must declare no credentials");

        let bandwidths: Vec<u64> = consts::VARIANTS
            .iter()
            .map(|variant| variant.spec.bandwidth)
            .collect();
        assert!(
            bandwidths.windows(2).all(|pair| pair[0] < pair[1]),
            "tones bandwidth ladder must strictly increase: {bandwidths:?}"
        );
    }

    #[kithara::test(native, flash(false))]
    fn tones_signals_meet_build_time_level_targets() {
        let frames = usize::try_from(consts::SAMPLE_RATE).expect("sample rate fits usize");
        for variant in consts::VARIANTS {
            let pcm = render_pcm(variant.signal, frames);
            assert_pcm_levels(variant.spec.label, &pcm);
        }
    }

    #[kithara::test(native, flash(false), timeout(Long))]
    fn tones_hls_materializes_into_empty_store_without_network() {
        let temp = tempfile::tempdir().expect("empty temporary store");
        let manifest_bytes = build_tones_bundle(&BuildContext::new(temp.path(), "tones_cold"))
            .expect("offline tones materialization");
        let manifest: crate::hls_manifest::Manifest =
            toml::from_str(std::str::from_utf8(&manifest_bytes).expect("utf8"))
                .expect("parse cold tones manifest");

        assert_eq!(manifest.master, "/hls/master.m3u8");
        // 1 master + 5 variants * (1 playlist + 1 init + 10 segments)
        assert_eq!(manifest.resources.len(), 61);
        assert!(
            manifest
                .resources
                .iter()
                .all(|resource| !resource.route.ends_with(".key")),
            "cold plain tones must emit no .key resources"
        );
        for resource in &manifest.resources {
            let path = temp.path().join(&resource.file);
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|error| panic!("read cold asset {}: {error}", path.display()));
            assert!(!bytes.is_empty(), "cold asset {} is empty", resource.route);
        }
    }
}
