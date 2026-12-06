#![no_main]

#[path = "sealed_record.rs"]
mod sealed_record;

use std::{io::Cursor, sync::OnceLock};

use kithara::{
    decode::{
        DecodeError, Decoder, DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory,
    },
    resampler::NoResamplerBackend,
};
use kithara_test_utils::bufpool::{TestPools, pools_with_budget};
use libfuzzer_sys::fuzz_target;
use sealed_record::InvocationMode;
use serde::Deserialize;

mod consts {
    pub(super) const TARGET_NAME: &str = "encoded_media_decode";
    pub(super) const EXPECTED_BACKEND: &str = "symphonia";
}

#[derive(Deserialize)]
struct TargetLimitsPolicy {
    input_bytes: usize,
    max_chunks: usize,
    max_frames: u64,
    pool_bytes: usize,
    max_sample_rate: u32,
    max_channels: u16,
}

#[derive(Deserialize)]
struct EncodedMediaPolicy {
    max_len: u64,
    backend: Option<String>,
    limits: Option<TargetLimitsPolicy>,
}

struct PolicyState {
    mode: InvocationMode,
    limits: TargetLimitsPolicy,
}

enum TargetOutcome {
    Decoded {
        sample_rate: u32,
        channels: u16,
        frames: u64,
        chunks: usize,
        non_silent: bool,
    },
    RejectedOpen,
    DecodeError,
    BudgetRejected(&'static str),
}

fn policy_state() -> &'static PolicyState {
    static STATE: OnceLock<PolicyState> = OnceLock::new();
    STATE.get_or_init(|| {
        let sealed = sealed_record::load(consts::TARGET_NAME);
        let policy: EncodedMediaPolicy = sealed.policy();
        assert_eq!(
            policy.backend.as_deref(),
            Some(consts::EXPECTED_BACKEND),
            "unexpected backend"
        );
        let limits = policy
            .limits
            .unwrap_or_else(|| panic!("sealed policy omits target limits"));
        assert_eq!(
            u64::try_from(limits.input_bytes).ok(),
            Some(policy.max_len),
            "input_bytes != max_len"
        );
        assert!(
            limits.input_bytes > 0
                && limits.max_chunks > 0
                && limits.max_frames > 0
                && limits.pool_bytes > 0
                && limits.max_sample_rate > 0
                && limits.max_channels > 0,
            "sealed limits must be positive"
        );
        PolicyState {
            mode: sealed.mode,
            limits,
        }
    })
}

fn geometry_within_budget(sample_rate: u32, channels: u16, policy: &PolicyState) -> bool {
    sample_rate <= policy.limits.max_sample_rate
        && channels > 0
        && channels <= policy.limits.max_channels
}

fn decode_bounded(data: &[u8], policy: &PolicyState) -> TargetOutcome {
    if data.len() > policy.limits.input_bytes {
        return TargetOutcome::BudgetRejected("input_bytes");
    }
    let pools = pools_with_budget(policy.limits.pool_bytes);
    let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
        .backend(DecoderBackend::Symphonia)
        .pools(pools.clone())
        .build();
    let mut decoder =
        match DecoderFactory::create_with_probe(Cursor::new(data.to_vec()), None, config) {
            Ok(decoder) => decoder,
            Err(DecodeError::Pool { .. }) => return TargetOutcome::BudgetRejected("pool_budget"),
            Err(_) => return TargetOutcome::RejectedOpen,
        };
    let spec = decoder.spec();
    let (sample_rate, channels) = (spec.sample_rate.get(), spec.channels);
    if !geometry_within_budget(sample_rate, channels, policy) {
        return TargetOutcome::BudgetRejected("geometry");
    }
    let outcome = drive_chunks(&mut *decoder, sample_rate, channels, policy);
    drop(decoder);
    assert!(
        pools.stats().peak_allocated_bytes <= policy.limits.pool_bytes,
        "pool peak {} exceeded budget {}",
        pools.stats().peak_allocated_bytes,
        policy.limits.pool_bytes
    );
    outcome
}

fn drive_chunks(
    decoder: &mut dyn Decoder,
    sample_rate: u32,
    channels: u16,
    policy: &PolicyState,
) -> TargetOutcome {
    let (mut frames, mut chunks, mut non_silent) = (0_u64, 0_usize, false);
    for _ in 0..policy.limits.max_chunks {
        decoder.prepare_next_chunk();
        match decoder.next_chunk_prepared() {
            Ok(DecoderChunkOutcome::Chunk(chunk)) => {
                if !geometry_within_budget(
                    chunk.spec().sample_rate.get(),
                    chunk.spec().channels,
                    policy,
                ) {
                    return TargetOutcome::BudgetRejected("geometry");
                }
                frames = frames.saturating_add(u64::try_from(chunk.frames()).unwrap_or(u64::MAX));
                chunks += 1;
                if frames > policy.limits.max_frames {
                    return TargetOutcome::BudgetRejected("max_frames");
                }
                for sample in chunk.samples.iter() {
                    assert!(sample.is_finite(), "decoder emitted non-finite sample");
                    non_silent |= sample.abs() > 0.0;
                }
            }
            Ok(DecoderChunkOutcome::Pending(_)) => {}
            Ok(DecoderChunkOutcome::Eof) => {
                return TargetOutcome::Decoded {
                    sample_rate,
                    channels,
                    frames,
                    chunks,
                    non_silent,
                };
            }
            Err(DecodeError::Pool { .. }) => return TargetOutcome::BudgetRejected("pool_budget"),
            Err(_) => return TargetOutcome::DecodeError,
        }
    }
    TargetOutcome::BudgetRejected("max_chunks")
}

fuzz_target!(|data: &[u8]| {
    let policy = policy_state();
    let outcome = decode_bounded(data, policy);
    if policy.mode == InvocationMode::Replay {
        match outcome {
            TargetOutcome::Decoded {
                sample_rate,
                channels,
                frames,
                chunks,
                non_silent,
            } => eprintln!(
                "kithara-fuzz-outcome: decoded backend={} sample_rate={sample_rate} channels={channels} frames={frames} chunks={chunks} finite=true non_silent={non_silent}",
                consts::EXPECTED_BACKEND
            ),
            TargetOutcome::RejectedOpen => eprintln!("kithara-fuzz-outcome: rejected_open"),
            TargetOutcome::DecodeError => eprintln!("kithara-fuzz-outcome: decode_error"),
            TargetOutcome::BudgetRejected(reason) => {
                eprintln!("kithara-fuzz-outcome: budget_rejected reason={reason}");
            }
        }
    }
});
