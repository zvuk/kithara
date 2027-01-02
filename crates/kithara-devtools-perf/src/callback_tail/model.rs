use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::consts;

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LabProfileOutcome {
    Pass {
        attempt_id: String,
        duration_ms: u64,
        note: Option<String>,
    },
    Fail {
        attempt_id: String,
        duration_ms: u64,
        note: String,
    },
    Unavailable {
        attempt_id: String,
        duration_ms: u64,
        note: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExecutionScope {
    Hardware,
    Offline,
    PacedNull,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CollectionMethod {
    NativeUsdtDtrace,
    TracingFallback,
    Disabled,
    UnsupportedPlatform,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PcmCheckStatus {
    Passed,
    Failed,
    NotRun,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum DeviceCounterState {
    Unavailable { reason: String },
}

#[repr(u64)]
#[derive(Clone, Copy)]
pub(super) enum StreamErrorCode {
    DeviceNotAvailable = 1,
    StreamInvalidated = 2,
    Xrun = 3,
    BackendError = 4,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RawProbeEvent {
    pub(super) ts: u64,
    pub(super) op: u64,
    pub(super) args: [u64; consts::PROBE_PAYLOAD_ARGS],
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct CallbackGeometry {
    pub(super) frames: u64,
    pub(super) sample_rate: u32,
    pub(super) channels: u16,
    pub(super) format_code: u16,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(super) struct TailMetrics {
    pub(super) p50_cost_ratio: f64,
    pub(super) p95_cost_ratio: f64,
    pub(super) p99_cost_ratio: f64,
    pub(super) max_cost_ratio: f64,
    pub(super) p99_duration_ns: u64,
    pub(super) max_duration_ns: u64,
    pub(super) hard_misses: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct GeometryStratum {
    pub(super) geometry: CallbackGeometry,
    pub(super) format: String,
    pub(super) count: u64,
    pub(super) period_ns: f64,
    pub(super) max_subchunks: u64,
    pub(super) metrics: TailMetrics,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct InferredSchedulingEvidence {
    pub(super) arrival_samples: u64,
    pub(super) late_arrivals: u64,
    pub(super) max_arrival_lateness_ns: u64,
    pub(super) inferred_underflow_count: u64,
    pub(super) inferred_dropped_frames: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct DeviceErrorSummary {
    pub(super) total: u64,
    pub(super) xrun_notifications: u64,
    pub(super) device_not_available: u64,
    pub(super) stream_invalidated: u64,
    pub(super) backend_error: u64,
    pub(super) other: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct CollectionLoss {
    pub(super) unmatched_begins: u64,
    pub(super) unmatched_ends: u64,
    pub(super) sequence_gaps: u64,
    pub(super) geometry_mismatches: u64,
    pub(super) clock_regressions: u64,
    pub(super) capacity_dropped: u64,
    pub(super) stream_table_overflows: u64,
    pub(super) recorder_drops: u64,
}

impl CollectionLoss {
    pub(super) const fn total(&self) -> u64 {
        self.unmatched_begins
            + self.unmatched_ends
            + self.sequence_gaps
            + self.geometry_mismatches
            + self.clock_regressions
            + self.capacity_dropped
            + self.stream_table_overflows
            + self.recorder_drops
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(super) struct TailDistribution {
    pub(super) observation_count: u64,
    pub(super) metrics: Option<TailMetrics>,
    pub(super) max_missed_callback_ns: Option<u64>,
    pub(super) max_missed_period_ns: Option<f64>,
    pub(super) strata: Vec<GeometryStratum>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) struct WorkloadIdentity {
    pub(super) pcm_checks: &'static str,
    pub(super) probe_binary: &'static str,
    pub(super) profile: &'static str,
    pub(super) scenario: &'static str,
    pub(super) duration_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) struct BuildIdentity {
    pub(super) features: &'static [&'static str],
    pub(super) binary: &'static str,
    pub(super) package: &'static str,
    pub(super) profile: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) struct ExecutionTopology {
    pub(super) separate_scopes: &'static [&'static str],
    pub(super) callback_scope: &'static str,
    pub(super) session_thread: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) struct InstrumentationOverhead {
    pub(super) mechanism: &'static str,
    pub(super) note: &'static str,
    pub(super) includes_probe_trap_cost: bool,
    pub(super) off_rt_registration: bool,
    pub(super) rtsan_permit_masking: bool,
    pub(super) tracing_fallback: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(super) struct PcmEvidence {
    pub(super) peak: f32,
    pub(super) sample_rate: u32,
    pub(super) clipped: u64,
    pub(super) frames: u64,
    pub(super) non_finite: u64,
}

impl PcmEvidence {
    pub(super) fn is_consistent(self) -> bool {
        self.sample_rate > 0
            && self.frames > 0
            && self.non_finite == 0
            && self.clipped == 0
            && self.peak.is_finite()
            && self.peak > consts::PROFILE_PCM_MIN_PEAK
            && self.peak <= consts::PROFILE_PCM_MAX_PEAK
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct CollectionProvenance {
    pub(super) commit: String,
    pub(super) dirty: bool,
    pub(super) host_target: String,
    pub(super) backend: &'static str,
    pub(super) device: Option<String>,
    pub(super) device_available: bool,
    pub(super) execution_scope: ExecutionScope,
    pub(super) collection_method: CollectionMethod,
    pub(super) producer_enabled: bool,
    pub(super) workload: WorkloadIdentity,
    pub(super) build: BuildIdentity,
    pub(super) topology: ExecutionTopology,
    pub(super) instrumentation_overhead: InstrumentationOverhead,
    pub(super) scope_note: &'static str,
    pub(super) pcm_check: PcmCheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) collector_error: Option<String>,
    pub(super) unqualified_scopes: &'static [&'static str],
}

impl CollectionProvenance {
    pub(super) fn control() -> Self {
        let mut p = Self::native(consts::CONTROL_COMMIT, false, "macos/aarch64/ctrl".into());
        p.device = Some("control-coreaudio-output".into());
        (p.device_available, p.pcm_check) = (true, PcmCheckStatus::Passed);
        p
    }

    pub(super) fn native(commit: &str, dirty: bool, host_target: String) -> Self {
        Self {
            commit: commit.into(),
            dirty,
            host_target,
            backend: "cpal/coreaudio",
            device: None,
            device_available: false,
            execution_scope: ExecutionScope::Hardware,
            collection_method: CollectionMethod::NativeUsdtDtrace,
            producer_enabled: true,
            workload: WorkloadIdentity {
                pcm_checks: consts::PROFILE_PCM_CHECKS,
                probe_binary: consts::PROBE_BIN_NAME,
                profile: consts::PROFILE_WORKLOAD_NAME,
                scenario: consts::PROFILE_SCENARIO,
                duration_ms: consts::PROFILE_DURATION_MS,
            },
            build: BuildIdentity {
                features: consts::PROFILE_BUILD_FEATURES,
                binary: consts::PROBE_BIN_NAME,
                package: consts::PROFILE_BUILD_PACKAGE,
                profile: consts::PROFILE_BUILD_PROFILE,
            },
            topology: ExecutionTopology {
                separate_scopes: consts::PROFILE_TOPOLOGY_SEPARATE_SCOPES,
                callback_scope: consts::PROFILE_TOPOLOGY_CALLBACK_SCOPE,
                session_thread: consts::PROFILE_TOPOLOGY_SESSION_THREAD,
            },
            instrumentation_overhead: InstrumentationOverhead {
                mechanism: consts::PROFILE_OVERHEAD_MECHANISM,
                note: consts::PROFILE_OVERHEAD_NOTE,
                includes_probe_trap_cost: true,
                off_rt_registration: true,
                rtsan_permit_masking: false,
                tracing_fallback: false,
            },
            scope_note: "outer CPAL CoreAudio callback (all,usdt); off-RT waits excluded; macOS DTrace USDT (includes trap cost)",
            pcm_check: PcmCheckStatus::NotRun,
            collector_error: None,
            unqualified_scopes: &[
                "linux",
                "windows",
                "ios",
                "android",
                "wasm",
                "offline",
                "paced_null",
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VerdictStatus {
    Pass,
    Fail,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VerdictReason {
    Passed,
    OfflineScopeCannotQualifyHardware,
    UnsupportedPlatform,
    TracingFallbackForbidden,
    NativeCollectionUnavailable,
    CollectorExecutionFailed,
    HardwareDeviceUnavailable,
    NoEnabledCallbackRecords,
    InsufficientObservations,
    ObservationIntegrityLoss,
    PcmCheckFailed,
    DeviceReportedErrors,
    HardDeadlineMiss,
    P99HeadroomExceeded,
}

impl VerdictReason {
    pub(super) const fn status(self) -> VerdictStatus {
        match self {
            Self::Passed => VerdictStatus::Pass,
            Self::UnsupportedPlatform
            | Self::NativeCollectionUnavailable
            | Self::HardwareDeviceUnavailable
            | Self::NoEnabledCallbackRecords => VerdictStatus::Unavailable,
            _ => VerdictStatus::Fail,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct HeadroomVerdict {
    pub(super) status: VerdictStatus,
    pub(super) reason: VerdictReason,
    pub(super) detail: String,
    pub(super) max_p99_cost_ratio: f64,
    pub(super) max_hard_misses: u64,
    pub(super) min_observations: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CallbackTailObservation {
    pub(super) schema_version: u32,
    pub(super) execution_scope: ExecutionScope,
    pub(super) collection_method: CollectionMethod,
    pub(super) distribution: TailDistribution,
    pub(super) inferred_scheduling: InferredSchedulingEvidence,
    pub(super) device_errors: DeviceErrorSummary,
    pub(super) device_xrun_counter: DeviceCounterState,
    pub(super) loss: CollectionLoss,
    pub(super) verdict: HeadroomVerdict,
}

impl CallbackTailObservation {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == consts::REPORT_SCHEMA_VERSION,
            "unsupported schema {}",
            self.schema_version
        );
        let lim = self.verdict.max_p99_cost_ratio;
        ensure!(lim.is_finite() && lim > 0.0, "invalid limit");
        if let Some(m) = &self.distribution.metrics {
            for r in [
                m.p50_cost_ratio,
                m.p95_cost_ratio,
                m.p99_cost_ratio,
                m.max_cost_ratio,
            ] {
                ensure!(r.is_finite() && r >= 0.0, "invalid cost ratio");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct CallbackTailReport {
    pub(super) attempt_id: String,
    pub(super) started_unix_ms: u64,
    pub(super) finished_unix_ms: u64,
    pub(super) provenance: CollectionProvenance,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pcm_evidence: Option<PcmEvidence>,
    pub(super) collector_diagnostics: Vec<String>,
    #[serde(flatten)]
    pub(super) observation: CallbackTailObservation,
}
