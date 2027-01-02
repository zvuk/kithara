#[cfg(test)]
pub(crate) const PASS_ENV: &str = "DEVTOOLS_AUDIT_CLIPPY_PASS";

#[cfg(test)]
pub(crate) const PASS_LOG: &str = "DEVTOOLS_AUDIT_CLIPPY_LOG";

#[cfg(test)]
pub(crate) const PASS_EXIT: &str = "DEVTOOLS_AUDIT_CLIPPY_EXIT";

pub(crate) const GIT_LISTING_ARGS: [&str; 4] =
    ["ls-files", "--cached", "--others", "--exclude-standard"];

/// Skill directories `openspec update` writes into `docs/skills`; they stay as generated.
pub(crate) const OPENSPEC_SKILLS: [&str; 6] = [
    "openspec-apply-change",
    "openspec-archive-change",
    "openspec-explore",
    "openspec-propose",
    "openspec-sync-specs",
    "openspec-update-change",
];

/// Substrings that mark an environment-level failure rather than a real
/// regression - typically a missing tool or unpublished baseline.
/// When any of these appear in the stage log on non-zero exit the stage
/// is reported as SKIP instead of FAIL.
pub(crate) const ENV_SKIP_MARKERS: &[&str] = &[
    "no such command:",
    "command not found",
    "not found in registry",
    "Library not loaded",
];

pub(crate) const BASELINE_CONFIG_DIRS: &[&str] =
    &[".config/arch", ".config/style", ".config/idioms"];

pub(crate) const COMMENTED_CONFIG_TEMPLATE: &str = r#"
# Optional generic tooling config sections. Uncomment only the settings this workspace owns.
#
# [health]
# feature_powerset_exclude = []
# machete_exclude = []
# lockbud_exclude = []
# semver_packages = []
# geiger_package = ""
#
# [test]
# default_lane = ""
# default_backend = ""
# features = []
#
# [test.flash]
# features = []
# default = true
#
# [test.lanes.default]
# cargo.packages = []
# cargo.profile = ""
# default_features = []
# default_flash = true
# default_no_block = false
# default_load = false
#
# [test.net_backends.default]
# features = []
#
# [perf]
# primary_lane = ""
# nextest_profile = "perf"
# frame_prefix = ""
#
# [[perf.lanes]]
# flash = true
# backend = ""
#
# [orphans]
# exclude_packages = []
#
# [quality]
# unimock_traits_dir = ""
#
# [lint_exclude]
# paths = []
# modules = []
# scan_all_rules = []
#
# [workspace-scan]
# exclude = []
"#;

pub(crate) const MAIN_RS_SNIPPET: &str = r#"use clap::{Parser, Subcommand};
use kithara_devtools::{CoreCommand, Ctx};

#[derive(Debug, Parser)]
#[command(name = "xtask")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(flatten)]
    Core(CoreCommand),
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let ctx = Ctx::load()?;
    match cli.command {
        Command::Core(cmd) => kithara_devtools::run(&cmd, &ctx),
    }
}
"#;

pub(crate) const SWEEP_INSTALL_HINT: &str = "cargo install cargo-modules";
pub(crate) const MARKER: &str = "orphaned module `";

/// A cgroup v2 job container reports its own cap here; a machine without
/// one has no such file and is bounded by its cores alone.
pub(crate) const MEMORY_MAX: &str = "/sys/fs/cgroup/memory.max";

/// What one `cargo modules` run needs. It loads the workspace into a
/// rust-analyzer database and peaked at three gibibytes here. This budget
/// keeps headroom for workspace growth.
pub(crate) const WORKER_MEMORY: u64 = 3584 * 1024 * 1024;

#[cfg(test)]
pub(crate) const GIB: u64 = 1024 * 1024 * 1024;

pub(crate) const SEMVER_INSTALL_HINT: &str = "cargo install cargo-semver-checks";

#[cfg(test)]
pub(crate) const LOCK: &str = r#"
version = 4

[[package]]
name = "anyhow"
version = "1.0.100"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "kithara-decode"
version = "0.0.1-alpha4"
dependencies = ["anyhow"]

[[package]]
name = "firewheel-web-audio"
version = "0.7.0"
source = "git+https://github.com/example/firewheel#0000000"
"#;

pub(crate) const CONFIG_PATH: &str = ".config/typos.toml";
pub(crate) const TYPOS_INSTALL_HINT: &str = "cargo install typos-cli";

pub(crate) const AGENT_HOOK_INPUT_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const AGENT_HOOK_PATCH_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const AGENT_HOOK_PATCH_OPERATIONS: usize = 4096;
pub(crate) const AGENT_HOOK_PATH_BYTES: usize = 4096;

pub(crate) const DEFAULT_USER_AGENT: &str = "xtask-publish";
pub(crate) const PUBLISH_VERIFICATION_DIR: &str = "publish-verify";
