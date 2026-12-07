use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::declaration::{Artifact, Declaration};
use crate::{bench::command::sha256, evidence};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) format_version: u32,
    pub(super) files: BTreeMap<String, String>,
    pub(super) materials: BTreeMap<PathBuf, String>,
    pub(super) external_sdks: BTreeMap<PathBuf, String>,
}

pub(in crate::bench) fn seal(directory: &Path, output: &Path) -> Result<()> {
    let digest = pack(directory, output)?;
    println!(
        "native-evidence-seal sha256={digest} directory={}",
        output.display()
    );
    Ok(())
}

pub(super) fn pack(directory: &Path, output: &Path) -> Result<String> {
    let directory = directory.canonicalize()?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&directory),
        "native seal output must be outside the run"
    );
    let (declaration, _) = Declaration::read(&directory.join("declaration.json"))?;
    ensure!(
        directory.join("decision.json").is_file(),
        "native run has no final decision; preserve it as incomplete, not a seal"
    );
    fs::create_dir(output).context("native seal output must not already exist")?;
    fs::create_dir(output.join("run"))?;
    fs::create_dir(output.join("materials"))?;
    let files = inventory(&directory)?;
    for (name, digest) in files {
        copy_checked(
            &directory.join(&name),
            &output.join("run").join(name),
            &digest,
        )?;
    }
    let mut receipt = Receipt {
        format_version: 1,
        files: BTreeMap::new(),
        materials: BTreeMap::new(),
        external_sdks: BTreeMap::new(),
    };
    for case in &declaration.cases {
        material(&case.input, output, &mut receipt)?;
        for arm in [&case.candidate, &case.reference] {
            material(&arm.truth.artifact, output, &mut receipt)?;
            if let Some(sdk) = &arm.sdk {
                sdk.read()?;
                receipt
                    .external_sdks
                    .insert(sdk.path.clone(), sdk.sha256.clone());
            }
        }
        for guard in case.guards.values() {
            material(guard, output, &mut receipt)?;
        }
    }
    for (name, build) in &declaration.builds {
        ensure!(
            sha256(&fs::read(output.join("run").join(name))?) == build.executable_sha256,
            "retained native executable mismatch"
        );
        let producer = build
            .target_dir
            .parent()
            .context("native build evidence directory")?;
        let label = build
            .target_dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("build-"))
            .context("native build evidence label")?;
        for suffix in [
            "cargo.jsonl",
            "units.json",
            "resolve.json",
            "build.json",
            "inventory.json",
        ] {
            let source = producer.join(format!("{label}-{suffix}"));
            copy_checked(
                &source,
                &output.join("builds").join(name).join(suffix),
                &sha256(&fs::read(&source)?),
            )?;
        }
        let source = producer.join("provenance.txt");
        copy_checked(
            &source,
            &output.join("builds").join(name).join("provenance.txt"),
            &sha256(&fs::read(&source)?),
        )?;
    }
    receipt.files = inventory(output)?;
    evidence::write_json(&output.join("receipt.json"), &receipt)?;
    Ok(sha256(&fs::read(output.join("receipt.json"))?))
}

fn material(artifact: &Artifact, output: &Path, receipt: &mut Receipt) -> Result<()> {
    let bytes = artifact.read()?;
    let name = format!("materials/{}", artifact.sha256);
    let path = output.join(&name);
    if path.exists() {
        ensure!(
            fs::read(&path)? == bytes,
            "native material digest collision"
        );
    } else {
        fs::write(path, bytes)?;
    }
    receipt.materials.insert(artifact.path.clone(), name);
    Ok(())
}

fn copy_checked(source: &Path, destination: &Path, digest: &str) -> Result<()> {
    let bytes =
        fs::read(source).with_context(|| format!("read native evidence {}", source.display()))?;
    ensure!(
        sha256(&bytes) == digest,
        "native evidence changed during sealing"
    );
    fs::create_dir_all(
        destination
            .parent()
            .context("native evidence destination")?,
    )?;
    fs::write(destination, bytes)?;
    Ok(())
}

pub(super) fn inventory(directory: &Path) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    walk(directory, directory, &mut files)?;
    Ok(files)
}

fn walk(root: &Path, directory: &Path, files: &mut BTreeMap<String, String>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        ensure!(!kind.is_symlink(), "native evidence contains a symlink");
        if kind.is_dir() {
            walk(root, &entry.path(), files)?;
        } else {
            ensure!(kind.is_file(), "native evidence is not a regular file");
            let path = entry.path();
            let name = path
                .strip_prefix(root)?
                .to_str()
                .context("native evidence path is not UTF-8")?
                .to_owned();
            files.insert(name, sha256(&fs::read(path)?));
        }
    }
    Ok(())
}

pub(super) fn verify(directory: &Path, digest: &str) -> Result<Receipt> {
    let raw = fs::read(directory.join("receipt.json"))?;
    ensure!(sha256(&raw) == digest, "native receipt SHA-256 mismatch");
    let receipt: Receipt = serde_json::from_slice(&raw)?;
    ensure!(
        receipt.format_version == 1,
        "unsupported native receipt format"
    );
    for name in receipt.files.keys().chain(receipt.materials.values()) {
        ensure!(
            !name.is_empty()
                && !Path::new(name).is_absolute()
                && Path::new(name)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))),
            "unsafe native receipt path"
        );
    }
    let mut actual = inventory(directory)?;
    actual.remove("receipt.json");
    ensure!(
        actual == receipt.files,
        "native evidence file set or checksum mismatch"
    );
    Ok(receipt)
}

pub(super) fn relocate(
    declaration: &mut Declaration,
    directory: &Path,
    receipt: &Receipt,
) -> Result<()> {
    for case in &mut declaration.cases {
        relocate_artifact(&mut case.input, directory, receipt)?;
        for arm in [&mut case.candidate, &mut case.reference] {
            relocate_artifact(&mut arm.truth.artifact, directory, receipt)?;
            if let Some(sdk) = &arm.sdk {
                ensure!(
                    receipt.external_sdks.get(&sdk.path) == Some(&sdk.sha256),
                    "native external SDK identity mismatch"
                );
            }
        }
        for guard in case.guards.values_mut() {
            relocate_artifact(guard, directory, receipt)?;
        }
    }
    Ok(())
}

fn relocate_artifact(artifact: &mut Artifact, directory: &Path, receipt: &Receipt) -> Result<()> {
    let name = receipt
        .materials
        .get(&artifact.path)
        .context("native declared material missing from receipt")?;
    artifact.path = directory.join(name);
    artifact.read()?;
    Ok(())
}
