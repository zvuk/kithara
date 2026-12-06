use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::callback_tail::CallbackTailObservation;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BenchMode {
    #[default]
    Timing,
    Allocation,
    NativeDecode,
}

impl std::fmt::Display for BenchMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl BenchMode {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Timing => "timing",
            Self::Allocation => "allocation",
            Self::NativeDecode => "native-decode",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AllocatorPolicy {
    #[default]
    System,
    Mimalloc,
    AllocDisabler,
    Counting,
}

impl std::fmt::Display for AllocatorPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AllocatorPolicy {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Mimalloc => "mimalloc",
            Self::AllocDisabler => "alloc-disabler",
            Self::Counting => "counting",
        }
    }

    pub(super) fn inner_backend(self) -> &'static str {
        match self {
            Self::System | Self::AllocDisabler | Self::Counting => "system",
            Self::Mimalloc => "mimalloc",
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct AllocationReport {
    entries: Vec<AllocationEntry>,
}

#[derive(Debug, Deserialize)]
struct AllocationEntry {
    identity: String,
    results: BTreeMap<String, AllocationBackend>,
}

#[derive(Debug, Deserialize)]
struct AllocationBackend {
    metrics: BTreeMap<String, AllocationMetric>,
    raw_artifacts: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct AllocationMetric {
    value: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct CanonicalReport<'a> {
    schema_version: u32,
    target: &'a str,
    mode: BenchMode,
    allocator_policy: AllocatorPolicy,
    inner_backend: &'static str,
    required_features: &'a [String],
    collection: CollectionScope,
    pub(super) cases: Vec<CanonicalCase>,
}

#[derive(Debug, Serialize)]
struct CollectionScope {
    boundaries: &'static str,
    threads: &'static str,
    overhead: &'static str,
    excludes: &'static str,
}

#[derive(Debug, Serialize)]
pub(super) struct CanonicalCase {
    pub(super) identity: String,
    pub(super) allocations: u64,
    pub(super) allocated_bytes: u64,
    raw_artifacts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guard: Option<GuardObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heap: Option<HeapObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<WorkerObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) phases: Option<PhaseObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cpu: Option<CpuObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) frames: Option<FrameObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) os_memory: Option<OsMemoryObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) callback_tail: Option<CallbackTailObservation>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) observations: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(super) struct Observation {
    guard: Option<GuardObservation>,
    heap: Option<HeapObservation>,
    worker: Option<WorkerObservation>,
    phases: Option<PhaseObservation>,
    cpu: Option<CpuObservation>,
    frames: Option<FrameObservation>,
    os_memory: Option<OsMemoryObservation>,
    callback_tail: Option<CallbackTailObservation>,
    pub(super) other: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct GuardObservation {
    status: String,
    policy: String,
    inner_backend: String,
    scope: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct WorkerObservation {
    joined: usize,
    escaped: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HeapObservation {
    held_bytes: usize,
    peak_bytes: usize,
    baseline_bytes: usize,
    window: String,
    policy: String,
    inner_backend: String,
}

/// Named workload phases and the elapsed nanoseconds each one took inside the
/// measured case window.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "BTreeMap<String, u64>")]
pub(super) struct PhaseObservation(BTreeMap<String, u64>);

impl TryFrom<BTreeMap<String, u64>> for PhaseObservation {
    type Error = String;

    fn try_from(phases: BTreeMap<String, u64>) -> Result<Self, Self::Error> {
        if phases.is_empty() {
            return Err("phase observation needs at least one named phase".to_owned());
        }
        if let Some(name) = phases.keys().find(|name| name.trim().is_empty()) {
            return Err(format!(
                "phase observation has an empty phase name {name:?}"
            ));
        }
        Ok(Self(phases))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CpuObservation {
    pub(super) user_seconds: f64,
    pub(super) system_seconds: f64,
}

impl CpuObservation {
    pub(super) fn total_seconds(&self) -> f64 {
        self.user_seconds + self.system_seconds
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct FrameObservation {
    pub(super) rendered: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct OsMemoryObservation {
    pub(super) rss_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) physical_footprint_bytes: Option<u64>,
}

/// The single allocator selection a process declares. A second declaration
/// anywhere in the same case record means the artifact registered more than one
/// allocator identity, so its evidence cannot be attributed to either.
pub(super) fn allocator_identities(other: &BTreeMap<String, serde_json::Value>) -> Vec<String> {
    other
        .iter()
        .filter(|(_, value)| {
            value
                .get("policy")
                .and_then(serde_json::Value::as_str)
                .is_some()
                && value
                    .get("inner_backend")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
        })
        .map(|(name, _)| name.clone())
        .collect()
}

pub(super) fn read_observations(
    path: &Path,
    policy: AllocatorPolicy,
) -> Result<BTreeMap<String, Observation>> {
    if policy == AllocatorPolicy::System && !path.exists() {
        return Ok(BTreeMap::new());
    }
    let bytes =
        fs::read(path).with_context(|| format!("read owner observations {}", path.display()))?;
    let mut observations = BTreeMap::new();
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let record = super::observation::parse(line)
            .with_context(|| format!("parse owner observation in {}", path.display()))?;
        let observation: &mut Observation = observations.entry(record.identity).or_default();
        if let Some(guard) = record.observation.get("guard") {
            ensure!(observation.guard.is_none(), "duplicate guard observation");
            observation.guard = Some(serde_json::from_value(guard.clone())?);
        }
        if let Some(heap) = record.observation.get("heap") {
            ensure!(observation.heap.is_none(), "duplicate heap observation");
            observation.heap = Some(serde_json::from_value(heap.clone())?);
        }
        if let Some(worker) = record.observation.get("worker") {
            ensure!(observation.worker.is_none(), "duplicate worker observation");
            observation.worker = Some(serde_json::from_value(worker.clone())?);
        }
        if let Some(phases) = record.observation.get("phases") {
            ensure!(observation.phases.is_none(), "duplicate phases observation");
            observation.phases = Some(serde_json::from_value(phases.clone())?);
        }
        if let Some(cpu) = record.observation.get("cpu") {
            ensure!(observation.cpu.is_none(), "duplicate cpu observation");
            observation.cpu = Some(serde_json::from_value(cpu.clone())?);
        }
        if let Some(frames) = record.observation.get("frames") {
            ensure!(observation.frames.is_none(), "duplicate frames observation");
            observation.frames = Some(serde_json::from_value(frames.clone())?);
        }
        if let Some(os_memory) = record.observation.get("os_memory") {
            ensure!(
                observation.os_memory.is_none(),
                "duplicate os_memory observation"
            );
            observation.os_memory = Some(serde_json::from_value(os_memory.clone())?);
        }
        if let Some(callback_tail) = record.observation.get("callback_tail") {
            ensure!(
                observation.callback_tail.is_none(),
                "duplicate callback_tail observation"
            );
            observation.callback_tail = Some(serde_json::from_value(callback_tail.clone())?);
        }
        for (name, value) in &record.observation {
            if !matches!(
                name.as_str(),
                "guard"
                    | "heap"
                    | "worker"
                    | "phases"
                    | "cpu"
                    | "frames"
                    | "os_memory"
                    | "callback_tail"
            ) {
                ensure!(
                    observation
                        .other
                        .insert(name.clone(), value.clone())
                        .is_none(),
                    "duplicate {name} observation"
                );
            }
        }
    }
    for (identity, observation) in &observations {
        if let Some(cpu) = &observation.cpu {
            ensure!(
                cpu.user_seconds.is_finite()
                    && cpu.user_seconds >= 0.0
                    && cpu.system_seconds.is_finite()
                    && cpu.system_seconds >= 0.0,
                "case {identity:?} has an invalid cpu observation"
            );
        }
        if let Some(callback_tail) = &observation.callback_tail {
            callback_tail.validate()?;
        }
    }
    Ok(observations)
}

impl CanonicalReport<'_> {
    pub(super) fn write(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
    }
}

pub(super) fn read_allocation(path: &Path) -> Result<AllocationReport> {
    let bytes =
        fs::read(path).with_context(|| format!("read allocation report {}", path.display()))?;
    let report: AllocationReport = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse allocation report {}", path.display()))?;
    ensure!(!report.entries.is_empty(), "allocation report has no cases");
    let mut seen = BTreeSet::new();
    for entry in &report.entries {
        ensure!(
            seen.insert(&entry.identity),
            "duplicate allocation case {:?}",
            entry.identity
        );
        let backend = entry.results.get("alloc_tracker").with_context(|| {
            format!(
                "allocation case {:?} has no alloc_tracker result",
                entry.identity
            )
        })?;
        for metric in ["Allocations", "Allocated bytes"] {
            ensure!(
                backend.metrics.contains_key(metric),
                "allocation case {:?} has no {metric} metric",
                entry.identity
            );
        }
    }
    Ok(report)
}

impl AllocationReport {
    pub(super) fn ids(&self) -> BTreeSet<String> {
        self.entries
            .iter()
            .map(|entry| entry.identity.clone())
            .collect()
    }

    pub(super) fn canonical<'a>(
        &self,
        target: &'a str,
        features: &'a [String],
        policy: AllocatorPolicy,
        observations: &BTreeMap<String, Observation>,
    ) -> Result<CanonicalReport<'a>> {
        if policy != AllocatorPolicy::System {
            ensure!(
                observations.len() == self.entries.len(),
                "owner observation inventory does not match allocation cases"
            );
        }
        let cases = self
            .entries
            .iter()
            .map(|entry| {
                let backend = &entry.results["alloc_tracker"];
                let observation = observations.get(&entry.identity);
                if let Some(worker) = observation.and_then(|value| value.worker.as_ref()) {
                    ensure!(
                        worker.joined > 0 && worker.escaped == 0,
                        "allocation case {:?} has escaped or unjoined workers",
                        entry.identity
                    );
                }
                if let Some(observation) = observation {
                    let declared = allocator_identities(&observation.other);
                    ensure!(
                        declared.len() <= 1,
                        "allocation case {:?} declares multiple allocator registrations {:?}",
                        entry.identity,
                        declared
                    );
                }
                match policy {
                    AllocatorPolicy::System | AllocatorPolicy::Mimalloc => {
                        ensure!(
                            policy == AllocatorPolicy::System || observation.is_some(),
                            "allocation case {:?} has no mimalloc selection observation",
                            entry.identity
                        );
                        if let Some(observation) = observation {
                            ensure!(
                                observation.guard.is_none() && observation.heap.is_none(),
                                "allocation case {:?} has a guard/heap observation under an ordinary allocator policy",
                                entry.identity
                            );
                            let timing = observation.other.get("timing");
                            ensure!(
                                policy == AllocatorPolicy::System || timing.is_some(),
                                "allocation case {:?} has no mimalloc selection observation",
                                entry.identity
                            );
                            if let Some(timing) = timing {
                                ensure!(
                                    timing["policy"] == policy.as_str()
                                        && timing["inner_backend"] == policy.inner_backend(),
                                    "allocation case {:?} has an allocator selection mismatch",
                                    entry.identity
                                );
                            }
                        }
                    }
                    AllocatorPolicy::AllocDisabler => {
                        let guard = observation.and_then(|value| value.guard.as_ref());
                        ensure!(
                            guard.is_some_and(|guard| {
                                guard.status == "passed"
                                    && guard.policy == "alloc_disabler"
                                    && guard.inner_backend == "system"
                            }),
                            "allocation case {:?} has no passing System alloc_disabler guard observation",
                            entry.identity
                        );
                    }
                    AllocatorPolicy::Counting => {
                        let heap = observation.and_then(|value| value.heap.as_ref());
                        ensure!(
                            heap.is_some_and(|heap| {
                                heap.policy == "counting" && heap.inner_backend == "system"
                            }),
                            "allocation case {:?} has no System counting heap observation",
                            entry.identity
                        );
                    }
                }
                Ok(CanonicalCase {
                    identity: entry.identity.clone(),
                    allocations: backend.metrics["Allocations"].value,
                    allocated_bytes: backend.metrics["Allocated bytes"].value,
                    raw_artifacts: backend.raw_artifacts.clone(),
                    guard: observation.and_then(|value| value.guard.clone()),
                    heap: observation.and_then(|value| value.heap.clone()),
                    worker: observation.and_then(|value| value.worker.clone()),
                    phases: observation.and_then(|value| value.phases.clone()),
                    cpu: observation.and_then(|value| value.cpu.clone()),
                    frames: observation.and_then(|value| value.frames.clone()),
                    os_memory: observation.and_then(|value| value.os_memory.clone()),
                    callback_tail: observation.and_then(|value| value.callback_tail.clone()),
                    observations: observation
                        .map(|value| value.other.clone())
                        .unwrap_or_default(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(CanonicalReport {
            schema_version: 1,
            target,
            mode: BenchMode::Allocation,
            allocator_policy: policy,
            inner_backend: policy.inner_backend(),
            required_features: features,
            collection: CollectionScope {
                boundaries: "one completed native probe action per case",
                threads: "process-wide, including joined worker allocations inside the probe window",
                overhead: "the selected global allocator wrapper remains installed; disabled tracking still checks its flag",
                excludes: "live/peak heap, forbidden frees, domain budgets, resident memory and GPU memory",
            },
            cases,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(contents: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("allocation.json");
        fs::write(&path, contents).unwrap();
        (directory, path)
    }

    #[test]
    fn allocation_results_attach_to_their_exact_case() {
        let (_directory, path) = report(
            r#"{"entries":[{
                "identity":"group/case",
                "results":{"alloc_tracker":{
                    "metrics":{
                        "Allocations":{"value":2},
                        "Allocated bytes":{"value":128}
                    },
                    "raw_artifacts":["runs/1/allocations/0.json"]
                }}
            }]}"#,
        );
        let report = read_allocation(&path).unwrap();
        assert_eq!(report.ids(), BTreeSet::from(["group/case".to_owned()]));
        let observations_path = path.with_file_name("observations.jsonl");
        fs::write(
            &observations_path,
            r#"{"identity":"group/case","observation":{"heap":{"held_bytes":0,"peak_bytes":0,"baseline_bytes":64,"window":"reset; action; read","policy":"counting","inner_backend":"system"}}}"#,
        )
        .unwrap();
        let observations =
            read_observations(&observations_path, AllocatorPolicy::Counting).unwrap();
        let canonical = report
            .canonical(
                "package:bench:",
                &[],
                AllocatorPolicy::Counting,
                &observations,
            )
            .unwrap();
        let path = path.with_file_name("canonical.json");
        canonical.write(&path).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(value["mode"], "allocation");
        assert_eq!(value["allocator_policy"], "counting");
        assert_eq!(value["inner_backend"], "system");
        assert_eq!(value["cases"][0]["identity"], "group/case");
        assert_eq!(value["cases"][0]["allocations"], 2);
        assert_eq!(value["cases"][0]["allocated_bytes"], 128);
        assert_eq!(value["cases"][0]["heap"]["baseline_bytes"], 64);
        assert!(
            value["collection"]["threads"]
                .as_str()
                .unwrap()
                .contains("joined worker")
        );
    }

    #[test]
    fn policy_observations_are_mandatory_and_case_scoped() {
        let (_directory, path) = report(
            r#"{"entries":[{
                "identity":"group/case",
                "results":{"alloc_tracker":{
                    "metrics":{
                        "Allocations":{"value":0},
                        "Allocated bytes":{"value":0}
                    },
                    "raw_artifacts":[]
                }}
            }]}"#,
        );
        let report = read_allocation(&path).unwrap();
        let error = report
            .canonical(
                "package:bench:",
                &[],
                AllocatorPolicy::AllocDisabler,
                &BTreeMap::new(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("observation inventory"));
        let observations = BTreeMap::from([(
            "group/case".to_owned(),
            Observation {
                worker: Some(WorkerObservation {
                    joined: 0,
                    escaped: 1,
                }),
                ..Observation::default()
            },
        )]);
        let error = report
            .canonical(
                "package:bench:",
                &[],
                AllocatorPolicy::System,
                &observations,
            )
            .unwrap_err();
        assert!(error.to_string().contains("escaped or unjoined workers"));
    }

    #[test]
    fn incomplete_allocation_results_are_rejected() {
        for (contents, error) in [
            (r#"{"entries":[]}"#, "no cases"),
            (
                r#"{"entries":[{"identity":"a","results":{}}]}"#,
                "no alloc_tracker result",
            ),
            (
                r#"{"entries":[{"identity":"a","results":{"alloc_tracker":{"metrics":{},"raw_artifacts":[]}}}]}"#,
                "no Allocations metric",
            ),
            (
                r#"{"entries":[
                    {"identity":"a","results":{"alloc_tracker":{"metrics":{"Allocations":{"value":0},"Allocated bytes":{"value":0}},"raw_artifacts":[]}}},
                    {"identity":"a","results":{"alloc_tracker":{"metrics":{"Allocations":{"value":0},"Allocated bytes":{"value":0}},"raw_artifacts":[]}}}
                ]}"#,
                "duplicate allocation case",
            ),
        ] {
            let (_directory, path) = report(contents);
            let actual = read_allocation(&path).unwrap_err();
            assert!(format!("{actual:#}").contains(error), "{actual:#}");
        }
    }

    const CANDIDATE_REPORT: &str = r#"{"entries":[{"identity":"group/case","results":{"alloc_tracker":{"metrics":{"Allocations":{"value":2},"Allocated bytes":{"value":128}},"raw_artifacts":[]}}}]}"#;

    fn read_case_observations(
        path: &Path,
        identity: &str,
        payload: &serde_json::Value,
        policy: AllocatorPolicy,
    ) -> BTreeMap<String, Observation> {
        fs::write(
            path,
            serde_json::to_vec(&serde_json::json!({"identity":identity,"observation":payload}))
                .unwrap(),
        )
        .unwrap();
        read_observations(path, policy).unwrap()
    }

    #[test]
    fn candidate_results_serialize_the_selected_policy_and_backend() {
        let (_directory, path) = report(CANDIDATE_REPORT);
        let allocation = read_allocation(&path).unwrap();
        let payload = serde_json::json!({
            "timing":{"policy":"mimalloc","inner_backend":"mimalloc"},
            "details":{"values":[null,true,1,-2,1.5,"text"],"maximum":u64::MAX}
        });
        let observations = read_case_observations(
            &path.with_extension("jsonl"),
            "group/case",
            &payload,
            AllocatorPolicy::Mimalloc,
        );
        assert_eq!(
            observations["group/case"].other["details"],
            payload["details"]
        );
        let value = serde_json::to_value(
            allocation
                .canonical(
                    "package:bench:",
                    &[],
                    AllocatorPolicy::Mimalloc,
                    &observations,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["allocator_policy"], "mimalloc");
        assert_eq!(value["inner_backend"], "mimalloc");
        assert_eq!(value["cases"][0]["identity"], "group/case");
        assert_eq!(value["cases"][0]["allocations"], 2);
        assert_eq!(value["cases"][0]["allocated_bytes"], 128);
    }

    #[test]
    fn candidate_selection_rejections_identify_the_missing_or_mismatched_evidence() {
        let (_directory, path) = report(CANDIDATE_REPORT);
        let allocation = read_allocation(&path).unwrap();
        for (identity, payload, reason) in [
            (
                "group/case",
                serde_json::json!({"timing":{"policy":"system","inner_backend":"system"}}),
                "allocator selection mismatch",
            ),
            (
                "group/case",
                serde_json::json!({"timing":{"policy":"mimalloc","inner_backend":"system"}}),
                "allocator selection mismatch",
            ),
            (
                "group/case",
                serde_json::json!({"timing":{"policy":"mimalloc"}}),
                "allocator selection mismatch",
            ),
            (
                "group/case",
                serde_json::json!({"timing":{"inner_backend":"mimalloc"}}),
                "allocator selection mismatch",
            ),
            (
                "group/case",
                serde_json::json!({"worker":{"joined":1,"escaped":0}}),
                "no mimalloc selection observation",
            ),
            (
                "group/case",
                serde_json::json!({}),
                "no mimalloc selection observation",
            ),
            (
                "other/case",
                serde_json::json!({"timing":{"policy":"mimalloc","inner_backend":"mimalloc"}}),
                "no mimalloc selection observation",
            ),
        ] {
            let observations = read_case_observations(
                &path.with_extension("jsonl"),
                identity,
                &payload,
                AllocatorPolicy::Mimalloc,
            );
            let error = allocation
                .canonical(
                    "package:bench:",
                    &[],
                    AllocatorPolicy::Mimalloc,
                    &observations,
                )
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{identity}: {error:#}");
        }
    }

    #[test]
    fn candidate_rejects_both_system_guard_and_counting_heap_observations() {
        let (_directory, path) = report(CANDIDATE_REPORT);
        let allocation = read_allocation(&path).unwrap();
        for (field, value) in [
            (
                "guard",
                serde_json::json!({"status":"passed","policy":"alloc_disabler","inner_backend":"system","scope":"checked thread; allocation and free forbidden"}),
            ),
            (
                "heap",
                serde_json::json!({"held_bytes":0,"peak_bytes":0,"baseline_bytes":64,"window":"reset_peak; process; live_bytes; peak_bytes","policy":"counting","inner_backend":"system"}),
            ),
        ] {
            let mut payload =
                serde_json::json!({"timing":{"policy":"mimalloc","inner_backend":"mimalloc"}});
            payload[field] = value;
            let observations = read_case_observations(
                &path.with_extension("jsonl"),
                "group/case",
                &payload,
                AllocatorPolicy::Mimalloc,
            );
            let error = allocation
                .canonical(
                    "package:bench:",
                    &[],
                    AllocatorPolicy::Mimalloc,
                    &observations,
                )
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("guard/heap observation under an ordinary allocator policy"),
                "{field}: {error:#}"
            );
        }
    }

    #[test]
    fn candidate_requires_an_observation_file_and_a_complete_case_map() {
        let (_directory, path) = report(CANDIDATE_REPORT);
        let allocation = read_allocation(&path).unwrap();
        let missing = path.with_file_name("missing.jsonl");
        assert!(!missing.exists());
        let error = read_observations(&missing, AllocatorPolicy::Mimalloc).unwrap_err();
        assert!(format!("{error:#}").contains("read owner observations"));
        let empty = path.with_file_name("empty.jsonl");
        fs::write(&empty, "").unwrap();
        let observations = read_observations(&empty, AllocatorPolicy::Mimalloc).unwrap();
        assert!(observations.is_empty());
        let error = allocation
            .canonical(
                "package:bench:",
                &[],
                AllocatorPolicy::Mimalloc,
                &observations,
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("owner observation inventory does not match allocation cases")
        );
    }

    #[test]
    fn system_rejects_a_mimalloc_selection_observation() {
        let (_directory, path) = report(CANDIDATE_REPORT);
        let allocation = read_allocation(&path).unwrap();
        let observations = read_case_observations(
            &path.with_extension("jsonl"),
            "group/case",
            &serde_json::json!({"timing":{"policy":"mimalloc","inner_backend":"mimalloc"}}),
            AllocatorPolicy::System,
        );
        let error = allocation
            .canonical(
                "package:bench:",
                &[],
                AllocatorPolicy::System,
                &observations,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("allocator selection mismatch"),
            "{error:#}"
        );
    }

    #[test]
    fn duplicate_json_keys_reject_at_every_observation_depth() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("observations.jsonl");
        for (contents, key) in [
            (
                r#"{"identity":"case","observation":{"timing":{"policy":"system"},"timing":{"policy":"mimalloc"}}}"#,
                "timing",
            ),
            (
                r#"{"identity":"case","observation":{"timing":{"policy":"system","policy":"mimalloc","inner_backend":"mimalloc"}}}"#,
                "policy",
            ),
            (
                r#"{"identity":"case","observation":{"guard":{"status":"failed","status":"passed","policy":"alloc_disabler","inner_backend":"system","scope":"checked thread"}}}"#,
                "status",
            ),
            (
                r#"{"identity":"case","observation":{"nested":[{"child":{"status":"failed","status":"passed"}}]}}"#,
                "status",
            ),
            (
                r#"{"identity":"case","observation":{"timing":{"pol\u0069cy":"system","policy":"mimalloc"}}}"#,
                "policy",
            ),
            (
                r#"{"identity":"wrong","identity":"case","observation":{}}"#,
                "identity",
            ),
            (
                r#"{"identity":"case","observation":{},"ignored":{"tag":1,"tag":2}}"#,
                "tag",
            ),
        ] {
            fs::write(&path, contents).unwrap();
            let error = read_observations(&path, AllocatorPolicy::System).unwrap_err();
            let reason = format!("{error:#}");
            assert!(
                reason.contains("duplicate JSON object key") && reason.contains(key),
                "{reason}"
            );
        }
    }

    #[test]
    fn observation_payload_must_be_a_json_object() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("observations.jsonl");
        for payload in ["null", "true", "1", "\"text\"", "[]", "[{}]"] {
            fs::write(
                &path,
                format!(r#"{{"identity":"case","observation":{payload}}}"#),
            )
            .unwrap();
            let error = read_observations(&path, AllocatorPolicy::System).unwrap_err();
            assert!(
                format!("{error:#}").contains("expected a map"),
                "{payload}: {error:#}"
            );
        }
    }

    #[test]
    fn duplicate_owner_fields_cannot_replace_a_failed_observation() {
        let (_directory, path) = report("");
        fs::write(
            &path,
            concat!(
                "{\"identity\":\"case\",\"observation\":{\"timing\":{\"policy\":\"system\"}}}\n",
                "{\"identity\":\"case\",\"observation\":{\"timing\":{\"policy\":\"mimalloc\"}}}\n"
            ),
        )
        .unwrap();
        assert!(
            read_observations(&path, AllocatorPolicy::Mimalloc)
                .unwrap_err()
                .to_string()
                .contains("duplicate timing")
        );
    }

    #[test]
    fn callback_tail_observation_attaches_typed_fields_and_rejects_duplicates() {
        let (_dir, path) = report(CANDIDATE_REPORT);
        let allocation = read_allocation(&path).expect("allocation report");
        let tail = crate::callback_tail::sample_observation_json();
        let payload = serde_json::json!({"timing": {"policy": "mimalloc", "inner_backend": "mimalloc"}, "callback_tail": tail});
        let obs = read_case_observations(
            &path.with_extension("jsonl"),
            "group/case",
            &payload,
            AllocatorPolicy::Mimalloc,
        );
        let canonical = allocation
            .canonical("p:cand:", &[], AllocatorPolicy::Mimalloc, &obs)
            .expect("canonical report");
        let value = serde_json::to_value(canonical).expect("serialize");
        assert_eq!(
            value["cases"][0]["callback_tail"]["distribution"]["observation_count"],
            crate::consts::DEFAULT_MIN_OBSERVATIONS
        );
        assert!(value["cases"][0]["observations"]["callback_tail"].is_null());

        let obs_path = path.with_extension("jsonl");
        let rec =
            serde_json::json!({"identity": "group/case", "observation": {"callback_tail": tail}});
        fs::write(&obs_path, format!("{rec}\n{rec}\n")).expect("write dup");
        assert!(
            read_observations(&obs_path, AllocatorPolicy::System)
                .expect_err("duplicate callback_tail rejects")
                .to_string()
                .contains("duplicate callback_tail observation")
        );
    }
}
