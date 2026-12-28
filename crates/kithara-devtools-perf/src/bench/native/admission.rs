use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::declaration::{Arm, Case, Truth};
use crate::bench::command::sha256;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Phase {
    pub(super) user_seconds: f64,
    pub(super) system_seconds: f64,
    pub(super) wall_seconds: f64,
    pub(super) open_seconds: f64,
    pub(super) ttfa_seconds: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) id: String,
    pub(super) status: String,
    pub(super) precision: String,
    pub(super) frames: u64,
    pub(super) sample_rate: u32,
    pub(super) channels: u32,
    pub(super) eof: bool,
    pub(super) pcm_sha256: Option<String>,
    pub(super) phase: Phase,
    pub(super) teardown: bool,
    pub(super) calls: u64,
    pub(super) sdk_sha256: Option<String>,
    pub(super) frames_created: Option<Vec<i32>>,
    pub(super) capture: bool,
    pub(super) topology: String,
    pub(super) stages: String,
}

const YUBY: &str = "native_decode/case/yuby";

impl Record {
    pub(super) fn validate_sdk(&self, arm: &Arm) -> Result<()> {
        if arm.id != YUBY {
            ensure!(
                arm.sdk.is_none() && self.sdk_sha256.is_none() && self.frames_created.is_none(),
                "unexpected external SDK"
            );
            return Ok(());
        }
        let sdk = arm.sdk.as_ref().context("missing Yuby SDK")?;
        let counts = self
            .frames_created
            .as_deref()
            .context("missing Yuby counts")?;
        let (eof, useful) = counts.split_last().context("missing Yuby EOF")?;
        ensure!(
            self.sdk_sha256.as_ref() == Some(&sdk.sha256)
                && self.precision == "s16"
                && self.channels == 2
                && self.calls == u64::try_from(counts.len())?
                && *eof == -1
                && useful.iter().all(|n| (1..=8192).contains(n))
                && useful
                    .iter()
                    .try_fold(0_u64, |sum, &n| sum.checked_add(u64::try_from(n).ok()?))
                    == Some(self.frames),
            "Yuby SDK or per-call work mismatch"
        );
        Ok(())
    }

    pub(super) fn validate(&self, case: &Case, id: &str, precision: &str) -> Result<()> {
        ensure!(
            self.status == "available" && self.id == id && self.precision == precision,
            "native identity/precision mismatch"
        );
        ensure!(
            self.frames == case.frames
                && self.sample_rate == case.sample_rate
                && self.channels == case.channels
                && self.eof
                && self.teardown
                && self.calls > 0
                && !self.topology.is_empty()
                && !self.stages.is_empty(),
            "native work missing frames/geometry/EOF/teardown"
        );
        let p = &self.phase;
        ensure!(
            [
                p.user_seconds,
                p.system_seconds,
                p.wall_seconds,
                p.open_seconds,
                p.ttfa_seconds
            ]
            .iter()
            .all(|n| n.is_finite() && *n >= 0.0)
                && p.wall_seconds > 0.0
                && p.user_seconds + p.system_seconds > 0.0
                && p.open_seconds <= p.ttfa_seconds
                && p.ttfa_seconds <= p.wall_seconds,
            "invalid native phase metrics"
        );
        Ok(())
    }
}

pub(super) fn verify_pcm(
    case: &Case,
    contract: &Truth,
    record: &Record,
    capture: &[u8],
    truth: &[u8],
) -> Result<()> {
    ensure!(
        record.pcm_sha256.as_deref() == Some(sha256(capture).as_str()),
        "native capture fingerprint mismatch"
    );
    let actual = samples(capture, &record.precision)?;
    let expected = samples(truth, &contract.precision)?;
    let count = case.frames.checked_mul(u64::from(case.channels));
    ensure!(
        count == Some(u64::try_from(actual.len())?) && actual.len() == expected.len(),
        "PCM sample count mismatch"
    );
    let mut squared = 0.0;
    for (a, b) in actual.iter().zip(&expected) {
        let delta = (a - b).abs();
        ensure!(
            delta <= contract.max_abs_error,
            "independent PCM content mismatch"
        );
        squared += delta * delta;
    }
    let count = actual.iter().fold(0.0, |n, _| n + 1.0);
    ensure!(
        (squared / count).sqrt() <= contract.max_rms_error,
        "independent PCM RMS mismatch"
    );
    Ok(())
}

fn samples(bytes: &[u8], precision: &str) -> Result<Vec<f64>> {
    let width = if precision == "f32" { 4 } else { 2 };
    ensure!(
        matches!(precision, "f32" | "s16") && bytes.len().is_multiple_of(width),
        "invalid native PCM encoding"
    );
    bytes
        .chunks_exact(width)
        .map(|b| {
            let sample = if precision == "f32" {
                f64::from(f32::from_le_bytes(b.try_into()?))
            } else {
                f64::from(i16::from_le_bytes(b.try_into()?)) / 32768.0
            };
            ensure!(sample.is_finite(), "nonfinite PCM");
            Ok(sample)
        })
        .collect()
}

pub(super) fn inventory(raw: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(raw)?;
    let entries = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("native inventory must be an array"))?;
    let mut ids = std::collections::BTreeSet::new();
    for entry in entries {
        let id = entry["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("native inventory ID missing"))?;
        ensure!(
            !id.is_empty()
                && ids.insert(id)
                && matches!(entry["status"].as_str(), Some("available" | "unavailable")),
            "invalid/duplicate native inventory"
        );
        ensure!(
            entry["precision"].is_string()
                && entry["stages"].is_array()
                && entry["topology"].is_string(),
            "native stage inventory incomplete"
        );
    }
    ensure!(!entries.is_empty(), "native inventory is empty");
    Ok(value)
}

pub(super) fn arm_available(inventory: &Value, arm: &Arm) -> Result<bool> {
    let entry = inventory
        .as_array()
        .context("native inventory")?
        .iter()
        .find(|entry| entry["id"].as_str() == Some(&arm.id))
        .context("declared workload missing from native inventory")?;
    if entry["status"] == "unavailable" {
        return Ok(false);
    }
    ensure!(
        entry["status"] == "available" && entry["precision"].as_str() == Some(&arm.precision),
        "native inventory precision/status mismatch"
    );
    if arm.id == YUBY {
        let Some(sdk) = &arm.sdk else {
            return Ok(false);
        };
        ensure!(
            arm.precision == "s16" && entry["sdk_sha256"] == sdk.sha256,
            "Yuby inventory does not match the admitted SDK"
        );
    } else {
        ensure!(arm.sdk.is_none(), "SDK supplied for a built-in decoder");
    }
    Ok(true)
}
