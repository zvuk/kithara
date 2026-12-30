use std::{collections::BTreeMap, fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::tag;
use crate::{apple::copy_dir_all, ci::process::Process, config::ReleaseConfig};

pub(super) fn verify(root: &Path, cfg: &ReleaseConfig, swift: &str) -> Result<()> {
    let staging = stage_package(root, &cfg.manifest)?;
    fs::copy(
        root.join("Package.resolved"),
        staging.path().join("Package.resolved"),
    )?;
    let process = Process::new(staging.path(), BTreeMap::new());
    check_consumer(&process, swift, cfg)?;
    for flag in ["0", "true", "1"] {
        dump(&process, swift, Some(flag))
            .with_context(|| format!("checking Swift dependencies with KITHARA_DOCS={flag}"))?;
    }
    Ok(())
}

fn stage_package(root: &Path, manifest: &str) -> Result<tempfile::TempDir> {
    let staging = tempfile::tempdir().context("creating the Swift package directory")?;
    let package = staging.path();
    fs::copy(root.join(manifest), package.join("Package.swift"))?;
    for path in ["apple/Sources", "apple/Tests"] {
        copy_dir_all(&root.join(path), &package.join(path))?;
    }
    Ok(staging)
}

fn package_command(process: &Process, swift: &str) -> Command {
    let mut command = process.command(swift);
    command
        .args(["package", "--scratch-path"])
        .arg(process.root().join(".build"))
        .arg("--cache-path")
        .arg(process.root().join(".cache"))
        .args(["--manifest-cache", "none"])
        .env_remove("KITHARA_LOCAL_DEV")
        .env_remove("KITHARA_BINARY_BASE_URL")
        .env_remove("KITHARA_DOCS");
    command
}

fn check_consumer(process: &Process, swift: &str, cfg: &ReleaseConfig) -> Result<()> {
    let targets = dump(process, swift, None)?;
    let manifest = fs::read_to_string(process.root().join("Package.swift"))?;
    let (version, checksum) = tag::manifest_stamp(&manifest)?;
    tag::validate_version(version).context("invalid Package.swift version")?;
    let url = format!(
        "https://github.com/{}/releases/download/{}/{}",
        cfg.github_repo,
        tag::tag_of(version),
        cfg.core_asset
    );
    let mut binaries = targets.iter().filter(|target| target.kind == "binary");
    let binary = binaries.next().context("missing Swift binary target")?;
    ensure!(binaries.next().is_none(), "multiple Swift binary targets");
    ensure!(
        cfg.core_asset.strip_suffix(".xcframework.zip") == Some(binary.name.as_str())
            && binary.url.as_deref() == Some(url.as_str())
            && binary.checksum.as_deref() == Some(checksum),
        "Swift binary target must use {url} with SHA-256 {checksum}"
    );
    resolve(process, swift)
}

fn resolve(process: &Process, swift: &str) -> Result<()> {
    let mut command = package_command(process, swift);
    process.run_command(
        command.arg("resolve"),
        "resolve Swift consumer dependencies",
    )?;
    let lock = fs::read(process.root().join("Package.resolved"))?;
    let resolved: Resolved = serde_json::from_slice(&lock).context("parsing Package.resolved")?;
    check_pins(&resolved.pins, false)
}

fn dump(process: &Process, swift: &str, flag: Option<&str>) -> Result<Vec<Target>> {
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
    targets: Vec<Target>,
}

#[derive(Debug, Deserialize)]
struct Target {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    url: Option<String>,
    checksum: Option<String>,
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

fn check_dependencies(reply: &str, docs: bool) -> Result<Vec<Target>> {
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
    check_pins(&pins, docs)?;
    Ok(manifest.targets)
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

    fn config() -> ReleaseConfig {
        ReleaseConfig {
            github_repo: "example/sdk".into(),
            core_asset: "Engine.xcframework.zip".into(),
            ..ReleaseConfig::default()
        }
    }

    fn binary() -> serde_json::Value {
        serde_json::json!({
            "type": "binary",
            "name": "Engine",
            "url": "https://github.com/example/sdk/releases/download/v1.2.3/Engine.xcframework.zip",
            "checksum": "ab".repeat(32)
        })
    }

    fn consumer(root: &Path, targets: &serde_json::Value) -> Result<Process> {
        fs::write(
            root.join("Package.swift"),
            format!(
                "let version = \"1.2.3\"\nlet checksum = \"{}\"\n",
                "ab".repeat(32)
            ),
        )?;
        let reply = serde_json::json!({
            "dependencies": [{"sourceControl": [{"identity": "rxswift"}]}],
            "targets": targets
        });
        let recording = Recording::default().with_reply(&["swift", "package"], &reply.to_string());
        Ok(Process::recording(root, recording))
    }

    #[test]
    fn swift_rejects_binary_drift_before_resolution() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut stale = binary();
        stale["url"] = stale["url"]
            .as_str()
            .expect("fixture URL")
            .replace("v1.2.3", "v1.2.2")
            .into();
        let mut wrong = binary();
        wrong["checksum"] = "cd".repeat(32).into();
        for targets in [
            serde_json::json!([]),
            serde_json::json!([binary(), binary()]),
            serde_json::json!([{"type":"binary","name":"Engine","path":"local.xcframework"}]),
            serde_json::json!([stale]),
            serde_json::json!([wrong]),
        ] {
            let process = consumer(root.path(), &targets)?;
            let error = check_consumer(&process, "swift", &config()).expect_err("binary drift");
            assert!(error.to_string().contains("binary target"), "{error}");
            assert_eq!(process.recorded().expect("recording").steps().len(), 1);
        }
        Ok(())
    }

    #[test]
    fn default_consumer_dumps_and_resolves_without_docc() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("Package.resolved"),
            r#"{"pins":[{"identity":"rxswift"}]}"#,
        )?;
        let process = consumer(
            root.path(),
            &serde_json::json!([{"type":"regular","name":"Client"}, binary()]),
        )?;
        check_consumer(&process, "swift", &config())?;
        let recording = process.recorded().expect("recorded Swift commands");
        let steps = recording.steps();
        assert_eq!(steps.len(), 2);
        for (step, action) in steps.iter().zip(["dump-package", "resolve"]) {
            assert_eq!(step.args.last().map(String::as_str), Some(action));
            assert!(step.args.iter().any(|arg| arg == "--scratch-path"));
            assert!(!step.env.contains_key("KITHARA_LOCAL_DEV"));
            assert!(!step.env.contains_key("KITHARA_DOCS"));
        }
        Ok(())
    }

    #[test]
    fn default_consumer_rejects_docc_before_resolution() -> Result<()> {
        let root = tempfile::tempdir()?;
        let reply = r#"{"targets":[],"dependencies":[{"sourceControl":[{"identity":"swift-docc-plugin"}]}]}"#;
        let recording = Recording::default().with_reply(&["swift", "package"], reply);
        let process = Process::recording(root.path(), recording);
        let error = check_consumer(&process, "swift", &config()).expect_err("unexpected plugin");
        assert!(error.to_string().contains("swift-docc-plugin"));
        assert_eq!(process.recorded().expect("recording").steps().len(), 1);
        Ok(())
    }

    #[test]
    fn resolution_cannot_pull_in_docc_transitively() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("Package.resolved"),
            r#"{"pins":[{"identity":"rxswift"},{"identity":"swift-docc-plugin"}]}"#,
        )?;
        let process = consumer(root.path(), &serde_json::json!([binary()]))?;
        let error = check_consumer(&process, "swift", &config()).expect_err("transitive plugin");
        assert!(error.to_string().contains("swift-docc-plugin"));
        Ok(())
    }

    #[test]
    fn docs_require_the_plugin_and_a_valid_dependency_graph() {
        for reply in ["{}", "not JSON", r#"{"targets":[],"dependencies":[]}"#] {
            assert!(check_dependencies(reply, true).is_err());
        }
        let reply = r#"{"targets":[],"dependencies":[
            {"sourceControl":[{"identity":"rxswift"}]},
            {"sourceControl":[{"identity":"swift-docc-plugin"}]}
        ]}"#;
        for (flag, accepts_plugin) in [
            (None, false),
            (Some("0"), false),
            (Some("true"), false),
            (Some("1"), true),
        ] {
            let recording = Recording::default().with_reply(&["swift", "package"], reply);
            let process = Process::recording(Path::new("."), recording);
            let result = dump(&process, "swift", flag);
            if accepts_plugin {
                result.expect("docs dependency");
            } else {
                let error = result.expect_err("unexpected plugin");
                assert!(error.to_string().contains("swift-docc-plugin"));
            }
            let recording = process.recorded().expect("recorded Swift command");
            let env = &recording.steps()[0].env;
            assert_eq!(env.get("KITHARA_DOCS").map(String::as_str), flag);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swiftpm_resolves_the_consumer_with_a_local_mirror() -> Result<()> {
        use crate::release::git::{committer, git, output};

        let sources = tempfile::tempdir()?;
        let mirror = sources.path().join("RxSwift");
        fs::create_dir_all(mirror.join("Sources/RxSwift"))?;
        fs::write(
            mirror.join("Package.swift"),
            r#"// swift-tools-version: 5.9
import PackageDescription
let package = Package(
    name: "RxSwift",
    products: [.library(name: "RxSwift", targets: ["RxSwift"])],
    targets: [.target(name: "RxSwift")]
)
"#,
        )?;
        fs::write(
            mirror.join("Sources/RxSwift/RxSwift.swift"),
            "public struct Stream {}\n",
        )?;
        git(&mirror, &["init", "-q"])?;
        git(&mirror, &["add", "Package.swift", "Sources"])?;
        output(
            committer(&mirror)?.args(["commit", "--no-gpg-sign", "-m", "RxSwift fixture"]),
            None,
        )?;
        git(&mirror, &["tag", "1.0.0"])?;

        let root = sources.path();
        fs::create_dir_all(root.join("apple/Sources"))?;
        fs::create_dir_all(root.join("apple/Tests"))?;
        fs::write(root.join("apple/Sources/Client.swift"), "import RxSwift\n")?;
        fs::write(
            root.join("apple/Tests/ClientTests.swift"),
            "import Client\n",
        )?;
        fs::write(
            root.join("Consumer.swift"),
            r#"// swift-tools-version: 5.9
import PackageDescription
let package = Package(
    name: "Client",
    dependencies: [.package(url: "https://example.invalid/RxSwift.git", exact: "1.0.0")],
    targets: [
        .target(name: "Client", dependencies: ["RxSwift"], path: "apple/Sources"),
        .testTarget(name: "ClientTests", dependencies: ["Client"], path: "apple/Tests")
    ]
)
"#,
        )?;
        let package = stage_package(root, "Consumer.swift")?;
        for path in [
            "apple/Sources/Client.swift",
            "apple/Tests/ClientTests.swift",
        ] {
            assert_eq!(
                fs::read(package.path().join(path))?,
                fs::read(root.join(path))?
            );
        }

        let url = reqwest::Url::from_file_path(&mirror)
            .map_err(|()| anyhow::anyhow!("invalid mirror path"))?;
        let vars = BTreeMap::from([("GIT_ALLOW_PROTOCOL".into(), "file".into())]);
        let process = Process::new(package.path(), vars);
        let mut command = package_command(&process, "swift");
        command.args([
            "config",
            "set-mirror",
            "--original",
            "https://example.invalid/RxSwift.git",
            "--mirror",
            url.as_str(),
        ]);
        process.run_command(&mut command, "configure the RxSwift mirror")?;
        dump(&process, "swift", None)?;
        resolve(&process, "swift")
    }
}
