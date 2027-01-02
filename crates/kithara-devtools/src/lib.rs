#![cfg(feature = "commands")]
#[cfg(feature = "lint")]
pub use kithara_devtools_arch as arch;
pub use kithara_devtools_context::{
    Ctx, cargo, io, job, junit, lease, libtest, lock, manifest, process, publication, runner,
    sccache, scope, stages, util, verdict,
};
#[cfg(feature = "lint")]
pub use kithara_devtools_idioms as idioms;
pub use kithara_devtools_perf::{self as perf, compare as perf_compare};
pub use kithara_devtools_quality::{
    self as quality, assessment as quality_assessment, ci_report, lab as quality_lab,
};
pub use kithara_devtools_similarity as similarity;
pub use kithara_devtools_stress as stress;
#[cfg(feature = "lint")]
pub use kithara_devtools_style as style;
pub use kithara_devtools_test as test;
#[cfg(feature = "viz")]
pub use kithara_devtools_viz as viz;

pub mod agent_hook;
pub mod ast_grep;
mod ast_rules;
#[cfg(feature = "lint")]
pub mod audit;
pub mod audit_clippy;
pub mod changelog;
pub mod clippy;
mod command;
pub mod common;
mod consts;
pub mod format;
pub mod health;
pub mod init;
#[cfg(feature = "lint")]
pub mod lint;
pub mod orphans;
pub mod plugin;
pub mod powerset;
pub mod publish;
pub mod semver;
#[cfg(test)]
mod testing;
pub mod typos;

pub use command::{CoreCommand, run, run_with_plugins};
pub use plugin::{PlatformTargetResolver, PluginRegistry};
