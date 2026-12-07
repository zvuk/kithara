#[cfg(test)]
use std::time::Duration;

pub(crate) const ASSESSMENT_DIRECTORY: &str = "quality-assessment";
pub(crate) const ASSESSMENT_MANIFEST: &str = "manifest.json";
pub(crate) const CRAP_DIRECTORY: &str = "cargo-crap";
pub(crate) const CRAP_REPORT: &str = "report.md";
pub(crate) const METRICS: &str = "metrics.json";
pub(crate) const SIMILARITY_ARTIFACT: &str = "similarity-report";
pub(crate) const SIMILARITY_REPORT: &str = "report.md";
pub(crate) const STAGE_DETAILS: &str = "## Stage details";
pub(crate) const MOCK_COVERAGE_PATTERN: &str = r"(unimock::unimock\(|#\[\s*kithara::mock)";
pub(crate) const COLLECT_SCHEMA_VERSION: u32 = 2;

pub(crate) const CHA_PLUGINS: &str = "data_clumps,feature_envy,inappropriate_intimacy,shotgun_surgery,\
                           divergent_change,speculative_generality,async_callback_leak";

pub(crate) const CRAP_THRESHOLD: f64 = 30.0;
pub(crate) const QUALITY_LAB_CONFIG_REL: &str = ".config/quality-lab.toml";
pub(crate) const CALLBACK_TAIL_SUMMARY_LOCK: &str = ".audio-callback-tails-summary.lock";
pub(crate) const MANIFEST_SCHEMA_VERSION: u32 = 1;

#[cfg(test)]
pub(crate) const NOT_UNDER_TEST: Duration = Duration::MAX;

#[cfg(test)]
pub(crate) const VALID_CONFIG: &str = r#"
schema_version = 1
output_dir = "target/quality-lab"

[profiles.coverage]
timeout_secs = 1800
tools = ["cargo-crap"]

[profiles.scheduled]
timeout_secs = 900
tools = ["cha", "rustqual", "cargo-dupes"]

[profiles.manual]
timeout_secs = 1800
tools = ["cha", "rustqual", "cargo-dupes", "pmat"]

[profiles.audio-callback-tails]
timeout_secs = 300
tools = []

[tools.cargo-crap]
version = "0.3.1"
timeout_secs = 300

[tools.cha]
version = "1.20.0"
timeout_secs = 300

[tools.rustqual]
version = "1.8.1"
timeout_secs = 300

[tools.cargo-dupes]
version = "0.2.1"
timeout_secs = 300

[tools.pmat]
version = "3.24.2"
timeout_secs = 1800
"#;

#[cfg(test)]
pub(crate) const DOUBLE: &str = "kithara-devtools-fake-tool";

#[cfg(test)]
pub(crate) const DOUBLE_VERSION: &str = "1.2.3";
