use std::time::Duration;

pub const BASELINE_SCHEMA_VERSION: u32 = 1;
pub const CALLBACK_TAIL_PUBLISH_LOCK: &str = ".publish.lock";
pub const DEPTH: &str = "2";
pub const FLASH_TOGGLE: &str = "flash";
pub const LOAD_TOGGLE: &str = "load";
pub const MAX_CASE_OUTPUT_BYTES: usize = 8 * 1_024 * 1_024;
pub const MAX_INVENTORY_BYTES: u64 = 64 * 1_024 * 1_024;
pub const MAX_INVENTORY_CASES: usize = 100_000;
pub const MAX_JUNIT_BYTES: u64 = 512 * 1_024 * 1_024;
/// Largest stress `JUnit` the reporter loads whole. A nightly stress lane
/// stores the output of every repeat and exceeds 600 MB.
pub const MAX_STRESS_JUNIT_BYTES: u64 = 1_024 * 1_024 * 1_024;
pub const MAX_MANIFEST_BYTES: usize = 1_048_576;
pub const NO_BLOCK_TOGGLE: &str = "no-block";

/// Where the similarity report stops listing duplicated pairs and starts
/// listing parallel chains, the last section of the document.
pub const PARALLEL_CHAINS: &str = "## Parallel chains";

pub const PROJECT_CONFIG_REL: &str = ".config/xtask.toml";
pub const RULE_BAR: &str = "─────────────────────────────────────────────────────────────────────";

pub(crate) const MAX_JUNIT_CASES: usize = 750_000;

pub(crate) const SECRET_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "CI_JOB_TOKEN",
    "CODECOV_TOKEN",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "OPENAI_API_KEY",
];

#[cfg(test)]
pub(crate) const NOT_UNDER_TEST: Duration = Duration::MAX;

#[cfg(test)]
pub(crate) const PROCESS_CHILD_ENV: &str = "DEVTOOLS_PROCESS_CHILD";

#[cfg(test)]
pub(crate) const CHILD_EMIT: &str = "emit";

#[cfg(test)]
pub(crate) const CHILD_SLEEP: &str = "sleep";

#[cfg(test)]
pub(crate) const PROCESS_CHILD_EXIT_CODE: i32 = 3;

#[cfg(test)]
pub(crate) const PROCESS_STDOUT_MARKER: &str = "devtools-process-stdout-marker";

#[cfg(test)]
pub(crate) const PROCESS_STDERR_MARKER: &str = "devtools-process-stderr-marker";

#[cfg(test)]
pub(crate) const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="2" failures="1">
  <testsuite name="demo-tests::suite_light" tests="2" failures="1">
    <testcase name="offline::gapless" classname="demo-tests::suite_light" time="1.532"/>
    <testcase name="offline::seek" classname="demo-tests::suite_light" time="0.201">
      <failure type="test failure">boom</failure>
    </testcase>
  </testsuite>
</testsuites>"#;

#[cfg(test)]
pub(crate) const RETRIED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="1" failures="0">
  <testsuite name="demo-tests::suite_stress" tests="1" failures="0">
    <testcase name="abr::switch" classname="demo-tests::suite_stress" time="2.100">
      <flakyFailure type="test failure" message="boom">panicked at abr.rs:7
        <system-out>red stdout</system-out>
        <system-err>red stderr</system-err>
      </flakyFailure>
      <system-out>green stdout</system-out>
      <system-err></system-err>
    </testcase>
  </testsuite>
</testsuites>"#;

#[cfg(test)]
pub(crate) const PANIC: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="1" failures="1">
  <testsuite name="demo-tests::suite_light" tests="1" failures="1">
    <testcase name="audio::warms_pool" classname="demo-tests::suite_light" time="0.536">
      <failure message="thread 'audio::warms_pool' (971370) panicked at tests/demo.rs:166:5" type="test failure with exit code 101">thread 'audio::warms_pool' (971370) panicked at tests/demo.rs:166:5:
assertion `left == right` failed: a warmed pool must serve decode-sized buffers without allocating
  left: 0
 right: 1
stack backtrace:
   0: __rustc::rust_begin_unwind</failure>
    </testcase>
  </testsuite>
</testsuites>"#;

/// Environment variable naming the compiler-cache wrapper Cargo runs.
pub(crate) const WRAPPER: &str = "RUSTC_WRAPPER";

/// Environment variable Cargo reads to decide on incremental compilation.
pub(crate) const INCREMENTAL: &str = "CARGO_INCREMENTAL";

/// How often a lock waiter tries the lock again.
pub(crate) const LOCK_WAIT_POLL: Duration = Duration::from_secs(1);

/// How often a lock waiter repeats what it waits for and who holds it.
pub const LOCK_WAIT_HEARTBEAT: Duration = Duration::from_secs(30);

/// How long a job waits for a reclaim to let go of its build directory's lease.
pub(crate) const LEASE_WAIT: Duration = Duration::from_secs(10 * 60);

/// How often a held lease rewrites its heartbeat file.
pub const LEASE_HEARTBEAT: Duration = Duration::from_secs(30);
