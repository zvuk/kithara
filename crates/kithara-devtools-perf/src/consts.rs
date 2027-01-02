use std::time::Duration;

pub(crate) const fn operation_id(name: &str) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let bytes = name.as_bytes();
    let (mut hash, mut i) = (FNV_OFFSET_BASIS, 0);
    while i < bytes.len() {
        hash = (hash ^ u64::from_le_bytes([bytes[i], 0, 0, 0, 0, 0, 0, 0])).wrapping_mul(FNV_PRIME);
        i += 1;
    }
    hash
}

pub(crate) const OP_OUTPUT_CALLBACK_BEGIN: u64 =
    operation_id("kithara_host::session::native_engine::cpal::output_callback_begin");
pub(crate) const OP_OUTPUT_CALLBACK_END: u64 =
    operation_id("kithara_host::session::native_engine::cpal::output_callback_end");
pub(crate) const OP_OUTPUT_STREAM_ERROR: u64 =
    operation_id("kithara_host::session::native_engine::cpal::output_stream_error");
pub(crate) const CALLBACK_GEOMETRY_CHANNELS_SHIFT: u32 = 16;
pub(crate) const CALLBACK_GEOMETRY_FORMAT_MASK: u64 = 0xffff;
pub(crate) const CALLBACK_END_SUBCHUNKS_SHIFT: u32 = 32;
pub(crate) const CALLBACK_FLAG_INFERRED_UNDERFLOW: u64 = 1;
pub(crate) const NANOS_PER_SECOND: f64 = 1_000_000_000.0;
pub(crate) const NANOS_PER_SECOND_U128: u128 = 1_000_000_000;
pub(crate) const TWO_POW_32: f64 = 4_294_967_296.0;
pub(crate) const DEFAULT_MAX_INTERVALS: usize = 65_536;
pub(crate) const DEFAULT_MAX_OPEN_STREAMS: usize = 16;
pub(crate) const DEFAULT_MAX_P99_COST_RATIO: f64 = 0.5;
pub(crate) const DEFAULT_MAX_HARD_MISSES: u64 = 0;
pub(crate) const DEFAULT_MIN_OBSERVATIONS: u64 = 32;
pub(crate) const PROBE_BIN_NAME: &str = "callback_tail_probe";
pub(crate) const PROBE_EXIT_PCM_FAILED: i32 = 1;
pub(crate) const PROBE_EXIT_UNAVAILABLE: i32 = 2;
pub(crate) const PROFILE_WORKLOAD_NAME: &str = "audio-callback-tails";
pub(crate) const PROFILE_SCENARIO: &str = "realtime-device-metronome";
pub(crate) const PROFILE_DURATION_MS: u64 = 1_500;
pub(crate) const PROFILE_PCM_MIN_PEAK: f32 = 1e-4;
pub(crate) const PROFILE_PCM_MAX_PEAK: f32 = 1.05;
pub(crate) const PROFILE_PCM_CHECKS: &str =
    "non-empty, finite, unclipped, peak in (1e-4, 1.05], finite RMS";
pub(crate) const MAX_EVENT_LOG_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_PARSED_EVENTS: usize = (DEFAULT_MAX_INTERVALS * 2) + DEFAULT_MAX_OPEN_STREAMS;
pub(crate) const PROFILE_BUILD_PROFILE: &str = "release";
pub(crate) const PROFILE_BUILD_PACKAGE: &str = "kithara-integration-tests";
pub(crate) const PROFILE_BUILD_FEATURES: &[&str] = &["all", "usdt"];
pub(crate) const PROFILE_TOPOLOGY_SESSION_THREAD: &str = "host-deck-session";
pub(crate) const PROFILE_TOPOLOGY_CALLBACK_SCOPE: &str =
    "outer CPAL CoreAudio callback (entry through final sample conversion)";
pub(crate) const PROFILE_TOPOLOGY_SEPARATE_SCOPES: &[&str] = &[
    "source_wait",
    "worker_busy",
    "process_thread_budget",
    "offline_render",
    "mobile_runtime_inventory",
];
pub(crate) const PROFILE_OVERHEAD_MECHANISM: &str = "macos-dtrace-usdt-raw-fire_5";
pub(crate) const PROFILE_OVERHEAD_NOTE: &str = "raw USDT trap cost is included in measured callback durations; never mix instrumented and uninstrumented runs";
pub(crate) const DTRACE_RECORDER_ERRORS: &[&str] = &[
    "error on enabled probe ID",
    "failed to establish drop handler",
    "failed to initialize dtrace",
    "invalid probe specifier",
    "processing aborted",
    "requires additional privileges",
];
pub(crate) const PERCENTILE_P50: (usize, usize) = (50, 100);
pub(crate) const PERCENTILE_P95: (usize, usize) = (95, 100);
pub(crate) const PERCENTILE_P99: (usize, usize) = (99, 100);
pub(crate) const REPORT_SCHEMA_VERSION: u32 = 1;
pub(crate) const CLOCK_TEST_MARKER: &str = "\0KITHARA_CLOCK_TEST\0";
pub(crate) const DTRACE_PREFIX: &str = "KTH_CB";
pub(crate) const DTRACE_FIELD_COUNT: usize = 7;
pub(crate) const PROBE_PAYLOAD_ARGS: usize = 5;
pub(crate) const CONTROL_RATE: u64 = 48_000;
pub(crate) const CONTROL_FRAMES: u64 = 512;
pub(crate) const CONTROL_VAR_FRAMES: u64 = 256;
pub(crate) const CONTROL_SMALL_FRAMES: u64 = 128;
pub(crate) const CONTROL_CHANNELS: u64 = 2;
pub(crate) const CONTROL_STEP_NS: u64 = 15_000_000;
pub(crate) const CONTROL_FAST_NS: u64 = 500_000;
pub(crate) const CONTROL_LATE_NS: u64 = 7_500_000;
pub(crate) const CONTROL_MISS_NS: u64 = 12_000_000;
pub(crate) const CONTROL_SUBCHUNKS: u64 = 4;
pub(crate) const CONTROL_RECORDER_DROPS: u64 = 2;
pub(crate) const CONTROL_FORMAT_CODE: u64 = 3;
pub(crate) const CONTROL_SMALL_STRIDE: u64 = 3;
pub(crate) const CONTROL_VAR_STRIDE: u64 = 2;
pub(crate) const CONTROL_VERDICT_COUNT: usize = 6;
pub(crate) const CONTROL_COMMIT: &str = "0000000000000000000000000000000000000000";
pub(crate) const FORMAT_NAMES: [&str; 11] = [
    "unknown", "f32", "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "f64",
];

pub(crate) const RTSAN_TEST_MODULE: &str = "session::native_engine::cpal::tests::";
pub(crate) const RTSAN_HOST_PACKAGE: &str = "kithara-host";
pub(crate) const RTSAN_HOST_TARGET_NAME: &str = "kithara_host";
pub(crate) const RTSAN_HOST_USDT_FEATURE: &str = "kithara-host/usdt";
pub(crate) const RTSAN_DOF_SECTION: &str = "sectname __dof_kithara";
pub(crate) const RTSAN_ADMITTED_RATE: u64 = 48_000;
pub(crate) const RTSAN_ADMITTED_CHANNELS: u64 = 2;
pub(crate) const RTSAN_FORMAT_F32: u64 = 1;
pub(crate) const RTSAN_FORMAT_I16: u64 = 3;

pub(crate) const RTSAN_BUILD_TIMEOUT: Duration = Duration::from_secs(1_800);
pub(crate) const RTSAN_LIST_TIMEOUT: Duration = Duration::from_secs(900);
pub(crate) const RTSAN_RUN_TIMEOUT: Duration = Duration::from_secs(1_800);
pub(crate) const RTSAN_PROBE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const RTSAN_COLLECT_TIMEOUT: Duration = Duration::from_secs(900);
pub(crate) const RTSAN_SILENT_TEST: &str =
    "a_registered_emitter_publishes_no_record_without_an_invocation";
pub(crate) const RTSAN_NO_REGISTRATION_TEST: &str =
    "an_unsupported_pause_disables_pausing_for_the_stream";
