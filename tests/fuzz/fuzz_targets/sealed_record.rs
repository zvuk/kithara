use std::{collections::BTreeMap, env, fs, path::PathBuf};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

mod consts {
    pub(super) const INVOCATION_RECORD_ENV: &str = "KITHARA_FUZZ_INVOCATION_RECORD";
    pub(super) const INVOCATION_CHECKSUM_ENV: &str = "KITHARA_FUZZ_INVOCATION_CHECKSUM";
    pub(super) const RECORD_KIND: &str = "kithara.fuzz.invocation";
    pub(super) const RECORD_VERSION: u64 = 1;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InvocationMode {
    Campaign,
    Replay,
}

#[derive(Deserialize)]
struct Envelope {
    record_checksum: String,
    record: Value,
}

pub(crate) struct SealedInvocation {
    policy: Value,
    pub(crate) mode: InvocationMode,
}

impl SealedInvocation {
    pub(crate) fn policy<T: DeserializeOwned>(&self) -> T {
        serde_json::from_value(self.policy.clone())
            .unwrap_or_else(|error| panic!("invalid sealed policy: {error}"))
    }
}

pub(crate) fn load(expected_target: &str) -> SealedInvocation {
    let record_path = env::var_os(consts::INVOCATION_RECORD_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| panic!("{} is required", consts::INVOCATION_RECORD_ENV));
    let raw =
        fs::read(&record_path).unwrap_or_else(|e| panic!("reading {}: {e}", record_path.display()));
    let env_rec: Envelope = serde_json::from_slice(&raw)
        .unwrap_or_else(|e| panic!("parsing {}: {e}", record_path.display()));
    let rec = &env_rec.record;
    assert_eq!(
        canonical_sha256(rec),
        env_rec.record_checksum,
        "record checksum mismatch"
    );
    if let Some(expected_env) = env::var_os(consts::INVOCATION_CHECKSUM_ENV) {
        assert_eq!(
            expected_env.to_str(),
            Some(env_rec.record_checksum.as_str()),
            "env checksum mismatch"
        );
    }
    assert_eq!(rec["kind"].as_str(), Some(consts::RECORD_KIND));
    assert_eq!(rec["record_version"].as_u64(), Some(consts::RECORD_VERSION));
    assert_eq!(rec["target"].as_str(), Some(expected_target));
    let policy = rec
        .get("policy")
        .unwrap_or_else(|| panic!("missing policy"))
        .clone();
    let policy_checksum = rec["policy_checksum"]
        .as_str()
        .unwrap_or_else(|| panic!("missing policy_checksum"));
    assert_eq!(
        canonical_sha256(&policy),
        policy_checksum,
        "policy checksum mismatch"
    );
    let mode = match rec["mode"].as_str() {
        Some("campaign") => InvocationMode::Campaign,
        Some("replay") => InvocationMode::Replay,
        other => panic!("unexpected mode {other:?}"),
    };
    SealedInvocation { policy, mode }
}

fn canonical_sha256(value: &Value) -> String {
    let bytes = serde_json::to_vec(&canonicalize(value.clone()))
        .unwrap_or_else(|error| panic!("canonical JSON failed: {error}"));
    Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn canonicalize(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> =
                map.into_iter().map(|(k, v)| (k, canonicalize(v))).collect();
            Value::Object(Map::from_iter(sorted))
        }
        scalar => scalar,
    }
}
