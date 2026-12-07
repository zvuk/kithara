//! Constants owned by the fuzz invocation layer.

pub(super) const FUZZ_DIR: &str = "tests/fuzz";
pub(super) const FUZZ_MANIFEST: &str = "tests/fuzz/Cargo.toml";
pub(super) const RECEIPTS_DIR: &str = "receipts";
pub(super) const RECORD_KIND: &str = "kithara.fuzz.invocation";
pub(super) const OUTCOME_KIND: &str = "kithara.fuzz.outcome";
pub(super) const SANITIZER: &str = "address";
pub(super) const TARGET_NOTE: &str = "kithara-fuzz-outcome:";
pub(super) const INVOCATION_RECORD_ENV: &str = "KITHARA_FUZZ_INVOCATION_RECORD";
pub(super) const INVOCATION_CHECKSUM_ENV: &str = "KITHARA_FUZZ_INVOCATION_CHECKSUM";
pub(super) const DEFAULT_CAMPAIGN_SECONDS: u64 = 120;
pub(super) const SHA256_BUF_BYTES: usize = 65_536;
