use std::time::Duration;

/// Hands the run's repeat count to a lane that performs its own repeats.
pub(crate) const REPEATS_ENV: &str = "KITHARA_STRESS_REPEATS";

#[cfg(test)]
pub(crate) const VIOLATION: &str = "\
==2534==ERROR: RealtimeSanitizer: unsafe-library-call
Intercepted call to real-time unsafe function `malloc` in real-time context!
    #0 0x5628d3a1b2c0 in malloc (/opt/bin/suite_stress+0x1042c0)
    #1 0x5628d3c11f30 in kithara_audio::renderer::mix crates/kithara-audio/src/renderer/mix.rs:214:23
";

#[cfg(test)]
pub(crate) const REPEATS_RECORD_ENV: &str = "DEVTOOLS_STRESS_REPEATS_RECORD";

#[cfg(test)]
pub(crate) const SUITE: &str = "kithara-integration-tests::rtsan";

#[cfg(test)]
pub(crate) const CASE: &str = "audio::mix_tap";

/// The environment variable every `cargo` invocation reads to decide where it
/// builds, and the one a stress run cannot afford to inherit.
pub(crate) const TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

pub(crate) const MANIFEST_READ_LIMIT: u64 = 1_048_577;
pub(crate) const MANIFEST_SCHEMA: u32 = 6;

#[cfg(test)]
pub(crate) const CONTROLLER_SHA: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[cfg(test)]
pub(crate) const SUBJECT_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Caps queued output at 128 `KiB`; full queues apply backpressure to readers.
pub(crate) const CHANNEL_DEPTH: usize = 8;

/// Bounds reader-failure detection latency while the sibling stream is idle.
pub(crate) const READER_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Amortizes reads without accumulating a complete stress log in memory.
pub(crate) const READ_BUFFER_BYTES: usize = 16 * 1024;

#[cfg(test)]
pub(crate) const OUTPUT_CHILD_ENV: &str = "DEVTOOLS_STRESS_OUTPUT_CHILD";

#[cfg(test)]
pub(crate) const CHILD_COMPLETION_FILE: &str = "DEVTOOLS_STRESS_OUTPUT_COMPLETION_FILE";

#[cfg(test)]
pub(crate) const CHILD_ENV_VALUE: &str = "emit";

#[cfg(test)]
pub(crate) const BLOCK_CHILD_ENV_VALUE: &str = "emit-then-block";

#[cfg(test)]
pub(crate) const OUTPUT_CHILD_EXIT_CODE: i32 = 23;

#[cfg(test)]
pub(crate) const OUTPUT_STDERR_MARKER: &[u8] = b"stress-output-stderr-marker\n";

#[cfg(test)]
pub(crate) const OUTPUT_STDOUT_MARKER: &[u8] = b"stress-output-stdout-marker\n";

pub(crate) const SCHEMA: &str = "devtools.pressure.v2";

pub(crate) const CGROUP_METRICS: &[(&str, &str)] = &[
    ("cgroup.cpu.stat", "cpu.stat"),
    ("cgroup.cpu.pressure", "cpu.pressure"),
    ("cgroup.memory.current", "memory.current"),
    ("cgroup.memory.peak", "memory.peak"),
    ("cgroup.memory.events", "memory.events"),
    ("cgroup.memory.pressure", "memory.pressure"),
    ("cgroup.io.stat", "io.stat"),
    ("cgroup.io.pressure", "io.pressure"),
    ("cgroup.pids.current", "pids.current"),
    ("cgroup.pids.events", "pids.events"),
    ("cgroup.cpuset.cpus.effective", "cpuset.cpus.effective"),
];

pub(crate) const MAX_METRIC_BYTES: usize = 32 * 1_024;
pub(crate) const MAX_METRIC_READ_BYTES: u64 = 32 * 1_024 + 1;
pub(crate) const MAX_RECORD_BYTES: usize = 1_048_576;
pub(crate) const MAX_RECOVERY_BYTES: u64 = 2 * 1_048_576 + 2;

pub(crate) const MEMINFO_FIELDS: &[&str] = &[
    "MemTotal",
    "MemFree",
    "MemAvailable",
    "Buffers",
    "Cached",
    "SwapTotal",
    "SwapFree",
];

pub(crate) const PROC_METRICS: &[(&str, &str)] = &[
    ("proc.pressure.cpu", "pressure/cpu"),
    ("proc.pressure.memory", "pressure/memory"),
    ("proc.pressure.io", "pressure/io"),
];

pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
pub(crate) const CGROUP_ROOT: &str = "/sys/fs/cgroup";
pub(crate) const PROC_ROOT: &str = "/proc";

#[cfg(test)]
pub(crate) const ENGINE_COUNTERS: &str = "virtual_now_ns=86410020000000 active=1 active_async=0 real_io=0 pace_anchor=none yielders=0 advances=812 advance_blocked=419033 advance_no_deadline=0 advance_yield_releases=7 advance_paced_wait=0";

#[cfg(test)]
pub(crate) const STEADY: &str =
    "2026-08-16T01:23:45.700000Z INFO kithara_play::session: playback completed frames=220500";

pub(crate) const MAX_ENVELOPE_BYTES: u64 = 4 * 1_024 * 1_024;
pub(crate) const MAX_ENVELOPE_DIRECTORY_ENTRIES: usize = 100_000;
pub(crate) const EVIDENCE_LINE_BYTES: usize = 64 * 1_024;
pub(crate) const PRESSURE_LINE_BYTES: usize = 1_048_576;

pub(crate) const ATTEMPT_MARKER: &str = "[kithara_stress] attempt ";

#[cfg(test)]
pub(crate) const UNSAFE_CALL: &str = "\
==2534==ERROR: RealtimeSanitizer: unsafe-library-call
Intercepted call to real-time unsafe function `malloc` in real-time context!
    #0 0x5628d3a1b2c0 in malloc (/opt/bin/suite_light+0x1042c0)
    #1 0x5628d3b0e1a4 in alloc::alloc::alloc /rustc/abc/library/alloc/src/alloc.rs:100:9
    #2 0x5628d3c11f30 in kithara_audio::renderer::mix crates/kithara-audio/src/renderer/mix.rs:214:23

test kithara_play::rt_metrics::a_healthy_track_reports_no_trouble ... ok
";

#[cfg(test)]
pub(crate) const BLOCKING_CALL: &str = "\
==2534==ERROR: RealtimeSanitizer: blocking-call
Call to blocking function `pthread_mutex_lock` in real-time context!
    #0 0x5628d3a1b2c0 in pthread_mutex_lock (/opt/bin/suite_light+0x1042c0)
    #1 0x5628d3c11f30 in kithara_audio::renderer::slot crates/kithara-audio/src/renderer/slot.rs:88:9
";

pub(crate) const PERCENT_SCALE: usize = 100;
pub(crate) const MAX_LANE_LOG_BYTES: u64 = 512 * 1_024 * 1_024;

#[cfg(test)]
pub(crate) const PASSED_JUNIT: &str = r#"<testsuites uuid="run" timestamp="2026-08-13T12:00:00Z">
  <testsuite name="demo::tests@stress-0">
    <testcase name="seek" classname="demo::tests" time="0.1" timestamp="2026-08-13T12:00:00Z"/>
  </testsuite>
</testsuites>"#;
