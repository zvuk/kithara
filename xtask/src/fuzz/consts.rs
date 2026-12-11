//! Constants owned by the fuzz invocation layer.

pub(super) const FUZZ_DIR: &str = "tests/fuzz";
pub(super) const FUZZ_MANIFEST: &str = "tests/fuzz/Cargo.toml";
pub(super) const RECEIPTS_DIR: &str = "receipts";
pub(super) const RECORD_KIND: &str = "kithara.fuzz.invocation";
pub(super) const OUTCOME_KIND: &str = "kithara.fuzz.outcome";
pub(super) const SANITIZER: &str = "address";
pub(super) const TARGET_NOTE: &str = "kithara-fuzz-outcome:";
pub(super) const ARTIFACT_NOTE: &str = "Test unit written to ";
pub(super) const INVOCATION_RECORD_ENV: &str = "KITHARA_FUZZ_INVOCATION_RECORD";
pub(super) const INVOCATION_CHECKSUM_ENV: &str = "KITHARA_FUZZ_INVOCATION_CHECKSUM";
pub(super) const DEFAULT_CAMPAIGN_SECONDS: u64 = 120;
pub(super) const SHA256_BUF_BYTES: usize = 65_536;
pub(super) const OUTCOME_PREFIX: &str = "outcome-";
pub(super) const CUSTODY_PREFIX: &str = "custody-";
pub(super) const CUSTODY_KIND: &str = "kithara.fuzz.custody";
pub(super) const CUSTODY_VERSION: u64 = 1;
pub(super) const SECS_PER_DAY: u64 = 86_400;
pub(super) const DIAGNOSTIC_LINES: usize = 40;
pub(super) const ACCEPTANCE_TARGET: &str = "invocation_control";
pub(super) const ACCEPTANCE_INPUT: &[u8] = b"kithara-fuzz-custody-failure";
pub(super) const ACCEPTANCE_DERIVED_INPUT: &[u8] = b"k";
pub(super) const ACCEPTANCE_CORPUS_DIR: &str = "acceptance-corpus";
pub(super) const ACCEPTANCE_SECONDS: u64 = 30;
pub(super) const ACCEPTANCE_RETENTION_DAYS: u64 = 30;
