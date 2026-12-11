#![no_main]

#[path = "sealed_record.rs"]
mod sealed_record;

use std::{
    hint::black_box,
    io::{self, Read, Seek, SeekFrom},
    sync::OnceLock,
};

use kithara::{
    decode::{DecoderBackend, DecoderConfig, DecoderFactory},
    platform::{thread, time::Duration},
    resampler::NoResamplerBackend,
};
use kithara_test_utils::bufpool::{TestPools, pools};
use libfuzzer_sys::fuzz_target;
use sealed_record::InvocationMode;
use serde::Deserialize;

mod consts {
    pub(super) const TARGET_NAME: &str = "invocation_control";
    pub(super) const STALLED_OPEN_PREFIX: &[u8] = b"kithara-fuzz-stalled-open";
    pub(super) const RESIDENT_GROWTH_PREFIX: &[u8] = b"kithara-fuzz-resident-growth";
    pub(super) const REPORT_LENGTH_PREFIX: &[u8] = b"kithara-fuzz-report-length";
    pub(super) const CUSTODY_FAILURE_PREFIX: &[u8] = b"kithara-fuzz-custody-failure";
    pub(super) const POLL_MS: u64 = 200;
    pub(super) const POLLS_PER_SEC: u64 = 5;
    pub(super) const EXTRA_TIMEOUT_SECS: u64 = 10;
    pub(super) const EXTRA_RSS_MIB: u64 = 96;
    pub(super) const MIB: usize = 1024 * 1024;
    pub(super) const PAGE_BYTES: usize = 4096;
}

#[derive(Deserialize)]
struct ControlPolicy {
    timeout_secs: u64,
    rss_limit_mb: u64,
    max_len: u64,
}

fn state() -> &'static (InvocationMode, ControlPolicy) {
    static STATE: OnceLock<(InvocationMode, ControlPolicy)> = OnceLock::new();
    STATE.get_or_init(|| {
        let sealed = sealed_record::load(consts::TARGET_NAME);
        (sealed.mode, sealed.policy())
    })
}

struct StalledInput(u64);

impl Read for StalledInput {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        for _ in 0..self.0 {
            thread::sleep(Duration::from_millis(consts::POLL_MS));
        }
        Ok(0)
    }
}

impl Seek for StalledInput {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Ok(0)
    }
}

fuzz_target!(|data: &[u8]| {
    let (mode, policy) = state();
    if data.starts_with(consts::STALLED_OPEN_PREFIX) {
        let secs = policy
            .timeout_secs
            .saturating_add(consts::EXTRA_TIMEOUT_SECS);
        let polls = secs.saturating_mul(consts::POLLS_PER_SEC);
        let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
            .backend(DecoderBackend::Symphonia)
            .pools(pools())
            .build();
        let _ = DecoderFactory::create_with_probe(StalledInput(polls), None, config);
    } else if data.starts_with(consts::RESIDENT_GROWTH_PREFIX) {
        let mut chunks = Vec::new();
        for _ in 0..policy.rss_limit_mb.saturating_add(consts::EXTRA_RSS_MIB) {
            let mut buf = vec![0xa5_u8; consts::MIB];
            for offset in (0..consts::MIB).step_by(consts::PAGE_BYTES) {
                buf[offset] = 1;
            }
            chunks.push(black_box(buf));
        }
        black_box(&chunks);
        for _ in 0..policy.timeout_secs.saturating_mul(consts::POLLS_PER_SEC) {
            thread::sleep(Duration::from_millis(consts::POLL_MS));
        }
    } else if data.starts_with(consts::REPORT_LENGTH_PREFIX) {
        assert!(
            data.len() as u64 <= policy.max_len,
            "input {} > max_len {}",
            data.len(),
            policy.max_len
        );
        if *mode == InvocationMode::Replay {
            eprintln!("kithara-fuzz-outcome: input-bytes={}", data.len());
        }
    } else if data.starts_with(consts::CUSTODY_FAILURE_PREFIX) {
        panic!("kithara-fuzz-custody-failure: input-bytes={}", data.len());
    }
});
