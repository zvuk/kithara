use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result};
use clap::ValueEnum;
use kithara_devtools_context::lock::FileLock;
use serde::{Deserialize, Serialize};

/// Result of one callback-tail lab profile attempt.
///
/// External consumers must reject unknown variants rather than infer success.
/// Callers that publish a native report hold [`FileLock`] from
/// [`kithara_devtools_context::io::lock_publication`] until the Quality Lab
/// summary write completes.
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

pub type CallbackTailRunner<'a> =
    &'a dyn Fn(&Path, &Path, &str, Duration) -> Result<(LabProfileOutcome, FileLock)>;

#[derive(
    Clone,
    Copy,
    Debug,
    derive_more::Display,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Profile {
    #[display("coverage")]
    Coverage,
    #[display("scheduled")]
    Scheduled,
    #[display("manual")]
    Manual,
    #[display("audio-callback-tails")]
    AudioCallbackTails,
}

#[derive(
    Clone,
    Copy,
    Debug,
    derive_more::Display,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Tool {
    #[display("cargo-crap")]
    CargoCrap,
    #[display("cha")]
    Cha,
    #[display("rustqual")]
    Rustqual,
    #[display("cargo-dupes")]
    CargoDupes,
    #[display("pmat")]
    Pmat,
}

impl Tool {
    pub(super) const ALL: [Self; 5] = [
        Self::CargoCrap,
        Self::Cha,
        Self::Rustqual,
        Self::CargoDupes,
        Self::Pmat,
    ];

    pub(super) const fn program(self) -> &'static str {
        match self {
            Self::CargoCrap => "cargo-crap",
            Self::Cha => "cha",
            Self::Rustqual => "rustqual",
            Self::CargoDupes => "cargo-dupes",
            Self::Pmat => "pmat",
        }
    }
}

#[derive(Clone, Copy, Debug, derive_more::Display, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    #[display("clean")]
    Clean,
    #[display("findings")]
    Findings,
    #[display("skipped")]
    Skipped,
    #[display("unavailable")]
    Unavailable,
    #[display("tool_error")]
    ToolError,
}

#[derive(Debug, Serialize)]
pub(super) struct InvocationManifest {
    pub(super) exit_code: Option<i32>,
    pub(super) artifact: String,
    pub(super) command: Vec<String>,
    pub(super) duration_ms: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct ToolManifest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<String>,
    pub(super) profile: Profile,
    pub(super) status: Status,
    pub(super) revision: String,
    pub(super) tool_version: String,
    pub(super) tool: Tool,
    pub(super) invocations: Vec<InvocationManifest>,
    pub(super) schema_version: u32,
    pub(super) duration_ms: u64,
}

impl ToolManifest {
    pub(super) fn write(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self).context("serialize Quality Lab manifest")?;
        fs::write(path, format!("{json}\n"))
            .with_context(|| format!("write Quality Lab manifest: {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn manifest_uses_stable_kebab_and_snake_case_names() {
        let manifest = ToolManifest {
            schema_version: 1,
            revision: "abc123".to_owned(),
            profile: Profile::Scheduled,
            tool: Tool::CargoDupes,
            tool_version: "0.2.1".to_owned(),
            status: Status::ToolError,
            duration_ms: 12,
            invocations: vec![InvocationManifest {
                artifact: "report.json".to_owned(),
                command: vec!["cargo-dupes".to_owned(), "report".to_owned()],
                duration_ms: 10,
                exit_code: Some(2),
            }],
            note: None,
        };

        let value = serde_json::to_value(manifest).expect("manifest JSON");

        assert_eq!(value["profile"], Value::String("scheduled".to_owned()));
        assert_eq!(value["tool"], Value::String("cargo-dupes".to_owned()));
        assert_eq!(value["status"], Value::String("tool_error".to_owned()));
        assert!(value.get("note").is_none());
    }
}
