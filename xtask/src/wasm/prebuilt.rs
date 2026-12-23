use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::info;

use super::browser::{self, TestArgs};
use crate::{ci::process::Process, consts};

/// Checkout-relative directory that holds the Safari prebuild handoff.
pub(super) const ARTIFACT_DIR: &str = ".ci-artifacts/apple-safari";
const MANIFEST_NAME: &str = "manifest.json";
const MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Manifest {
    version: u32,
    browser: String,
    suite: String,
    audio_route: String,
    runner: String,
    server: String,
    protocol: String,
    fixtures: Fixtures,
    suites: Vec<SuiteBinaries>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Fixtures {
    browser: String,
    worker: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SuiteBinaries {
    label: String,
    binaries: Vec<String>,
}

struct BuiltBinary {
    kind: String,
    name: String,
    path: PathBuf,
}

/// Compile every Safari fixture and suite, then stage a relocatable tree.
pub(super) fn build(
    args: &TestArgs,
    process: &Process,
    cargo: &str,
    toolchain: &str,
    target: &Path,
    suites: &[(String, Vec<String>)],
) -> Result<()> {
    ensure!(
        !suites.is_empty(),
        "Safari prebuild needs at least one suite"
    );
    let root = artifact_root(process.root());
    reset_artifact_root(&root)?;

    let fixtures = compile_json(
        process,
        cargo,
        toolchain,
        consts::WASM_RUNNER_FIXTURES,
        "build runner protocol fixtures",
        true,
    )?;
    let fixture_bins = browser::fixture_binaries(&fixtures)?;
    let protocol = compile_protocol(process, cargo)?;
    let mut staged_suites = Vec::new();
    for (index, (label, selection)) in suites.iter().enumerate() {
        let built = compile_json(
            process,
            cargo,
            toolchain,
            selection,
            &format!("build {label}"),
            true,
        )?;
        staged_suites.push(stage_suite(&root, index, label, &test_binaries(&built)?)?);
    }

    let manifest = Manifest {
        version: MANIFEST_VERSION,
        browser: args.browser_name().to_owned(),
        suite: args.suite_name().to_owned(),
        audio_route: args.audio_route_name().to_owned(),
        runner: stage(
            &root,
            &target.join("debug").join(exe_name("wasm_test_runner")),
            "bin/wasm_test_runner",
        )?,
        server: stage(
            &root,
            &target.join("debug").join(exe_name("test_server")),
            "bin/test_server",
        )?,
        protocol: stage(&root, Path::new(&protocol), "bin/protocol")?,
        fixtures: Fixtures {
            browser: stage(
                &root,
                Path::new(
                    fixture_bins
                        .get(&OsString::from("KITHARA_WASM_RUNNER_FIXTURE_BROWSER"))
                        .context("missing browser fixture")?,
                ),
                "fixtures/browser.wasm",
            )?,
            worker: stage(
                &root,
                Path::new(
                    fixture_bins
                        .get(&OsString::from("KITHARA_WASM_RUNNER_FIXTURE_WORKER"))
                        .context("missing worker fixture")?,
                ),
                "fixtures/worker.wasm",
            )?,
        },
        suites: staged_suites,
    };
    write_manifest(&root, &manifest)?;
    info!(path = %root.display(), "Safari prebuild staged");
    Ok(())
}

/// Run the staged Safari protocol binary and suite Wasm files. No Cargo.
pub(super) fn replay(args: &TestArgs, process: &Process) -> Result<()> {
    let root = artifact_root(process.root());
    let manifest = load_manifest(&root)?;
    check_manifest(args, &root, &manifest)?;

    let bin = root.join("bin");
    let mut vars = browser::environment(args, &bin)?;
    let sysroot = process.capture("rustc", &["--print", "sysroot"], "read native sysroot")?;
    prepend_library_path(&mut vars, Path::new(sysroot.trim()))?;

    let runner = require_file(&root, &manifest.runner)?;
    let protocol = require_file(&root, &manifest.protocol)?;
    let browser_fixture = require_file(&root, &manifest.fixtures.browser)?;
    let worker_fixture = require_file(&root, &manifest.fixtures.worker)?;

    let mut protocol_cmd = process.command(&protocol);
    protocol_cmd
        .envs(&vars)
        .env("CARGO_BIN_EXE_wasm_test_runner", &runner)
        .env("KITHARA_WASM_RUNNER_FIXTURE_BROWSER", &browser_fixture)
        .env("KITHARA_WASM_RUNNER_FIXTURE_WORKER", &worker_fixture);
    process.run_command(&mut protocol_cmd, "wasm runner protocol")?;

    for suite in &manifest.suites {
        for binary in &suite.binaries {
            let wasm = require_file(&root, binary)?;
            let mut command = process.command(&runner);
            command.arg(&wasm).arg("--nocapture").envs(&vars);
            process.run_command(&mut command, &suite.label)?;
        }
    }
    Ok(())
}

fn compile_json(
    process: &Process,
    cargo: &str,
    toolchain: &str,
    selection: &[impl AsRef<str>],
    label: &str,
    wasm: bool,
) -> Result<String> {
    let mut command = process.command(cargo);
    if wasm {
        command.arg(toolchain).args(consts::WASM_TEST_ARGS);
    } else {
        command.arg("test");
    }
    for arg in selection {
        command.arg(arg.as_ref());
    }
    command.args(["--no-run", "--message-format=json"]);
    process.capture_command(&mut command, label)
}

fn compile_protocol(process: &Process, cargo: &str) -> Result<String> {
    let protocol_args: Vec<&str> = consts::WASM_RUNNER_PROTOCOL_TEST
        .iter()
        .skip(1)
        .copied()
        .collect();
    let messages = compile_json(
        process,
        cargo,
        "",
        &protocol_args,
        "build wasm runner protocol",
        false,
    )?;
    test_binaries(&messages)?
        .into_iter()
        .find(|binary| binary.name == "protocol")
        .map(|binary| binary.path.display().to_string())
        .context("cargo did not report the protocol test binary")
}

fn test_binaries(messages: &str) -> Result<Vec<BuiltBinary>> {
    let mut binaries = Vec::new();
    for message in messages
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        if message.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let test = message
            .pointer("/profile/test")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(executable) = message.get("executable").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = message.pointer("/target/name").and_then(Value::as_str) else {
            continue;
        };
        if test {
            binaries.push(BuiltBinary {
                kind: target_kind(&message),
                name: name.to_owned(),
                path: PathBuf::from(executable),
            });
        }
    }
    ensure!(
        !binaries.is_empty(),
        "cargo did not report a test binary: {messages}"
    );
    binaries.sort_by(|left, right| {
        cargo_target_rank(&left.kind)
            .cmp(&cargo_target_rank(&right.kind))
            .then(left.name.cmp(&right.name))
    });
    Ok(binaries)
}

/// Cargo runs library tests before integration tests. JSON artifact order is
/// the parallel compile finish order, so staging sorts by kind and name.
fn target_kind(message: &Value) -> String {
    let kinds = message
        .pointer("/target/kind")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for kind in kinds {
        if kind == "lib" || kind == "test" {
            return kind.to_owned();
        }
    }
    "other".to_owned()
}

fn cargo_target_rank(kind: &str) -> u8 {
    match kind {
        "lib" => 0,
        "test" => 1,
        _ => 2,
    }
}

fn stage_suite(
    root: &Path,
    index: usize,
    label: &str,
    binaries: &[BuiltBinary],
) -> Result<SuiteBinaries> {
    ensure!(
        !binaries.is_empty(),
        "Safari suite {label} produced no binaries"
    );
    let dir = format!("suites/{index:03}-{}", slug(label));
    let mut staged = Vec::new();
    for (offset, binary) in binaries.iter().enumerate() {
        let relative = format!("{dir}/{offset:03}-{}.wasm", slug(&binary.name));
        staged.push(stage(root, &binary.path, &relative)?);
    }
    Ok(SuiteBinaries {
        label: label.to_owned(),
        binaries: staged,
    })
}

fn stage(root: &Path, source: &Path, relative: &str) -> Result<String> {
    let destination = resolve_artifact(root, relative)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::copy(source, &destination)
        .with_context(|| format!("copying {} to {}", source.display(), destination.display()))?;
    Ok(relative.to_owned())
}

fn write_manifest(root: &Path, manifest: &Manifest) -> Result<()> {
    let path = root.join(MANIFEST_NAME);
    let mut body = serde_json::to_vec_pretty(manifest).context("encode Safari manifest")?;
    body.push(b'\n');
    fs::write(&path, body).with_context(|| format!("writing {}", path.display()))
}

fn load_manifest(root: &Path) -> Result<Manifest> {
    check_artifact_directories(root)?;
    let path = require_file(root, MANIFEST_NAME)?;
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
}

fn check_manifest(args: &TestArgs, root: &Path, manifest: &Manifest) -> Result<()> {
    ensure!(
        manifest.version == MANIFEST_VERSION,
        "Safari manifest version {} is not {MANIFEST_VERSION}",
        manifest.version
    );
    ensure!(
        manifest.browser == args.browser_name()
            && manifest.suite == args.suite_name()
            && manifest.audio_route == args.audio_route_name(),
        "Safari manifest selection {} {} {} does not match {} {} {}",
        manifest.browser,
        manifest.suite,
        manifest.audio_route,
        args.browser_name(),
        args.suite_name(),
        args.audio_route_name()
    );
    ensure!(
        !manifest.suites.is_empty(),
        "Safari manifest has no suites to run"
    );

    let mut identities = BTreeSet::new();
    for relative in [
        manifest.runner.as_str(),
        manifest.server.as_str(),
        manifest.protocol.as_str(),
        manifest.fixtures.browser.as_str(),
        manifest.fixtures.worker.as_str(),
    ] {
        insert_identity(&mut identities, relative)?;
        require_file(root, relative)?;
    }
    for suite in &manifest.suites {
        ensure!(
            !suite.label.is_empty(),
            "Safari manifest suite label is empty"
        );
        ensure!(
            !suite.binaries.is_empty(),
            "Safari manifest suite {} has no binaries",
            suite.label
        );
        for binary in &suite.binaries {
            insert_identity(&mut identities, binary)?;
            require_file(root, binary)?;
        }
    }
    Ok(())
}

fn insert_identity(identities: &mut BTreeSet<String>, relative: &str) -> Result<()> {
    ensure!(
        identities.insert(relative.to_owned()),
        "Safari manifest repeats {relative}"
    );
    Ok(())
}

pub(super) fn resolve_artifact(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(!relative.is_empty(), "Safari artifact path is empty");
    let path = Path::new(relative);
    ensure!(
        !path.is_absolute(),
        "Safari artifact path {relative} is absolute"
    );
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                bail!("Safari artifact path {relative} escapes the artifact directory");
            }
        }
    }
    Ok(root.join(path))
}

fn require_file(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = resolve_artifact(root, relative)?;
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("reading Safari artifact {}", path.display()))?;
    ensure!(
        !metadata.file_type().is_symlink(),
        "Safari artifact {relative} is a symlink"
    );
    ensure!(
        metadata.is_file(),
        "Safari artifact {relative} is not a file"
    );
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("resolving Safari artifact root {}", root.display()))?;
    let canonical = fs::canonicalize(&path)
        .with_context(|| format!("resolving Safari artifact {}", path.display()))?;
    ensure!(
        canonical.starts_with(&canonical_root),
        "Safari artifact {relative} resolves outside the artifact directory"
    );
    Ok(path)
}

fn artifact_root(checkout: &Path) -> PathBuf {
    checkout.join(ARTIFACT_DIR)
}

fn reset_artifact_root(root: &Path) -> Result<()> {
    check_artifact_directories(root)?;
    if root.exists() {
        fs::remove_dir_all(root).with_context(|| format!("removing {}", root.display()))?;
    }
    fs::create_dir_all(root.join("bin"))?;
    fs::create_dir_all(root.join("fixtures"))?;
    fs::create_dir_all(root.join("suites"))?;
    Ok(())
}

fn check_artifact_directories(root: &Path) -> Result<()> {
    let parent = root
        .parent()
        .context("Safari artifacts need a parent directory")?;
    for path in [parent, root] {
        match fs::symlink_metadata(path) {
            Ok(metadata) => ensure!(
                metadata.is_dir(),
                "Safari artifact directory {} is not a real directory",
                path.display()
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", path.display()));
            }
        }
    }
    Ok(())
}

fn slug(value: &str) -> String {
    let mut slug = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

fn exe_name(name: &str) -> String {
    let extension = env::consts::EXE_EXTENSION;
    if extension.is_empty() {
        name.to_owned()
    } else {
        format!("{name}.{extension}")
    }
}

fn prepend_library_path(vars: &mut BTreeMap<OsString, OsString>, sysroot: &Path) -> Result<()> {
    let key = if cfg!(target_os = "macos") {
        "DYLD_FALLBACK_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    };
    let lib = sysroot.join("lib");
    let mut paths = vec![lib];
    if let Some(existing) = env::var_os(key) {
        paths.extend(env::split_paths(&existing));
    }
    vars.insert(
        OsString::from(key),
        env::join_paths(paths).context("build native library search path")?,
    );
    Ok(())
}
