#![cfg(all(not(target_arch = "wasm32"), not(target_os = "android")))]
//! Seed admission: pinned bytes, declared provenance, and real-decoder checks.

use std::{collections::BTreeSet, fs, io::Cursor};

use kithara_decode::{DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
use kithara_test_fixtures::seeds::{self, Admission, SEEDS, Seed, SeedFormat, SeedKind};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use sha2::{Digest, Sha256};

mod consts {
    pub(super) const MAX_CHUNKS: usize = 4_096;
    pub(super) const MAX_FRAMES: u64 = 1 << 22;
}

enum Run {
    Rejected,
    Ended {
        geometry: (u32, u16),
        frames: u64,
        pcm_sha256: String,
        finite: bool,
        non_silent: bool,
        eof: bool,
    },
    Unbounded,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn run(seed: &Seed) -> Run {
    let cfg = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
        .backend(DecoderBackend::Symphonia)
        .pools(pools())
        .build();
    let Ok(mut decoder) = DecoderFactory::create_with_probe(Cursor::new(seed.bytes), None, cfg)
    else {
        return Run::Rejected;
    };
    let spec = decoder.spec();
    let geometry = (spec.sample_rate.get(), spec.channels);
    let (mut digest, mut frames, mut finite, mut non_silent, mut eof, mut done) =
        (Sha256::new(), 0_u64, true, false, false, false);
    for _ in 0..consts::MAX_CHUNKS {
        match decoder.next_chunk() {
            Ok(DecoderChunkOutcome::Chunk(chunk)) => {
                frames = frames.saturating_add(u64::try_from(chunk.frames()).unwrap_or(u64::MAX));
                if frames > consts::MAX_FRAMES {
                    return Run::Unbounded;
                }
                for sample in chunk.samples.iter() {
                    finite &= sample.is_finite();
                    non_silent |= sample.abs() > 0.0;
                    digest.update(sample.to_le_bytes());
                }
            }
            Ok(DecoderChunkOutcome::Pending(_)) => {}
            Ok(DecoderChunkOutcome::Eof) => {
                (eof, done) = (true, true);
                break;
            }
            Err(_) => {
                done = true;
                break;
            }
        }
    }
    if !done {
        return Run::Unbounded;
    }
    Run::Ended {
        geometry,
        frames,
        pcm_sha256: hex(&digest.finalize()),
        finite,
        non_silent,
        eof,
    }
}

#[kithara::test(native)]
fn every_seed_matches_its_pinned_bytes() {
    for seed in SEEDS {
        let on_disk = fs::read(seeds::directory().join(seed.file))
            .unwrap_or_else(|e| panic!("{}: {e}", seed.file));
        assert_eq!(on_disk, seed.bytes, "{}", seed.file);
        assert_eq!(
            hex(&Sha256::digest(seed.bytes)),
            seed.sha256,
            "{}",
            seed.file
        );
        assert!(
            !seed.origin.is_empty() && !seed.license.is_empty(),
            "{}",
            seed.file
        );
    }
}

#[kithara::test(native)]
fn the_seed_directory_declares_exactly_the_recorded_seeds() {
    let declared: BTreeSet<&str> = SEEDS.iter().map(|s| s.file).collect();
    let present: BTreeSet<String> = fs::read_dir(seeds::directory())
        .expect("seed dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(declared, present.iter().map(String::as_str).collect());
}

#[kithara::test(native)]
fn every_format_carries_a_legal_and_a_broken_seed() {
    for format in [
        SeedFormat::Wav,
        SeedFormat::Adts,
        SeedFormat::MpegAudio,
        SeedFormat::Flac,
        SeedFormat::Mp4,
    ] {
        let has = |pred: fn(&Seed) -> bool| SEEDS.iter().any(|s| s.format == format && pred(s));
        assert!(has(|s| s.kind == SeedKind::Valid), "{format:?}");
        assert!(has(|s| s.kind == SeedKind::Truncated), "{format:?}");
        assert!(has(|s| s.kind == SeedKind::Mutated), "{format:?}");
        assert!(
            has(|s| matches!(s.admission, Admission::Decodes(_))),
            "{format:?}"
        );
    }
}

#[kithara::test(native)]
fn legal_seeds_reach_the_real_decoder() {
    for seed in SEEDS {
        let Admission::Decodes(truth) = seed.admission else {
            continue;
        };
        let Run::Ended {
            geometry,
            frames,
            pcm_sha256,
            finite,
            non_silent,
            eof,
        } = run(seed)
        else {
            panic!("legal seed {} never terminated", seed.file);
        };
        assert!(eof && finite && non_silent, "{}", seed.file);
        assert_eq!(
            geometry,
            (truth.sample_rate, truth.channels),
            "{}",
            seed.file
        );
        assert!(
            (truth.min_frames..=truth.max_frames).contains(&frames),
            "{}: {frames}",
            seed.file
        );
        if let Some(expected) = truth.pcm_sha256 {
            assert_eq!(pcm_sha256, expected, "{}", seed.file);
        }
    }
}

#[kithara::test(native)]
fn broken_seeds_end_on_a_typed_terminal() {
    for seed in SEEDS {
        match seed.admission {
            Admission::Decodes(_) => {}
            Admission::Rejected => assert!(matches!(run(seed), Run::Rejected), "{}", seed.file),
            Admission::Terminal => assert!(!matches!(run(seed), Run::Unbounded), "{}", seed.file),
            other => panic!("unhandled admission {other:?} for {}", seed.file),
        }
    }
}
