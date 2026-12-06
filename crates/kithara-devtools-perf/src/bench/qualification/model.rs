use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::bench::{case::Case, result::AllocatorPolicy};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Declaration {
    pub(super) format_version: u32,
    pub(super) system: Arm,
    pub(super) candidate: Arm,
    pub(super) filter: String,
    pub(super) pairs: u32,
    pub(super) warmup_pairs: u32,
    pub(super) pair_order: Vec<Vec<String>>,
    pub(super) confidence: f64,
    pub(super) metrics: BTreeMap<String, Bounds>,
    pub(super) host_policy: HostPolicy,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Arm {
    pub(super) target: String,
    pub(super) policy: AllocatorPolicy,
    pub(super) cases: Vec<Case>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Bounds {
    pub(super) primary: bool,
    pub(super) useful_gain: f64,
    pub(super) non_regression: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct HostPolicy {
    pub(super) power_source: String,
    pub(super) thermal_state: String,
    pub(super) max_competing_cpu_percent: f64,
}

/// One retained process invocation: which arm ran, from which exact executable,
/// and what it produced.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Invocation {
    pub(super) pair: u32,
    pub(super) arm: String,
    pub(super) target: String,
    pub(super) policy: AllocatorPolicy,
    pub(super) inner_backend: String,
    pub(super) features: Vec<String>,
    pub(super) executable_sha256: String,
    pub(super) exit_code: Option<i32>,
    pub(super) allocation_sha256: Option<String>,
    pub(super) observations_sha256: Option<String>,
    pub(super) started_unix_ms: u64,
    pub(super) finished_unix_ms: u64,
}

/// The run-level binding: the frozen declaration every retained invocation and
/// every published decision belongs to.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) format_version: u32,
    pub(super) declaration_sha256: String,
    pub(super) provenance_sha256: String,
    pub(super) invocations: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CaseEvidence {
    pub(super) frames: u64,
    pub(super) metrics: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ArmEvidence {
    pub(super) target: String,
    pub(super) executable_sha256: String,
    pub(super) cases: BTreeMap<String, CaseEvidence>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PairEvidence {
    pub(super) pair: u32,
    pub(super) system: ArmEvidence,
    pub(super) candidate: ArmEvidence,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verdict {
    Candidate,
    SystemRetained,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Improved,
    Within,
    Regressed,
    Undecided,
    Unavailable,
}

#[derive(Debug, Serialize)]
pub(super) struct Decision {
    pub(super) format_version: u32,
    pub(super) confidence_method: &'static str,
    pub(super) measurement: &'static str,
    pub(super) declaration_sha256: String,
    pub(super) platform: &'static str,
    pub(super) architecture: &'static str,
    pub(super) system_target: String,
    pub(super) candidate_target: String,
    pub(super) system_policy: AllocatorPolicy,
    pub(super) candidate_policy: AllocatorPolicy,
    pub(super) system_executable_sha256: Option<String>,
    pub(super) candidate_executable_sha256: Option<String>,
    pub(super) pairs: u32,
    pub(super) warmup_pairs: u32,
    pub(super) retained_pairs: usize,
    pub(super) confidence: f64,
    pub(super) host_policy: HostPolicy,
    pub(super) cases: Vec<CaseDecision>,
}

#[derive(Debug, Serialize)]
pub(super) struct CaseDecision {
    pub(super) identity: String,
    pub(super) fingerprint: String,
    pub(super) verdict: Verdict,
    pub(super) reason: String,
    pub(super) metrics: BTreeMap<String, MetricDecision>,
}

#[derive(Debug, Serialize)]
pub(super) struct MetricDecision {
    pub(super) primary: bool,
    pub(super) outcome: Outcome,
    pub(super) retained_pairs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) interval: Option<[f64; 2]>,
}
