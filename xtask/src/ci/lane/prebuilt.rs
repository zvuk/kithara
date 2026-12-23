use std::{
    collections::BTreeMap,
    env, fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools::common::git::is_valid_git_sha;
use serde::{Deserialize, Serialize};

use crate::ci::process::Process;

const CLONE_ENV: &str = "clone.env";
const RECEIPT: &str = "receipt.json";
const XTASK: &str = "xtask";
const SOURCE_VAR: &str = "KITHARA_PREBUILT_SOURCE";
const ARTIFACTS: &str = ".ci-artifacts";

/// Producer and consumer split for a measured Apple lane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Phase {
    Whole,
    Produce,
    Consume,
}

impl Phase {
    /// Reads `KITHARA_CI_PHASE`. Unset is a whole job.
    ///
    /// # Errors
    ///
    /// The value is not UTF-8, or it is not `produce` or `consume`.
    pub(super) fn read(process: &Process) -> Result<Self> {
        let Some(raw) = process.job_var("KITHARA_CI_PHASE") else {
            return Ok(Self::Whole);
        };
        let value = raw
            .into_string()
            .map_err(|_| anyhow::anyhow!("KITHARA_CI_PHASE is not utf-8"))?;
        match value.as_str() {
            "produce" => Ok(Self::Produce),
            "consume" => Ok(Self::Consume),
            other => bail!("KITHARA_CI_PHASE `{other}` is not produce or consume"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Receipt {
    source: String,
    checkout: String,
    files: BTreeMap<String, String>,
}

/// Writes `clone.env` and `receipt.json` for a produced lane handoff.
///
/// Copies the running `xtask` into `.ci-artifacts/{lane}/xtask` and hashes
/// every artifact file except `clone.env` and `receipt.json`.
///
/// # Errors
///
/// The lane is unknown, the commit or checkout is invalid, or an artifact
/// path is missing, a symlink, or outside the artifact directory.
pub(super) fn publish(process: &Process, lane: &str) -> Result<()> {
    let source = env::current_exe().context("resolve current xtask")?;
    publish_with_xtask(process, lane, &source)
}

fn publish_with_xtask(process: &Process, lane: &str, xtask: &Path) -> Result<()> {
    let lane = accepted_lane(lane)?;
    let source = commit_sha(process)?;
    let checkout = canonical_checkout(process)?;
    let artifacts = prepare_artifact_dir(process.root(), lane)?;
    stage_xtask(&artifacts, xtask)?;
    let files = hash_artifacts(&artifacts)?;
    ensure!(
        files.contains_key(XTASK),
        "prebuilt handoff needs {}",
        artifacts.join(XTASK).display()
    );
    let receipt = Receipt {
        source: source.clone(),
        checkout: checkout.clone(),
        files,
    };
    let receipt_path = artifacts.join(RECEIPT);
    fs::write(
        &receipt_path,
        serde_json::to_vec_pretty(&receipt).context("encode prebuilt receipt")?,
    )
    .with_context(|| format!("write {}", receipt_path.display()))?;
    let dotenv = artifacts.join(CLONE_ENV);
    fs::write(
        &dotenv,
        format!("GIT_CLONE_PATH={checkout}\n{SOURCE_VAR}={source}\n"),
    )
    .with_context(|| format!("write {}", dotenv.display()))?;
    Ok(())
}

/// Checks the producer checkout, commit, and artifact hashes before tests.
///
/// # Errors
///
/// The dotenv, receipt, checkout, commit, or any hashed file is missing or
/// changed. Also errors if a path is a symlink or leaves the artifact tree.
pub(super) fn require(process: &Process, lane: &str) -> Result<()> {
    let current = env::current_exe().context("resolve current xtask")?;
    require_with_xtask(process, lane, &current)
}

fn require_with_xtask(process: &Process, lane: &str, current: &Path) -> Result<()> {
    let lane = accepted_lane(lane)?;
    let artifacts = artifact_dir(process.root(), lane);
    reject_artifact_tree(process.root(), lane)?;
    let receipt = read_receipt(&artifacts.join(RECEIPT))?;
    let source = commit_sha(process)?;
    let exported_source = required_var(process, SOURCE_VAR)?;
    ensure!(
        exported_source == source && receipt.source == source,
        "prebuilt artifacts were built from {}, this job is {source}",
        receipt.source
    );
    let exported = required_var(process, "GIT_CLONE_PATH").context(
        "the consumer needs GIT_CLONE_PATH from the producer dotenv; refusing another checkout",
    )?;
    let expected = Path::new(&exported)
        .canonicalize()
        .with_context(|| format!("canonicalize producer checkout {exported}"))?;
    let here = canonical_checkout_path(process)?;
    ensure!(
        expected == here && Path::new(&receipt.checkout) == here,
        "consumer checkout {} is not the producer checkout {}",
        here.display(),
        expected.display()
    );
    require_consumer_xtask(&artifacts, current)?;
    let actual = hash_artifacts(&artifacts)?;
    ensure!(
        actual == receipt.files,
        "prebuilt artifact contents do not match the producer receipt"
    );
    Ok(())
}

fn accepted_lane(lane: &str) -> Result<&str> {
    match lane {
        "apple-test" | "apple-test-flash-off" | "apple-safari" => Ok(lane),
        other => {
            bail!(
                "prebuilt lane `{other}` is not apple-test, apple-test-flash-off, or apple-safari"
            )
        }
    }
}

fn artifact_dir(root: &Path, lane: &str) -> PathBuf {
    root.join(ARTIFACTS).join(lane)
}

fn prepare_artifact_dir(root: &Path, lane: &str) -> Result<PathBuf> {
    reject_artifact_tree(root, lane)?;
    let artifacts = artifact_dir(root, lane);
    fs::create_dir_all(&artifacts).with_context(|| format!("create {}", artifacts.display()))?;
    reject_artifact_tree(root, lane)?;
    Ok(artifacts)
}

fn reject_artifact_tree(root: &Path, lane: &str) -> Result<()> {
    reject_symlink(&root.join(ARTIFACTS))?;
    reject_symlink(&artifact_dir(root, lane))?;
    Ok(())
}

fn commit_sha(process: &Process) -> Result<String> {
    let source = required_var(process, "CI_COMMIT_SHA")?;
    ensure!(
        is_valid_git_sha(&source),
        "CI_COMMIT_SHA `{source}` is not the commit that compiled the suite"
    );
    Ok(source)
}

fn canonical_checkout(process: &Process) -> Result<String> {
    let checkout = canonical_checkout_path(process)?;
    checkout
        .to_str()
        .map(str::to_owned)
        .context("the producer checkout is not utf-8")
}

fn canonical_checkout_path(process: &Process) -> Result<PathBuf> {
    process
        .root()
        .canonicalize()
        .with_context(|| format!("canonicalize {}", process.root().display()))
}

fn required_var(process: &Process, name: &str) -> Result<String> {
    let raw = process
        .job_var(name)
        .with_context(|| format!("prebuilt handoff needs {name}"))?;
    let value = raw
        .into_string()
        .map_err(|_| anyhow::anyhow!("{name} is not utf-8"))?;
    ensure!(!value.is_empty(), "prebuilt handoff needs {name}");
    Ok(value)
}

fn stage_xtask(artifacts: &Path, source: &Path) -> Result<()> {
    let destination = artifacts.join(XTASK);
    reject_symlink(source)?;
    reject_symlink(&destination)?;
    ensure!(
        source.is_file(),
        "prebuilt xtask source {} is not a file",
        source.display()
    );
    fs::copy(source, &destination).with_context(|| {
        format!(
            "copy xtask from {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn require_consumer_xtask(artifacts: &Path, current: &Path) -> Result<()> {
    reject_symlink(current)?;
    let expected = artifacts
        .join(XTASK)
        .canonicalize()
        .with_context(|| format!("canonicalize {}", artifacts.join(XTASK).display()))?;
    let current = current
        .canonicalize()
        .with_context(|| format!("canonicalize {}", current.display()))?;
    ensure!(
        current == expected,
        "consumer must run the producer xtask {}",
        expected.display()
    );
    Ok(())
}

fn read_receipt(path: &Path) -> Result<Receipt> {
    reject_symlink(path)?;
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

fn hash_artifacts(artifacts: &Path) -> Result<BTreeMap<String, String>> {
    reject_symlink(artifacts)?;
    let root = artifacts
        .canonicalize()
        .with_context(|| format!("canonicalize {}", artifacts.display()))?;
    let mut files = BTreeMap::new();
    collect_hashes(&root, &root, &mut files)?;
    Ok(files)
}

fn collect_hashes(root: &Path, dir: &Path, files: &mut BTreeMap<String, String>) -> Result<()> {
    reject_symlink(dir)?;
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("read an entry in {}", dir.display()))?;
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).with_context(|| format!("inspect {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            bail!("prebuilt artifact {} is a symlink", path.display());
        }
        if metadata.is_dir() {
            collect_hashes(root, &path, files)?;
            continue;
        }
        if !metadata.is_file() {
            bail!("prebuilt artifact {} is not a file", path.display());
        }
        if dir == root
            && path
                .file_name()
                .is_some_and(|name| name == CLONE_ENV || name == RECEIPT)
        {
            continue;
        }
        let relative = relative_artifact(root, &path)?;
        files.insert(relative, crate::digest::file_sha256(&path)?);
    }
    Ok(())
}

fn relative_artifact(root: &Path, path: &Path) -> Result<String> {
    ensure!(
        path.starts_with(root),
        "prebuilt artifact {} is outside {}",
        path.display(),
        root.display()
    );
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "prebuilt artifact {} is not a normal relative path",
        relative.display()
    );
    relative
        .to_str()
        .map(|value| value.replace('\\', "/"))
        .context("prebuilt artifact path is not utf-8")
}

fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("prebuilt path {} is a symlink", path.display())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}
