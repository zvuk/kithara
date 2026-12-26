use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

pub(crate) use xtask::ci::cache_report::INPUT_LIMIT as CACHE_EVIDENCE_INPUT_LIMIT;

pub(crate) const INPUT_BYTES: usize = 32 * 1024 * 1024;

pub(crate) const DRAFT_FLAG: &str = "--draft";
pub(crate) const REST_OF_DRAFT_FLAG: &str = "--rest-of-draft";

/// Set on a ready check after its draft passed the same merge.
pub(crate) const QUARANTINE_REUSED_ENV: &str = "KITHARA_QUARANTINE_REUSED";
/// Set on a ready verification that follows its draft: a GitLab regular
/// expression naming the jobs that draft ran with success.
pub(crate) const QUARANTINE_DRAFT_JOBS_ENV: &str = "KITHARA_QUARANTINE_DRAFT_JOBS";
/// Jobs that still require execution, encoded as a GitLab job-name expression.
pub(crate) const QUARANTINE_JOBS_ENV: &str = "KITHARA_QUARANTINE_JOBS";

pub(crate) const WINDOWS_DIAGNOSTIC_REPORTS: usize = 64;
pub(crate) const WINDOWS_DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const WINDOWS_DIAGNOSTIC_OUTPUT_BYTES: usize = 64 * 1024;
#[cfg(windows)]
pub(crate) const WINDOWS_REPARSE_POINT: u32 = 0x400;

pub(crate) const WINDOWS_DIAGNOSTIC_SYSTEM: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
[ordered]@{
  Drives = @(Get-PSDrive -PSProvider FileSystem | Select-Object Name, Used, Free)
  Memory = Get-CimInstance Win32_OperatingSystem | Select-Object TotalVisibleMemorySize, FreePhysicalMemory, TotalVirtualMemorySize, FreeVirtualMemory
  Processors = @(Get-CimInstance Win32_Processor | Select-Object Name, NumberOfCores, NumberOfLogicalProcessors)
  Processes = @(Get-Process | Sort-Object WorkingSet64 -Descending | Select-Object -First 16 ProcessName, Id, CPU, WorkingSet64)
} | ConvertTo-Json -Depth 4
"#;

/// The pinned nightly parts used by formatting, lint and WASM builds.
pub(crate) const NIGHTLY_PARTS: [&str; 4] = [
    "rustfmt",
    "clippy",
    "rust-src",
    "rust-std-wasm32-unknown-unknown",
];

pub(crate) const WASM_TEST_ARGS: &[&str] = &[
    "test",
    "--profile",
    "test-release",
    "--target",
    "wasm32-unknown-unknown",
    "-Z",
    "build-std=std,panic_abort,core,alloc",
    "-Z",
    "build-std-features=optimize_for_size",
];

/// Minimal `wasm-bindgen-test` binaries for the runner protocol test.
pub(crate) const WASM_RUNNER_FIXTURES: &[&str] = &[
    "-p",
    "kithara-wasm-runner-fixture",
    "--test",
    "browser",
    "--test",
    "worker",
];
pub(crate) const WASM_RUNNER_FIXTURE_VARIABLES: &[(&str, &str)] = &[
    ("browser", "KITHARA_WASM_RUNNER_FIXTURE_BROWSER"),
    ("worker", "KITHARA_WASM_RUNNER_FIXTURE_WORKER"),
];
pub(crate) const WASM_RUNNER_PROTOCOL_TEST: &[&str] = &[
    "test",
    "-p",
    "kithara-wasm-test-runner",
    "--test",
    "protocol",
];

pub(crate) const WASM_ENCODER_TEST: &[&str] = &[
    "-p",
    "kithara-encode",
    "--no-default-features",
    "--features",
    "client-reqwest,tls-rustls",
    "--test",
    "session",
];

pub(crate) const WASM_PLATFORM_MAIN_THREAD_TEST: &[&str] =
    &["-p", "kithara-platform", "--test", "wasm_main_thread"];

pub(crate) const WASM_OBSERVER_TEST: &[&str] = &[
    "-p",
    "kithara-ffi",
    "--test",
    "web-observer",
    "--test",
    "web-bootstrap",
    "--no-default-features",
    "--features",
    "wasm",
];

pub(crate) const WASM_LAYOUT_TEST: &[&str] = &[
    "-p",
    "kithara-dsp",
    "--test",
    "layout",
    "--features",
    "spectrum",
];

pub(crate) const WASM_ANALYSIS_TEST: &[&str] = &[
    "-p",
    "kithara-ffi-web-analysis-tests",
    "--features",
    "browser",
    "--test",
    "web-analysis",
];

pub(crate) const WASM_INTEGRATION_TEST: &[&str] = &[
    "-p",
    "kithara-ffi-web-tests",
    "-p",
    "kithara-integration-tests",
    "--no-default-features",
    "--features",
    "kithara-integration-tests/wasm",
    "--test",
    "ffi_web",
    "--test",
    "suite_heavy",
];

pub(crate) const WASM_LIVE_GRAPH_TEST: &[&str] = &[
    "-p",
    "kithara-integration-tests",
    "--no-default-features",
    "--features",
    "kithara-integration-tests/wasm",
    "--test",
    "suite_live_web_audio",
];

pub(crate) const WASM_WEBCODECS_TEST: &[&str] = &[
    "-p",
    "kithara-decode",
    "--no-default-features",
    "--features",
    "symphonia,webcodecs,client-reqwest,tls-rustls",
    "--test",
    "webcodecs_browser",
];

pub(crate) const PATCH_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const PATCH_OPERATIONS: usize = 4096;
pub(crate) const PATH_BYTES: usize = 4096;

#[cfg(test)]
pub(crate) const OVERRIDE_ENV: &str = "KITHARA_AGENT_ALLOW_DESTRUCTIVE_GIT";

/// Android target triples paired with ABI names.
pub(crate) const RUST_TARGETS: &[(&str, &str)] = &[
    ("aarch64-linux-android", "arm64-v8a"),
    ("x86_64-linux-android", "x86_64"),
];

pub(crate) const ATTACH_POLL: Duration = Duration::from_millis(500);
pub(crate) const ATTACH_DEADLINE: Duration = Duration::from_secs(180);
pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const EMULATOR: &str = "the emulator this run booted";
pub(crate) const ORIGIN_PROBE: Duration = Duration::from_secs(5);
pub(crate) const PACKAGE: &str = "com.kithara.nativetest";

#[cfg(test)]
pub(crate) const ASSETS_LIB: &str = r#""kithara-assets": {
        "binary-id": "kithara-assets",
        "binary-name": "kithara_assets",
        "kind": "lib",
        "binary-path": "/deps/kithara_assets-1",
        "build-platform": "target"
    }"#;

#[cfg(test)]
pub(crate) const ASSETS_TEST: &str = r#""kithara-assets::crash_recovery": {
        "binary-id": "kithara-assets::crash_recovery",
        "binary-name": "crash_recovery",
        "kind": "test",
        "binary-path": "/deps/crash_recovery-2",
        "build-platform": "target"
    }"#;

#[cfg(test)]
pub(crate) const MACROS_PROC: &str = r#""kithara-test-macros": {
        "binary-id": "kithara-test-macros",
        "binary-name": "kithara_test_macros",
        "kind": "proc-macro",
        "binary-path": "/deps/kithara_test_macros-3",
        "build-platform": "host"
    }"#;

#[cfg(test)]
pub(crate) const DEVTOOLS_LIB: &str = r#""kithara-devtools": {
        "binary-id": "kithara-devtools",
        "binary-name": "kithara_devtools",
        "kind": "lib",
        "binary-path": "/deps/kithara_devtools-4",
        "build-platform": "host"
    }"#;

#[cfg(test)]
pub(crate) const INTEGRATION_LIB: &str = r#""kithara-integration-tests": {
        "binary-id": "kithara-integration-tests",
        "binary-name": "kithara_integration_tests",
        "kind": "lib",
        "binary-path": "/deps/kithara_integration_tests-5",
        "build-platform": "target"
    }"#;

pub(crate) const TRANSPORT_INSTALL: &str = "Java_com_kithara_net_NativeHttpTransport_install";

#[cfg(test)]
pub(crate) const RENDER: &str = "com.kithara.OfflineCaptureTest#rendersCleanWav";

/// `panic=immediate-abort` drops `core::fmt` panic code from each slice.
/// Omit `embed-bitcode=no`: fat LTO in `build_slice_staticlib` needs rlib bitcode.
pub(crate) const RELEASE_RUSTFLAGS: &[&str] =
    &["-Z", "unstable-options", "-C", "panic=immediate-abort"];

/// Targets per `*.xcframework` slice; universal slices use `lipo -create`.
pub(crate) const SLICE_TARGETS: &[(&str, &[&str])] = &[
    ("ios-arm64", &["aarch64-apple-ios"]),
    (IOS_SIMULATOR_SLICE, &[IOS_SIMULATOR_TARGET]),
    (
        "macos-arm64_x86_64",
        &["aarch64-apple-darwin", "x86_64-apple-darwin"],
    ),
];

/// Nightly enables `[unstable] build-std` in `crates/kithara-ffi/.cargo/config.toml`.
pub(crate) const RELEASE_CARGO_ARGS: &[&str] = &["+nightly"];

pub(crate) const MACOS_APP_ARCHIVE: &str = "Kithara-macos-universal.zip";
pub(crate) const MACOS_APP_MINIMUM_OS: &str = "13.0";
pub(crate) const MACOS_APP_TARGETS: [&str; 2] = ["aarch64-apple-darwin", "x86_64-apple-darwin"];

pub(crate) const XCFRAMEWORK_SLICES: &[&str] =
    &["ios-arm64", IOS_SIMULATOR_SLICE, "macos-arm64_x86_64"];

pub(crate) const IOS_SIMULATOR_SLICE: &str = "ios-arm64-simulator";

pub(crate) const CORE_SIMULATOR_SIMCTL: &str =
    "/Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/bin/simctl";

pub(crate) const IOS_SIMULATOR_TARGET: &str = "aarch64-apple-ios-sim";

pub(crate) const CHILD_POLL: Duration = Duration::from_millis(20);

/// Wait after SIGKILL for a child to exit.
pub(crate) const GRACE: Duration = Duration::from_secs(10);

pub(crate) const STATUS_CONTEXT: &str = "kithara/gitlab-verification";
pub(crate) const EPOCH: &str = "1970-01-01T00:00:00Z";

/// Clock lanes that a Ready pull request can narrow.
pub(crate) const READY_CLOCK_LANES: &[&str] =
    &["linux-test-real-clock", "linux-test-simulated-clock"];

/// Shared type owners whose change reaches every product suite.
pub(crate) const SHARED_OWNERS: &[&str] = &["kithara-stream", "kithara-signal"];

/// Files outside every workspace member that every member builds with. A
/// change to one reaches every member, whichever side of a merge made it.
pub(crate) const WORKSPACE_INPUTS: &[&str] = &["Cargo.toml", "Cargo.lock", ".cargo/"];

pub(crate) const GLOBAL_CI_INPUTS: &[&str] = &[
    ".github/",
    ".gitlab-ci.yml",
    ".gitlab/",
    ".config/",
    "ci/",
    "clippy.toml",
    "deny.toml",
    "docker/",
    "justfile",
    "rustfmt.toml",
    "sgconfig.yml",
    "xtask/",
];

/// Executor code checked by its own lanes, not product suites.
pub(crate) const CI_ORCHESTRATION_INPUTS: &[&str] = &["xtask/src/ci/"];

pub(crate) const CARGO_MANIFEST: &str = "Cargo.toml";

#[cfg(test)]
pub(crate) const CURRENT_BASE: &str = "04fcb5a0a1978c3d1f0e2b3a4c5d6e7f80910111";

#[cfg(test)]
pub(crate) const OLDER_BASE: &str = "418167884f6c2e1d3a4b5c6d7e8f90a1b2c3d4e5";

#[cfg(test)]
pub(crate) const PULL_HEAD: &str = "8a4e697a770d5e6f8091a2b3c4d5e6f708192a3b";

#[cfg(test)]
pub(crate) const RETIRED_HEAD: &str = "6cd1433327cd8f9e0a1b2c3d4e5f60718293a4b5";

#[cfg(test)]
pub(crate) const STATUS_BASE: &str = "0123456789abcdef0123456789abcdef01234567";

#[cfg(test)]
pub(crate) const STATUS_OLD_BASE: &str = "89abcdef0123456789abcdef0123456789abcdef";

#[cfg(test)]
pub(crate) const STATUS_URL: &str = "https://gitlab.example/team/audio/-/pipelines/42";

// Two cleanup intervals; live helpers refresh every 30s.
pub(crate) const HEARTBEAT_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// Host-supplied bucket endpoint and credential keys.
pub(crate) const CACHE_HOST_KEYS: [&str; 4] = [
    "SCCACHE_BUCKET",
    "SCCACHE_ENDPOINT",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
];

pub(crate) const CACHE_REGION: &str = "us-east-1";

/// Keeps sccache objects apart from snapshot layers for separate retention.
pub(crate) const SCCACHE_PREFIX: &str = "sccache";

pub(crate) const KACHE_PREFIX: &str = "kache";

/// Idle exit timeout for a job's kache daemon.
pub(crate) const KACHE_DAEMON_IDLE_SECS: i64 = 600;

pub(crate) const LANE_CONFIG_DIR: &str = "/etc/kithara-ci";

/// Mac host profile path read through `KITHARA_CI_HOST_CONFIG`.
pub(crate) const MAC_CONFIG_PATH: &str = "/etc/kithara-ci/mac-host.toml";

pub(crate) const PINS_PATH: &str = ".config/ci-pins.toml";

pub(crate) const CACHE_COMPOSE_FILE: &str = "docker/ci-cache.compose.yml";

/// Local image tag declared by [`CACHE_COMPOSE_FILE`] for the shared cache
/// service. Cleanup and installed service policy protect the cache image even
/// without a repository checkout.
pub(crate) const CACHE_SERVICE_IMAGE: &str = "kithara-ci-cache:local";

pub(crate) const CACHE_STORE_URL: &str = "http://127.0.0.1:9000";

pub(crate) const CACHE_READY_REQUEST: Duration = Duration::from_secs(2);

pub(crate) const CACHE_READY_POLL: Duration = Duration::from_millis(250);

/// Loopback-only audit listener; trusts deliveries because jobs cannot reach it.
pub(crate) const EVICT_LISTEN: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9180);

/// Evictor metadata bucket, outside scope quotas and eviction.
pub(crate) const RECENCY_BUCKET: &str = "ci-cache-recency";

/// Record layout: version byte, then sorted big-endian (hash, last-read sec).
pub(crate) const RECENCY_RECORD_VERSION: u8 = 1;

pub(crate) const RECENCY_RECORD_BYTES: usize = 32 + 8;

/// Cap on one audit delivery body.
pub(crate) const AUDIT_BODY_LIMIT: u64 = 1 << 20;

#[cfg(test)]
pub(crate) const ENTRY_HASH: &str =
    "abc0123456789abcdef0123456789abcdef0123456789abcdef0123456789abc";

/// The integration suite opens far more files across its cache and segment
/// fixtures than the 256 descriptor soft limit a macOS session starts
/// with. The lane raises its own ceiling so every executor gets the same
/// budget.
#[cfg(unix)]
pub(crate) const OPEN_FILES: u64 = 65536;

/// Poll interval while waiting for another job to free disk room.
pub(crate) const JOB_ROOM_POLL: Duration = Duration::from_secs(15);

pub(crate) const JOB_ROOM_BYTES_ENV: &str = "KITHARA_CI_JOB_ROOM_BYTES";

pub(crate) const JOB_ROOM_WAIT_ENV: &str = "KITHARA_CI_JOB_ROOM_WAIT_SECONDS";

#[cfg(all(test, unix))]
pub(crate) const CACHE_ROOT: &str = "KITHARA_TEST_CACHE_ROOT";

#[cfg(all(test, unix))]
pub(crate) const FAILED_PREPARE: &str = "KITHARA_TEST_FAILED_ENV_CHILD";

#[cfg(all(test, unix))]
pub(crate) const LANE_PREPARED: &str = "KITHARA_TEST_LANE_PREPARED_ENV_CHILD";

pub(crate) const BUILD_CACHE_AGE: &str = "168h";

/// Protects repo Docker images from shared-host dangling prunes.
pub(crate) const DOCKER_PROJECT_LABEL: &str = "kithara.project=kithara";

pub(crate) const PROJECT_IMAGE_REPOSITORIES: &[&str] = &[
    "kithara-ci",
    "kithara-ci-runner",
    "kithara-ci-android",
    "kithara-ci-android-runner",
];

#[cfg(test)]
pub(crate) const LISTED: &str = "kithara-ci:linux-20260729\n\
                      kithara-ci:linux-20260806d\n\
                      kithara-ci-android:linux-20260806c\n\
                      kithara-ci-android-runner:linux-20260806c\n\
                      kithara-ci-runner:linux-20260806d\n";

pub(crate) const FILE: &str = "/etc/kithara-ci/docker-compose.yml";

pub(crate) const BUILD_ROOT_MOUNT: &str = "/cache/target";

pub(crate) const BUILD_SLOTS_DIR: &str = "builds";
pub(crate) const BUILD_SLOTS_MOUNT: &str = "/cache/builds";

pub(crate) const KACHE_DIR: &str = "kache";
pub(crate) const KACHE_MOUNT: &str = "/cache/kache";
pub(crate) const KACHE_HOST_FILE: &str = "host.toml";
pub(crate) const KACHE_STORE: &str = "store";
pub(crate) const KACHE_LOCAL_ROOT_ENV: &str = "KITHARA_CI_COMPILER_CACHE_ROOT";
/// Matches image `CARGO_HOME` so compile keys stay identical.
pub(crate) const CARGO_HOME_MOUNT: &str = "/home/runner/.cargo";
pub(crate) const GRADLE_HOME_MOUNT: &str = "/home/runner/.gradle";

/// Legacy `production/main` lane mount kept until branch merges.
pub(crate) const PREVIOUS_LANES: &str = "lanes";
pub(crate) const PREVIOUS_LANES_MOUNT: &str = "/cache/lanes";

/// Outside cache root so jobs cannot alter seeded action archives.
pub(crate) const ACTION_ARCHIVE_ROOT: &str = "/etc/kithara-ci/action-archives";
pub(crate) const ACTION_ARCHIVE_MOUNT: &str = "/cache/action-archives";

/// Read by the runner before job prep to use seeded action archives.
pub(crate) const ACTION_ARCHIVE_ENV: &str = "ACTIONS_RUNNER_ACTION_ARCHIVE_CACHE";

pub(crate) const PREVIOUS_CACHE_ROOT: &str = ".kithara-ci";

pub(crate) const PREVIOUS_BOOTSTRAP: &str = "bootstrap";

pub(crate) const PREVIOUS_TARGET_SLOTS: &str = "target-slots";

/// Legacy `production/main` namespaces kept by cleanup until merge.
pub(crate) const PREVIOUS_CACHE_NAMESPACES: [&str; 3] = [
    PREVIOUS_BOOTSTRAP,
    PREVIOUS_TARGET_SLOTS,
    ".kithara-ci-sccache-slots",
];

pub(crate) const CACHE_ENVIRONMENT: [&str; 6] = [
    // Persists content-addressed audio fixtures across ephemeral containers;
    // the default temp dir re-encodes them per job.
    "KITHARA_FIXTURE_CACHE=/cache/fixtures",
    // Persists SHA-256-checked beat models across ephemeral containers;
    // the default temp dir re-fetches them and rebuilds dependents.
    "KITHARA_BEAT_MODEL_CACHE=/cache/fixtures/beat-models",
    // kache strips checkout paths and falls back to sccache.
    "RUSTC_WRAPPER=kache",
    "KACHE_FALLBACK=sccache",
    // sccache skips incremental compiles, which Cargo enables by default.
    "CARGO_INCREMENTAL=0",
    // Keeps C object keys stable across checkout paths.
    "SCCACHE_BASEDIRS=/runner/_work/kithara/kithara",
];

/// Private CIDRs blocked from CI jobs.
pub(crate) const PRIVATE_BLOCKS: [&str; 3] = ["172.16.0.0/12", "10.0.0.0/8", "192.168.0.0/16"];

pub(crate) const OWNER_ONLY: u32 = 0o600;
pub(crate) const OWNER_DIRECTORY: u32 = 0o700;

pub(crate) const EXECUTABLE: u32 = 0o755;

pub(crate) const WORLD_READABLE: u32 = 0o644;

pub(crate) const LINUX_CONFIG_PATH: &str = "/etc/kithara-ci/linux-host.toml";

pub(crate) const LINUX_PROVISION_STEPS: [&str; 2] = ["bootstrap", "install-services"];

pub(crate) const API_VERSION: &str = "X-GitHub-Api-Version";

/// Job UID inside the runner container image.
pub(crate) const JOB_USER: u32 = 1000;

pub(crate) const LINUX_WRITEBACK_PATH: &str = "/etc/sysctl.d/92-kithara-ci-writeback.conf";
pub(crate) const LINUX_WRITEBACK_SETTINGS: &str = "vm.dirty_ratio = 0\n\
vm.dirty_background_ratio = 0\n\
vm.dirty_background_bytes = 536870912\n\
vm.dirty_bytes = 2147483648\n\
vm.dirty_expire_centisecs = 3000\n\
vm.dirty_writeback_centisecs = 500\n";

/// Kernel switch routing bridge-local `IPv4` through the host filter.
pub(crate) const HOST_BRIDGE_IPV4_FILTER: &str = "net.bridge.bridge-nf-call-iptables";

pub(crate) const HOST_PACKAGES: [&str; 3] = ["iptables", "kmod", "procps"];

pub(crate) const HOST_VM_PACKAGES: [&str; 8] = [
    "dnsmasq-base",
    "qemu-utils",
    "qemu-system-x86",
    "libvirt-daemon-system",
    "ovmf",
    "swtpm-tools",
    "virtinst",
    "xorriso",
];

/// virtiofs mounts shares under `/Volumes/My Shared Files`; GNU make breaks
/// on spaces, so the guest remounts them here on startup.
pub(crate) const GUEST_SHARE: &str = "/opt/kithara";

pub(crate) const JOB_VM_NAME: &str = "kithara-ci-job";

pub(crate) const BOOT_ATTEMPTS: u32 = 40;
pub(crate) const BOOT_POLL: Duration = Duration::from_secs(5);
pub(crate) const WAIT_SECONDS: u32 = 7200;

/// Max jobs per guest before replacement (90 GB disk / 78 `GiB` container).
/// 11 jobs hit 44 `GiB` target (114 `MiB` free); 6 caps target near 30 `GiB`.
pub(crate) const MAX_BUILDS: u32 = 6;

pub(crate) const LAUNCHCTL: &str = "/bin/launchctl";
pub(crate) const AGENT_RUNNING: &str = "running";

pub(crate) const AGENT_ABSENT: &str = "not-applicable";

#[cfg(test)]
pub(crate) const FREE_NORMAL: u64 = 100;

#[cfg(test)]
pub(crate) const FREE_AGGRESSIVE: u64 = 20;

#[cfg(test)]
pub(crate) const CRASH_LOOP_LISTING: &str = "\
82778\t0\tcom.zvuk.kithara-ci.gitlab-runner
-\t0\tcom.zvuk.kithara-ci.health
-\t1\tcom.zvuk.kithara-ci.macos-runner
-\t0\tcom.zvuk.kithara-ci.cleanup
54543\t0\tcom.zvuk.kithara-ci.colima
";

#[cfg(test)]
pub(crate) const APFS_LIST: &str = "\
|   +-> Volume disk3s6 4E1F0D1A-0000-0000-0000-000000000000\n\
|   |   ---------------------------------------------------\n\
|   |   APFS Volume Disk (Role):   disk3s6 (VM)\n\
|   |   Name:                      VM (Case-insensitive)\n\
|   |   Capacity Consumed:         2147504128 B (2.1 GB)\n\
|   |\n\
|   +-> Volume disk3s7 07077B7C-0000-0000-0000-000000000000\n\
|       ---------------------------------------------------\n\
|       APFS Volume Disk (Role):   disk3s7 (No specific role)\n\
|       Name:                      KitharaCI (Case-sensitive)\n\
|       Mount Point:               /Volumes/KitharaCI\n\
|       Capacity Consumed:         28917514240 B (28.9 GB)\n\
|       Capacity Reserve:          None\n\
|       Capacity Quota:            300000002048 B (300.0 GB) (9.6% reached)\n\
|       Sealed:                    No\n";

pub(crate) const LANE_TIMINGS_ENV: &str = "KITHARA_LANE_TIMINGS";

pub(crate) const LANE_REPORT_ENV: &str = "KITHARA_LANE_REPORT";

pub(crate) const CARGO_TIMINGS_DIR: &str = "cargo-timings";

pub(crate) const CARGO_TIMING_FILE: &str = "cargo-timing.html";

pub(crate) const REBUILD_CHECK_ARGS: [&str; 4] =
    ["--no-run", "--cargo-verbose", "--color", "never"];

pub(crate) const TRANSCRIPT_TAIL_LINES: usize = 40;

pub(crate) const TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

pub(crate) const BUILD_REVISION_ENV: &str = "KITHARA_BUILD_REVISION";

/// Default retention window for unused build units.
pub(crate) const LANE_UNIT_WINDOW_HOURS: u64 = 24;

pub(crate) const UNIT_HASH_LEN: usize = 16;

pub(crate) const CARGO_HOME_DIR: &str = "cargo";

pub(crate) const BUILD_SLOTS_ENV: &str = "KITHARA_CI_BUILD_SLOTS";

pub(crate) const BUILD_ALIAS: &str = "build";

pub(crate) const SOURCES_RECORD: &str = "sources.tsv";

/// Publisher stamps committed after complete target restoration, never a live claim.
pub(crate) const SNAPSHOT_SOURCES: &str = "snapshot-sources.tsv";

/// The scratch directory Cargo keeps in a build directory for tests
/// (`CARGO_TARGET_TMPDIR`). No build reads it back, so a lane entering the
/// directory sweeps it.
pub(crate) const BUILD_SCRATCH: &str = "tmp";

pub(crate) const SOURCES_HELD: &str = "held";

pub(crate) const SOURCES_SETTLED: &str = "settled";

pub(crate) const XTASK_BUILD: &str = "xtask";

pub(crate) const EVICTING_PREFIX: &str = ".evicting-";

pub(crate) const CARGO_LOCK: &str = ".cargo-lock";

pub(crate) const CARGO_LOCK_DEPTH: usize = 2;

/// Depth of lease and heartbeat below a build dir (1 matches legacy slots).
pub(crate) const LEASE_DEPTH: usize = 1;

#[cfg(test)]
pub(crate) const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[cfg(test)]
pub(crate) const FIXTURE_FAILURE_EXIT_CODE: i32 = 7;

pub(crate) const CONNECTION_REFUSED_CODE: Option<&str> = if cfg!(target_os = "macos") {
    Some("(os error 61)")
} else if cfg!(target_os = "linux") {
    Some("(os error 111)")
} else if cfg!(windows) {
    Some("(os error 10061)")
} else {
    None
};

pub(crate) const SCCACHE_COMMAND_ERROR: i32 = 2;
pub(crate) const SCCACHE_CONNECT_ERROR: &str = "sccache: error: couldn't connect to server";

pub(crate) const SCCACHE_MISSING_UDS_CODE: Option<&str> = if cfg!(unix) {
    Some("(os error 2)")
} else {
    None
};

pub(crate) const SCCACHE_STOP_MESSAGE: &str = "Stopping sccache server...";

pub(crate) const SIMCTL_INVALID_DEVICE: &str = "Invalid device";

pub(crate) const SIMCTL_INVALID_DEVICE_EXIT: i32 = 148;

/// Current default linker for Linux CI jobs, as target-scoped Cargo variables.
///
/// Cargo timing shows builds dominate the test lane, without splitting codegen
/// from linking. So `lld` is a controlled candidate, not a root-cause
/// conclusion. The image also carries `mold` for a separately measured
/// target-scoped override. `sccache` cannot reuse final link outputs.
///
/// Scoped per target rather than through `RUSTFLAGS`, which would follow the
/// wasm and Apple builds to hosts that have no `ld.lld`. Both Linux triples are
/// named because the fleet is x86-64 and the image builds on Apple silicon;
/// the one that does not apply is inert.
pub(crate) const LINUX_LINKER_ENV: [(&str, &str); 2] = [
    (
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
        LINUX_LINKER_RUSTFLAGS,
    ),
    (
        "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
        LINUX_LINKER_RUSTFLAGS,
    ),
];

pub(crate) const LINUX_LINKER_RUSTFLAGS: &str = "-Clink-arg=-fuse-ld=lld";

/// Keeps the runner's cache daemon alive for the whole job.
pub(crate) const SCCACHE_IDLE_TIMEOUT: &str = "0";

/// `main` runs kept in the journal so one green run cannot hide flakes.
pub(crate) const REMEMBERED_RUNS: usize = 5;

pub(crate) const REPORT_DIR: &str = ".ci-artifacts/junit";
pub(crate) const IOS_ARTIFACTS_DIR: &str = ".ci-artifacts/ios";
pub(crate) const IOS_BUILD_RETENTION_MARKER: &str = ".kithara-ios-build-retained";
/// Queue deadline for a published iOS build. A consumer releases the marker
/// after it takes both leases. Unclaimed builds expire after 24 hours.
/// Reclamation preserves this handoff even under admission pressure.
pub(crate) const IOS_BUILD_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a live native or Safari receipt stays after the pipeline ends.
///
/// The lease lasts while a consumer job of that suite is not success, failed,
/// or canceled. A finished consumer, or a missing consumer job, adds no lease.
/// Soft disk pressure drops this lease on a terminal pipeline.
pub(crate) const PREBUILT_TEST_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
pub(crate) const APPLE_DERIVED_DATA_DIR: &str = "apple-derived-data";
pub(crate) const APPLE_DERIVED_DATA_ROOT_MARKER: &str = ".kithara-derived-data-root";
/// Xcode names a default `DerivedData` tree `{product}-{hash}`.
pub(crate) const APPLE_DERIVED_DATA_PREFIX: &str = "KitharaDemo-";
pub(crate) const IOS_RESULT_BUNDLE: &str = "ios-test.xcresult";
pub(crate) const IOS_SWIFT_JUNIT: &str = "target/xcresult/ios-test.junit.xml";
pub(crate) const IOS_NEXTEST_PROFILE: &str = "ios";
pub(crate) const IOS_RUST_JUNIT: &str = "target/nextest/ios/junit.xml";
pub(crate) const IOS_RUST_REPORT: &str = "apple-ios-test-rust";
pub(crate) const XCBEAUTIFY_DOWNLOAD_TIMEOUT_SECS: &str = "120";

/// The pipeline kinds a lane can name. Kept beside cache groups, which the
/// catalog validates by name for the same reason. The executor enum lives in
/// `ci::run`, and config load rejects unknown kinds early.
pub(crate) const PIPELINE_KINDS: [&str; 9] = [
    "bench",
    "branch",
    "platforms",
    "merge-request",
    "quarantine",
    "main",
    "nightly",
    "weekly",
    "release",
];

/// GitHub/GitLab pairs that run on one PR. Standalone GitLab `merge-request`
/// MRs have no GitHub run, so that kind is valid on both.
pub(crate) const PAIRED_REVIEW_KINDS: [(&str, &str); 3] = [
    ("branch", "branch"),
    ("merge-request", "quarantine"),
    ("quarantine", "quarantine"),
];

pub(crate) const REVIEW_KINDS: [&str; 3] = ["branch", "merge-request", "quarantine"];
pub(crate) const GITLAB_CATALOG_OUTPUT: &str = ".gitlab/ci/catalog.yml";

pub(crate) const LANE_ROLES: [&str; 6] =
    ["gate", "platforms", "deep", "mutants", "quality", "release"];

/// Placeholder for the running binary (Windows cannot replace it in place).
pub(crate) const SELF_PROGRAM: &str = "<xtask>";

/// Replaced by the runner with the absolute checkout path.
pub(crate) const ROOT_PLACEHOLDER: &str = "{root}";

pub(crate) const PIN_PREFIX: &str = "{pin.";

pub(crate) const CONFIG_PATH: &str = ".config/mutation-suites.toml";

/// Fixed gallery page captured alone to cover the short capture path.
pub(crate) const ELEMENT_PAGE: &str = "clock";

pub(crate) const ELEMENT_PATH: &str = "clock-components/title";

pub(crate) const GALLERY_BUDGET: &str = "crates/kithara-ui-gallery/parity-budget.txt";

/// Output sets cleared before each capture run.
pub(crate) const SETS: [&str; 5] = ["iced", "masonry", "masks", "parts", "studio"];

pub(crate) const STUDIO_BUDGET: &str = "crates/kithara-app/assets/ui/parity-budget.txt";

pub(crate) const STUDIO_CAPTURE: &str = "KITHARA_STUDIO_CAPTURE";

pub(crate) const DEFAULT_USER_AGENT: &str = "xtask-publish";

pub(crate) const PUBLISH_VERIFICATION_DIR: &str = "publish-verify";

pub(crate) const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "kithara-release"),
    ("GIT_AUTHOR_EMAIL", "kithara-release@localhost"),
    ("GIT_COMMITTER_NAME", "kithara-release"),
    ("GIT_COMMITTER_EMAIL", "kithara-release@localhost"),
];

#[cfg(test)]
pub(crate) const CHANGELOG: &str = "# Changelog\n\n\
    ## [0.0.2](https://github.com/zvuk/kithara/releases/tag/v0.0.2) - 2026-09-24\n\n\
    ### Features\n\n- **audio**: Faster seeks\n\n\
    ## [0.0.1](https://github.com/zvuk/kithara/releases/tag/v0.0.1) - 2026-07-01\n\n\
    ### Fixed\n\n- Older fix\n";

pub(crate) const STYLE: &str = "
.release{flex:1 1 460px;min-width:0}
.release a{color:var(--accent-strong);text-decoration:none}
.release a:hover{text-decoration:underline}
.release-version{color:var(--accent-strong);font:600 12px var(--font-mono)}
.release-nav{display:flex;gap:14px;margin-left:auto;font-size:12px}
.release-count{margin-left:6px;padding:0 5px;background:color-mix(in srgb,var(--accent) 18%,transparent);color:var(--accent-strong)}
.release-docs{display:grid;grid-template-columns:repeat(auto-fit,minmax(100px,1fr));gap:8px}
.release-docs a{display:flex;flex-direction:column;gap:2px;padding:10px 12px;border:1px solid var(--line);background:var(--bg-dark);color:var(--text-main);font-weight:600}
.release-docs a:hover{border-color:var(--accent);color:var(--accent-strong);text-decoration:none}
.release-docs span{color:var(--text-muted);font-size:11px;font-weight:400}
.release-files,.release-crates{list-style:none}
.release-files li{display:grid;grid-template-columns:minmax(0,1fr) auto;align-items:center;gap:2px 16px;padding:8px 0}
.release-files li+li{border-top:1px solid var(--line)}
.release-files a{overflow-wrap:anywhere;font:12px var(--font-mono)}
.release-files code{grid-row:span 2;max-width:12ch;overflow:hidden;color:var(--text-muted);font:11px var(--font-mono);text-overflow:ellipsis;white-space:nowrap;user-select:all}
.release-files span{color:var(--text-muted);font-size:12px}
.release-crates{display:grid;grid-template-columns:repeat(auto-fill,minmax(240px,1fr));gap:0 16px}
.release-crates li{display:flex;align-items:center;gap:10px;padding:5px 0;border-bottom:1px solid var(--line);font-size:11px}
.release-crates span{flex:1;min-width:0;overflow:hidden;color:var(--text-main);font:12px var(--font-mono);text-overflow:ellipsis;white-space:nowrap}
.release-foot{padding:8px 12px;border-top:1px solid var(--line);color:var(--text-muted);font-size:11px}
";

#[cfg(test)]
pub(crate) const MANIFEST_SAMPLE: &str =
    "// header\nlet version = \"0.0.1-alpha3\"\nlet checksum = \"abc\"\nlet other = 1\n";

pub(crate) const BUILD_OUTPUT_LIMIT: usize = 4096;

#[cfg(unix)]
pub(crate) const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(20);

#[cfg(unix)]
pub(crate) const CHILD_TERMINATION_GRACE: Duration = Duration::from_secs(2);

pub(crate) const BUFFER_SIZE: usize = 64 * 1024;
pub(crate) const BINARY: &str = if cfg!(windows) { "xtask.exe" } else { "xtask" };
pub(crate) const CACHE_DIRECTORY: &str = "xtask-cache";
pub(crate) const GENERATION_PREFIX: &str = "generation-";
pub(crate) const LEASE_FILE: &str = "lease.lock";
pub(crate) const LOCATOR_FILE: &str = "active";
pub(crate) const MANIFEST_FILE: &str = "manifest.json";
pub(crate) const REFRESH_LOCK: &str = "refresh.lock";
pub(crate) const BUILD_LOCK: &str = "xtask-build.lock";
pub(crate) const STAMP_FILE: &str = "stamp";
pub(crate) const CONTROL_FILE_LIMIT: usize = 16 * 1024;
pub(crate) const BUILD_RECIPE: u32 = 1;
pub(crate) const CACHE_SCHEMA: u32 = 1;
pub(crate) const MANIFEST_LIMIT: usize = 1024 * 1024;
pub(crate) const RESERVATION_ATTEMPTS: usize = 1_000;

pub(crate) const STARTUP_RECORD: &str = "test server listening on";

pub(crate) const TEST_SERVER_POLL: Duration = Duration::from_millis(200);
pub(crate) const READY: Duration = Duration::from_secs(60);

pub(crate) const TEXT_DECODER_POLYFILL: &str = "\
if(typeof TextDecoder===\"undefined\"){\
globalThis.TextDecoder=class{constructor(){}\
decode(b){if(!b||!b.length)return\"\";let r=\"\";\
for(let i=0;i<b.length;i++)r+=String.fromCharCode(b[i]);return r}};\
globalThis.TextEncoder=class{constructor(){}\
encode(s){const a=new Uint8Array(s.length);\
for(let i=0;i<s.length;i++)a[i]=s.charCodeAt(i);return a}\
encodeInto(s,d){const e=this.encode(s);d.set(e);\
return{read:s.length,written:e.length}}}}\n";

pub(crate) const BOOT_LOCK_FN: &str = "\
function __wstLockedInit(s,mod,mem,m){\
const bl=(m&&m.__wst_boot_lock_ptr)||0;\
if(bl>0){\
const li=new Int32Array(mem.buffer),lx=bl>>>2;\
while(Atomics.compareExchange(li,lx,0,1)!==0)Atomics.wait(li,lx,1,10);}\
try{s.initSync({module:mod,memory:mem,thread_stack_size:1048576});}\
finally{if(bl>0){\
const li2=new Int32Array(mem.buffer),lx2=bl>>>2;\
Atomics.store(li2,lx2,0);Atomics.notify(li2,lx2);}}}";

pub(crate) const CHECK_RUNTIME_JS: &str = r#"

// --- Auto-generated by xtask wasm postbuild ---

/**
 * Check if the browser environment supports SharedArrayBuffer + COEP/COOP.
 * Returns { ok: boolean, reason?: string, waitingForReload?: boolean }.
 */
export function checkRuntime() {
    const crossOriginIsolated = self.crossOriginIsolated === true;
    const secureContext = self.isSecureContext === true;
    const sharedArrayBuffer = typeof SharedArrayBuffer !== 'undefined';

    if (secureContext && sharedArrayBuffer && crossOriginIsolated) {
        return { ok: true };
    }

    // coi-serviceworker.js reloads an unisolated page once its worker controls it.
    if (secureContext && !crossOriginIsolated && 'serviceWorker' in navigator) {
        return { ok: false, waitingForReload: true, reason: 'Waiting for COI service worker to activate' };
    }

    return {
        ok: false,
        waitingForReload: false,
        reason: `secureContext=${secureContext} crossOriginIsolated=${crossOriginIsolated} sharedArrayBuffer=${sharedArrayBuffer}`,
    };
}
"#;

/// 1s tries waiting for the guest install prompt.
pub(crate) const GUEST_PROMPT_ATTEMPTS: u32 = 40;

/// 10s tries waiting for an enrolled guest to start the runner.
pub(crate) const GUEST_ENROLMENT_ATTEMPTS: u32 = 60;

/// 30s tries waiting for first-phase install power-off.
pub(crate) const GUEST_FIRST_PHASE_ATTEMPTS: u32 = 60;

/// 30s tries waiting for guest provisioning (install takes ~2h).
pub(crate) const GUEST_PROVISION_ATTEMPTS: u32 = 360;

/// Prefix for guest lines on serial port 1 (filters firmware output).
pub(crate) const GUEST_CONSOLE_PREFIX: &str = "kithara-guest:";

pub(crate) const GUEST_CONSOLE_TAIL: usize = 20;

/// Rebuild guest when fewer than this many license days remain.
pub(crate) const GUEST_RENEWAL_DAYS: u64 = 7;

pub(crate) const GUEST_ANSWER_FILE: &str = ".config/windows/autounattend.xml";

pub(crate) const GUEST_PROVISION_SCRIPT: &str = ".config/windows/provision.ps1";

pub(crate) const GUEST_BUILD_TOOLS_URL: &str = "https://aka.ms/vs/17/release/vs_buildtools.exe";

pub(crate) const GUEST_CARGO_TOOLS: [&str; 3] = ["cargo-nextest", "just", "sccache"];

pub(crate) const SERVICE_SYSTEMD_ROOT: &str = "/etc/systemd/system";

pub(crate) const SERVICE_SLICE: &str = "kithara-ci.slice";

pub(crate) const SERVICE_CLEANUP_UNIT: &str = "kithara-ci-cleanup.service";
pub(crate) const SERVICE_CLEANUP_TIMER: &str = "kithara-ci-cleanup.timer";
pub(crate) const SERVICE_HEALTH_UNIT: &str = "kithara-ci-health.service";
pub(crate) const SERVICE_HEALTH_TIMER: &str = "kithara-ci-health.timer";

pub(crate) const EXTERNAL_ENDPOINTS: [&str; 2] = ["index.crates.io:443", "github.com:443"];

pub(crate) const EXTERNAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const SERVICE_RENEWAL_UNIT: &str = "kithara-ci-windows-renewal.service";
pub(crate) const SERVICE_RENEWAL_TIMER: &str = "kithara-ci-windows-renewal.timer";

#[cfg(test)]
pub(crate) const PROBE_MANIFEST: &str =
    "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n";

pub(crate) const GARBAGE_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) const MAC_CONTROL_RUNNER: &str = "macos-control";
pub(crate) const MAC_CONTROL_TAG: &str = "kithara-macos-control";
pub(crate) const MAC_CONTROL_DESCRIPTION: &str = "kithara-mac-mini-control";
pub(crate) const MAC_DEVICE_RUNNER: &str = "apple-device";
pub(crate) const MAC_DEVICE_TAG: &str = "kithara-apple-device";
pub(crate) const MAC_DEVICE_DESCRIPTION: &str = "kithara-mac-mini-device";

pub(crate) const MAC_MEASURE_RUNNER: &str = "macos-measured";
pub(crate) const MAC_MEASURE_TAG: &str = "kithara-macos-measured";
pub(crate) const MAC_MEASURE_DESCRIPTION: &str = "kithara-mac-mini-measured";
pub(crate) const CREATE_RUNNER_SCOPE: &str = "create_runner";
/// Pairs `rustup component add` args with `list --installed` prefixes.
pub(crate) const MAC_STABLE_COMPONENTS: [(&str, &str); 4] = [
    ("clippy", "clippy"),
    ("llvm-tools-preview", "llvm-tools"),
    ("rustfmt", "rustfmt"),
    ("rust-src", "rust-src"),
];
pub(crate) const GITLAB_API_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) const HOST_PRESSURE_CPU_STAT_KEYS: &[&str] =
    &["usage_usec", "nr_periods", "nr_throttled", "throttled_usec"];

pub(crate) const HOST_PRESSURE_MEMORY_EVENT_KEYS: &[&str] =
    &["low", "high", "max", "oom", "oom_kill", "oom_group_kill"];

pub(crate) const PIPELINE_CHECKOUT_PAGE_LEN: usize = 100;
pub(crate) const IOS_TEST_PRODUCER_JOB: &str = "apple:ios-test-build";
pub(crate) const IOS_TEST_CONSUMER_JOB: &str = "apple:ios-test";
pub(crate) const IOS_TEST_SUITE_DIR: &str = "apple-ios-test";
pub(crate) const APPLE_TEST_SUITE_DIR: &str = "apple-test";
pub(crate) const APPLE_TEST_FLASH_OFF_SUITE_DIR: &str = "apple-test-flash-off";
pub(crate) const APPLE_SAFARI_SUITE_DIR: &str = "apple-safari";
pub(crate) const APPLE_TEST_PRODUCER_JOB: &str = "apple:test-build";
pub(crate) const APPLE_TEST_FLASH_OFF_PRODUCER_JOB: &str = "apple:test-flash-off-build";
pub(crate) const APPLE_SAFARI_PRODUCER_JOB: &str = "apple:safari-build";
pub(crate) const APPLE_TEST_CONSUMER_JOB: &str = "apple:test";
pub(crate) const APPLE_TEST_FLASH_OFF_CONSUMER_JOB: &str = "apple:test-flash-off";
pub(crate) const APPLE_SAFARI_CONSUMER_JOB: &str = "apple:safari";
pub(crate) const PIPELINE_RETIRING_PREFIX: &str = ".retiring-";
pub(crate) const PIPELINE_LSOF_OUTPUT_LIMIT: usize = 1024 * 1024;
pub(crate) const IOS_TIMEOUT_ENV_VARS: [&str; 5] = [
    "KITHARA_TEST_FLASH_TIMEOUT_SECS",
    "KITHARA_TEST_QUICK_TIMEOUT_SECS",
    "KITHARA_TEST_LONG_TIMEOUT_SECS",
    "KITHARA_TEST_HEAVY_TIMEOUT_SECS",
    "KITHARA_TEST_NETWORK_TIMEOUT_SECS",
];

/// Checkout-relative directory that holds the Safari prebuild handoff.
pub(crate) const ARTIFACT_DIR: &str = ".ci-artifacts/apple-safari";
pub(crate) const MANIFEST_NAME: &str = "manifest.json";
pub(crate) const MANIFEST_VERSION: u32 = 1;
pub(crate) const APPLE_TEST: &str = "apple-test";
pub(crate) const APPLE_TEST_FLASH_OFF: &str = "apple-test-flash-off";
pub(crate) const NEXTEST: &str = "cargo-nextest";
pub(crate) const DOC_LANE: &str = "apple-doc";
pub(crate) const CLONE_ENV: &str = "clone.env";
pub(crate) const RECEIPT: &str = "receipt.json";
pub(crate) const XTASK: &str = "xtask";
pub(crate) const SOURCE_VAR: &str = "KITHARA_PREBUILT_SOURCE";
pub(crate) const ARTIFACTS: &str = ".ci-artifacts";
