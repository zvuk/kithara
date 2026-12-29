use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::analysis::Role;
use crate::bench::{command::sha256, observation::UniqueValue};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Declaration {
    pub(super) format_version: u32,
    pub(super) seed: u64,
    pub(super) warmups: usize,
    pub(super) blocks: usize,
    pub(super) bootstrap_draws: usize,
    pub(super) lengths: Vec<usize>,
    pub(super) purpose: Purpose,
    pub(super) builds: BTreeMap<String, Build>,
    pub(super) required_cases: BTreeSet<String>,
    pub(super) cases: Vec<Case>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Purpose {
    Diagnostic,
    Improvement,
    Competitive,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Build {
    pub(super) target: String,
    pub(super) executable: PathBuf,
    pub(super) target_dir: PathBuf,
    pub(super) libraries: BTreeMap<PathBuf, String>,
    pub(super) source_sha: Option<String>,
    pub(super) executable_sha256: String,
    pub(super) lock_sha256: String,
    pub(super) rustc: String,
    pub(super) profile: String,
    pub(super) features: Vec<String>,
    pub(super) inventory_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Artifact {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Case {
    pub(super) id: String,
    pub(super) role: Role,
    pub(super) required: bool,
    pub(super) format: String,
    pub(super) input: Artifact,
    pub(super) sample_rate: u32,
    pub(super) channels: u32,
    pub(super) frames: u64,
    pub(super) equal_output: bool,
    pub(super) candidate: Arm,
    pub(super) reference: Arm,
    pub(super) guards: BTreeMap<String, Artifact>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Arm {
    pub(super) source: String,
    pub(super) id: String,
    pub(super) precision: String,
    pub(super) sdk: Option<Artifact>,
    pub(super) truth: Truth,
}

impl Arm {
    pub(super) fn is_yuby(&self) -> bool {
        self.id == "native_decode/case/yuby"
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Truth {
    pub(super) artifact: Artifact,
    pub(super) origin: String,
    pub(super) precision: String,
    pub(super) max_abs_error: f64,
    pub(super) max_rms_error: f64,
}

impl Artifact {
    pub(super) fn read(&self) -> Result<Vec<u8>> {
        ensure!(
            digest(&self.sha256, 64),
            "artifact requires lowercase SHA-256"
        );
        let bytes =
            fs::read(&self.path).with_context(|| format!("read {}", self.path.display()))?;
        ensure!(
            sha256(&bytes) == self.sha256,
            "artifact hash mismatch: {}",
            self.path.display()
        );
        Ok(bytes)
    }
}

fn digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Declaration {
    pub(super) fn read(path: &Path) -> Result<(Self, Vec<u8>)> {
        let raw = fs::read(path)?;
        let UniqueValue(value) = serde_json::from_slice(&raw)?;
        let declaration: Self = serde_json::from_value(value)?;
        declaration.validate()?;
        Ok((declaration, raw))
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.format_version == 1
                && self.seed == 20261203
                && self.warmups == 1
                && self.blocks == 30
                && self.bootstrap_draws == 10000
                && self.lengths == [1, 3, 5],
            "native protocol requires v1 seed20261203, one warmup, 30 blocks, 10000 draws and L1/L3/L5"
        );
        ensure!(
            !self.cases.is_empty() && !self.required_cases.is_empty(),
            "native declaration has no required work"
        );
        ensure!(
            self.builds.contains_key("head")
                && self
                    .builds
                    .keys()
                    .all(|k| matches!(k.as_str(), "head" | "base")),
            "native builds require head and optional base"
        );
        for build in self.builds.values() {
            ensure!(
                build
                    .source_sha
                    .as_deref()
                    .is_some_and(|sha| digest(sha, 40))
                    && digest(&build.executable_sha256, 64)
                    && digest(&build.lock_sha256, 64)
                    && digest(&build.inventory_sha256, 64)
                    && build.profile == "bench"
                    && !build.rustc.trim().is_empty(),
                "native build identity is incomplete"
            );
        }
        let mut ids = BTreeSet::new();
        let mut required = BTreeSet::new();
        for case in &self.cases {
            ensure!(
                !case.id.is_empty() && ids.insert(case.id.clone()),
                "duplicate/empty native case ID"
            );
            if case.required {
                required.insert(case.id.clone());
            }
            ensure!(
                case.frames > 0 && case.sample_rate > 0 && case.channels > 0,
                "invalid native work/truth"
            );
            ensure!(
                !matches!(case.role, Role::Shipping)
                    || ((case.candidate.id.starts_with("native_decode/case/factory_")
                        || case.candidate.id == "native_decode/case/apple")
                        && case.reference.is_yuby()),
                "shipping cases require a product factory and admitted peer"
            );
            if matches!(case.role, Role::Optimization) {
                ensure!(
                    case.candidate.source == "head"
                        && case.reference.source == "base"
                        && case.candidate.id == case.reference.id
                        && case.candidate.precision == case.reference.precision
                        && case.candidate.truth.artifact.sha256
                            == case.reference.truth.artifact.sha256
                        && case.candidate.truth.precision == case.reference.truth.precision
                        && case.candidate.truth.max_abs_error == case.reference.truth.max_abs_error
                        && case.candidate.truth.max_rms_error == case.reference.truth.max_rms_error,
                    "source optimization requires the same admitted workload on base and head"
                );
            }
            for arm in [&case.candidate, &case.reference] {
                ensure!(
                    self.builds.contains_key(&arm.source)
                        && !arm.id.is_empty()
                        && matches!(arm.precision.as_str(), "f32" | "s16")
                        && !arm.truth.origin.trim().is_empty()
                        && matches!(arm.truth.precision.as_str(), "f32" | "s16")
                        && [arm.truth.max_abs_error, arm.truth.max_rms_error]
                            .iter()
                            .all(|v| v.is_finite() && *v >= 0.0),
                    "unknown source, work or precision"
                );
            }
            ensure!(
                !case.equal_output || case.candidate.precision == case.reference.precision,
                "equal-output evidence requires matching native precision"
            );
        }
        ensure!(
            required == self.required_cases,
            "missing or unexpected required native cases"
        );
        if self.purpose == Purpose::Improvement {
            ensure!(
                self.cases
                    .iter()
                    .any(|c| c.required && matches!(c.role, Role::Optimization)),
                "improvement requires an optimization target"
            );
            ensure!(
                self.cases
                    .iter()
                    .any(|c| c.required && matches!(c.role, Role::Control)),
                "improvement requires original/control anchors"
            );
        }
        if self.purpose == Purpose::Competitive {
            for format in ["wav", "mp3", "aac-adts", "aac-mp4", "flac"] {
                for rate in [44100, 48000] {
                    ensure!(
                        self.cases.iter().any(|c| c.required
                            && matches!(c.role, Role::Shipping)
                            && c.format == format
                            && c.sample_rate == rate
                            && c.channels == 2
                            && c.candidate.id == "native_decode/case/factory_file"),
                        "missing required shipping {format}/{rate}/stereo"
                    );
                }
            }
        }
        Ok(())
    }
}
