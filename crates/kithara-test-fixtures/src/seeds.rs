//! Immutable encoded-media seeds for bounded input fuzzing.
//!
//! Every seed is a committed file under `seeds/encoded-media`, embedded here so
//! bytes cannot drift from the record naming them. Valid-seed frame bounds and
//! PCM digests come from an offline decode outside the product decoder.

use std::path::{Path, PathBuf};

use kithara_stream::ContainerFormat;

/// License covering every committed encoded-media seed.
const SEED_LICENSE: &str = "MIT OR Apache-2.0";

/// How the committed WAV seeds were produced.
const SEED_WAV_ORIGIN: &str = "44.1 kHz mono PCM16 from the fixed integer formula \
((frame * 31) % 997) - 498, wrapped in a hand-written RIFF/WAVE header";

/// How the committed compressed seeds were produced.
const SEED_ENCODED_ORIGIN: &str = "the same project-owned PCM, encoded offline with \
FFmpeg 9.0.2 and committed verbatim";

/// Why a seed exists.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedKind {
    Valid,
    Truncated,
    Mutated,
}

/// Independent decode truth for a legal seed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedTruth {
    pub sample_rate: u32,
    pub channels: u16,
    pub min_frames: u64,
    pub max_frames: u64,
    pub pcm_sha256: Option<&'static str>,
}

/// Expected decoder outcome for a seed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Decodes(DecodedTruth),
    Rejected,
    Terminal,
}

/// One immutable seed.
#[non_exhaustive]
#[derive(Debug)]
pub struct Seed {
    pub file: &'static str,
    pub format: ContainerFormat,
    pub kind: SeedKind,
    pub origin: &'static str,
    pub license: &'static str,
    pub sha256: &'static str,
    pub admission: Admission,
    pub bytes: &'static [u8],
}

/// Directory holding the committed seed files.
#[must_use]
pub fn directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds/encoded-media")
}

macro_rules! seed {
    (valid $file:expr, $fmt:expr, $origin:expr, $sha:expr, $min:expr, $max:expr, $pcm:expr) => {
        Seed {
            file: $file,
            format: $fmt,
            kind: SeedKind::Valid,
            origin: $origin,
            license: SEED_LICENSE,
            sha256: $sha,
            admission: Admission::Decodes(DecodedTruth {
                sample_rate: 44_100,
                channels: 1,
                min_frames: $min,
                max_frames: $max,
                pcm_sha256: $pcm,
            }),
            bytes: include_bytes!(concat!("../seeds/encoded-media/", $file)),
        }
    };
    (broken $file:expr, $fmt:expr, $kind:expr, $origin:expr, $sha:expr) => {
        Seed {
            file: $file,
            format: $fmt,
            kind: $kind,
            origin: $origin,
            license: SEED_LICENSE,
            sha256: $sha,
            admission: Admission::Terminal,
            bytes: include_bytes!(concat!("../seeds/encoded-media/", $file)),
        }
    };
}

/// Every committed seed.
pub const SEEDS: &[Seed] = &[
    seed!(valid "wav_pcm16_valid.wav", ContainerFormat::Wav, SEED_WAV_ORIGIN, "b008bb50421854eac909b5c02790d95a504544f8cec3d269ffc31a422af9a3f4", 2_048, 2_048, Some("fbe64330086f85dfe7f6eca84a625919e25d57ebdc1e9b81e407df992247c32a")),
    seed!(broken "wav_truncated_data.wav", ContainerFormat::Wav, SeedKind::Truncated, "wav_pcm16_valid.wav cut after half of its data chunk, declared size unchanged", "99bc5eaab48120914f3fd83531f2fa27787ffc4addc24e23cda222fa65270494"),
    seed!(broken "wav_enormous_data_size.wav", ContainerFormat::Wav, SeedKind::Mutated, "wav_pcm16_valid.wav with its data chunk size rewritten to 0xffff_fff0", "ca079d144e6761abe78472f7b1b4716c8ec33408801bd969f491aa94ad477964"),
    seed!(broken "wav_zero_channels_fmt.wav", ContainerFormat::Wav, SeedKind::Mutated, "wav_pcm16_valid.wav with its fmt chunk channel count rewritten to zero", "9ac92a49fe4b16cfe8c8bc94cfabfae1a294e64ae0a36ff46b464fea1d6413a5"),
    seed!(valid "adts_aac_valid.aac", ContainerFormat::Adts, SEED_ENCODED_ORIGIN, "9d1b8b1b1a1ee657f3c487a9ebbb6a048a01128975b7d6e0819ebd62ef53e0e8", 1_024, 4_096, None),
    seed!(broken "adts_truncated_frame.aac", ContainerFormat::Adts, SeedKind::Truncated, "adts_aac_valid.aac cut inside its second frame", "491fd9da59a69c98e33ed63b778c56e7e5dbc7dd2a2548060d361c0f1ba258c9"),
    seed!(broken "adts_enormous_frame_length.aac", ContainerFormat::Adts, SeedKind::Mutated, "adts_aac_valid.aac with the first frame header length rewritten to 8191", "f97f45c9beee152621955b7d249fbe9eb64e158e9890aac2a394ad76b9a12670"),
    seed!(valid "mpa_mp3_valid.mp3", ContainerFormat::MpegAudio, SEED_ENCODED_ORIGIN, "c041ca0862b10d74d008cdf59d23cc2f585732939c9d273b68d8581595e18a47", 1_024, 4_096, None),
    seed!(broken "mpa_truncated_frame.mp3", ContainerFormat::MpegAudio, SeedKind::Truncated, "mpa_mp3_valid.mp3 cut inside a frame", "c6f00658daf8d9b413a2305a5b2a30cf8e37e50c363af0ac8a39b6d96feba6d7"),
    seed!(broken "mpa_corrupt_frame_header.mp3", ContainerFormat::MpegAudio, SeedKind::Mutated, "mpa_mp3_valid.mp3 with the first frame header bitrate index set to the reserved 0b1111", "fe21b1323782c371e3aba8e352035c4a4561eb0c49372f66a0d945f7b3639e67"),
    seed!(valid "flac_valid.flac", ContainerFormat::Flac, SEED_ENCODED_ORIGIN, "e22cb8c8ed80b6e61e2772400fce9523022606e475df170f91aeeca4676060e9", 2_048, 2_048, Some("fbe64330086f85dfe7f6eca84a625919e25d57ebdc1e9b81e407df992247c32a")),
    seed!(broken "flac_truncated_streaminfo.flac", ContainerFormat::Flac, SeedKind::Truncated, "flac_valid.flac cut inside its STREAMINFO block", "5b6a212ae2a9a44d236ba03c4aa3f0fba84cb81bb4423f8dceaf8a61b7bb4320"),
    seed!(broken "flac_enormous_total_samples.flac", ContainerFormat::Flac, SeedKind::Mutated, "flac_valid.flac with its STREAMINFO total sample count set to the 36-bit maximum", "a3c9528739b1537f65eeddf2b684cf971fdb65b81c39001e75a04c915aff8fa7"),
    seed!(valid "mp4_aac_valid.m4a", ContainerFormat::Mp4, SEED_ENCODED_ORIGIN, "ece090b3e3d6fb1341bd3c53ba8b4352d0406fbf5726ffe8ab3a3c98303532db", 1_024, 4_096, None),
    seed!(broken "mp4_truncated_box.m4a", ContainerFormat::Mp4, SeedKind::Truncated, "mp4_aac_valid.m4a cut inside a box", "7b485e5e00d34535b51be17a3035817760ea096a3f546b8c0202abb0520acdaa"),
    seed!(broken "mp4_enormous_chunk_offset.m4a", ContainerFormat::Mp4, SeedKind::Mutated, "mp4_aac_valid.m4a with its first chunk offset rewritten to 0xffff_fff0", "beb928bef8086cdf64ace49f394a0c80709b8cc1ebcca36c1b416ee670c5435d"),
];
