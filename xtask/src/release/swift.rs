use std::{collections::BTreeMap, fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::{apple::copy_dir_all, ci::process::Process, config::ReleaseConfig};

pub(super) fn verify(root: &Path, cfg: &ReleaseConfig, swift: &str) -> Result<()> {
    let staging = tempfile::tempdir().context("creating the Swift package directory")?;
    let package = staging.path();
    fs::copy(root.join(&cfg.manifest), package.join("Package.swift"))?;
    fs::copy(
        root.join("Package.resolved"),
        package.join("Package.resolved"),
    )?;
    for path in ["apple/Sources", "apple/Tests"] {
        copy_dir_all(&root.join(path), &package.join(path))?;
    }
    let process = Process::new(package, BTreeMap::new());
    check_consumer(&process, swift)?;
    dump(&process, swift, Some("1"))
}

fn package_command(process: &Process, swift: &str) -> Command {
    let mut command = process.command(swift);
    command
        .args(["package", "--scratch-path"])
        .arg(process.root().join(".build"))
        .arg("--cache-path")
        .arg(process.root().join(".cache"))
        .args(["--manifest-cache", "none"])
        .env("KITHARA_LOCAL_DEV", "0")
        .env_remove("KITHARA_BINARY_BASE_URL")
        .env_remove("KITHARA_DOCS");
    command
}

fn check_consumer(process: &Process, swift: &str) -> Result<()> {
    dump(process, swift, None)?;
    let mut command = package_command(process, swift);
    process.run_command(
        command.arg("resolve"),
        "resolve Swift consumer dependencies",
    )?;
    let lock = fs::read(process.root().join("Package.resolved"))?;
    let resolved: Resolved = serde_json::from_slice(&lock).context("parsing Package.resolved")?;
    check_pins(&resolved.pins, false)
}

fn dump(process: &Process, swift: &str, flag: Option<&str>) -> Result<()> {
    let mut command = package_command(process, swift);
    if let Some(value) = flag {
        command.env("KITHARA_DOCS", value);
    }
    let reply = process.capture_command(command.arg("dump-package"), "dump Swift package")?;
    check_dependencies(&reply, flag == Some("1"))
}

#[derive(Deserialize)]
struct Manifest {
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    #[serde(rename = "sourceControl")]
    source_control: [Pin; 1],
}

#[derive(Deserialize)]
struct Resolved {
    pins: Vec<Pin>,
}

#[derive(Deserialize)]
struct Pin {
    identity: String,
}

fn check_dependencies(reply: &str, docs: bool) -> Result<()> {
    let manifest: Manifest =
        serde_json::from_str(reply).context("parsing Swift dependency graph")?;
    let pins: Vec<_> = manifest
        .dependencies
        .into_iter()
        .map(|dependency| {
            let [pin] = dependency.source_control;
            pin
        })
        .collect();
    check_pins(&pins, docs)
}

fn check_pins(pins: &[Pin], docs: bool) -> Result<()> {
    let plugins = pins
        .iter()
        .filter(|pin| pin.identity == "swift-docc-plugin")
        .count();
    ensure!(
        plugins == usize::from(docs),
        "swift-docc-plugin requires KITHARA_DOCS=1"
    );
    ensure!(
        pins.iter().any(|pin| pin.identity == "rxswift"),
        "missing RxSwift dependency"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::process::Recording;

    #[test]
    fn default_consumer_dumps_and_resolves_without_docc() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("Package.resolved"),
            r#"{"pins":[{"identity":"rxswift"}]}"#,
        )?;
        let reply = r#"{"dependencies":[{"sourceControl":[{"identity":"rxswift"}]}]}"#;
        let recording = Recording::default().with_reply(&["swift", "package"], reply);
        let process = Process::recording(root.path(), recording);
        check_consumer(&process, "swift")?;
        let recording = process.recorded().expect("recorded Swift commands");
        let steps = recording.steps();
        assert_eq!(steps.len(), 2);
        for (step, action) in steps.iter().zip(["dump-package", "resolve"]) {
            assert_eq!(step.args.last().map(String::as_str), Some(action));
            assert!(step.args.iter().any(|arg| arg == "--scratch-path"));
            assert_eq!(step.env["KITHARA_LOCAL_DEV"], "0");
            assert!(!step.env.contains_key("KITHARA_DOCS"));
        }
        Ok(())
    }

    #[test]
    fn default_consumer_rejects_docc_before_resolution() {
        let reply = r#"{"dependencies":[{"sourceControl":[{"identity":"swift-docc-plugin"}]}]}"#;
        let recording = Recording::default().with_reply(&["swift", "package"], reply);
        let process = Process::recording(Path::new("."), recording);
        let error = check_consumer(&process, "swift").expect_err("unexpected plugin");
        assert!(error.to_string().contains("swift-docc-plugin"));
        assert_eq!(process.recorded().expect("recording").steps().len(), 1);
    }

    #[test]
    fn resolution_cannot_pull_in_docc_transitively() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("Package.resolved"),
            r#"{"pins":[{"identity":"rxswift"},{"identity":"swift-docc-plugin"}]}"#,
        )?;
        let reply = r#"{"dependencies":[{"sourceControl":[{"identity":"rxswift"}]}]}"#;
        let recording = Recording::default().with_reply(&["swift", "package"], reply);
        let process = Process::recording(root.path(), recording);
        let error = check_consumer(&process, "swift").expect_err("transitive plugin");
        assert!(error.to_string().contains("swift-docc-plugin"));
        Ok(())
    }

    #[test]
    fn docs_require_the_plugin_and_a_valid_dependency_graph() {
        for reply in ["{}", "not JSON", r#"{"dependencies":[]}"#] {
            assert!(check_dependencies(reply, true).is_err());
        }
        let reply = r#"{"dependencies":[
            {"sourceControl":[{"identity":"rxswift"}]},
            {"sourceControl":[{"identity":"swift-docc-plugin"}]}
        ]}"#;
        check_dependencies(reply, true).expect("docs dependency");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn manifest_enables_docc_only_for_explicit_docs_builds() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("Package.swift"),
            include_str!("../../../Package.swift"),
        )?;
        let process = Process::new(root.path(), BTreeMap::new());
        for flag in [None, Some("0"), Some("true"), Some("1")] {
            dump(&process, "swift", flag)?;
        }
        Ok(())
    }
}
