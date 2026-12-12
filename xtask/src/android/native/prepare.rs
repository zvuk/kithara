use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools::{
    common::project::{ProjectConfig, TestNextestRunner},
    lock::FileLock,
    test::NextestAction,
};
use sha2::{Digest, Sha256};

use super::{
    super::{composition, device::Selected},
    build, runner, selection,
};
use crate::child;

pub(super) fn android_product_features(
    root: &Path,
    target: &str,
    product: &str,
) -> Result<composition::Features> {
    let output = Command::new("cargo")
        .current_dir(root)
        .args([
            "tree",
            "--color",
            "never",
            "-p",
            product,
            "--target",
            target,
            "--no-default-features",
            "--features",
            &super::super::device_features(crate::BuildProfile::Release)
                .replace(&format!("{product}/"), ""),
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}|{f}",
            "--locked",
        ])
        .output()
        .context("resolving shipped Android package graph")?;
    if !output.status.success() {
        bail!(
            "resolving shipped Android package graph failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let packages = product_features_from_tree(root, &String::from_utf8(output.stdout)?)?;
    if !packages.contains_key(product) {
        bail!("Android product package `{product}` is absent from its resolved graph");
    }
    Ok(packages)
}

fn product_features_from_tree(root: &Path, tree: &str) -> Result<composition::Features> {
    let workspace_prefix = format!("({}/", root.display());
    let workspace = tree
        .lines()
        .filter(|line| line.contains(&workspace_prefix))
        .collect::<Vec<_>>()
        .join("\n");
    composition::parse(&workspace)
}

pub(crate) struct Prepared {
    pub(super) root: PathBuf,
    pub(super) evidence: PathBuf,
    pub(super) target: String,
    pub(super) cargo_target: PathBuf,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) session: runner::Session,
    pub(super) batches: Vec<Batch>,
    pub(super) _cache_lease: FileLock,
}

pub(super) struct Batch {
    pub(super) evidence: PathBuf,
    pub(super) runner: TestNextestRunner,
}

pub(crate) fn prepare(
    root: &Path,
    config: &ProjectConfig,
    device: &Selected,
    evidence_dir: &Path,
    filter: Option<&str>,
    cancel: &child::Cancel,
) -> Result<Prepared> {
    build::prepare(root, config, device, evidence_dir, filter, cancel)
}

pub(crate) fn link(args: &[OsString]) -> Result<()> {
    super::link::run(args)
}

pub(crate) fn run_binary(session: &Path, binary: &Path, args: &[String]) -> Result<i32> {
    runner::run(session, binary, args)
}

impl Prepared {
    pub(crate) fn run(&self, device_url: &str, cancel: &child::Cancel) -> Result<()> {
        let result = self.run_inner(device_url, cancel);
        let _ = write_cache_stats(&self.session, &self.evidence);
        let _ = pull_hang_dumps(&self.session, &self.evidence);
        let stopped = self.session.stop();
        let removed = self.session.control(
            &[
                "run-as",
                &self.session.package,
                "rm",
                "-rf",
                &self.session.directory,
            ],
            None,
        );
        let removed = removed.map(|_| ());
        let cleanup = stopped.and(removed);
        match (result, cleanup) {
            (Err(error), Err(cleanup)) => Err(error.context(cleanup)),
            (result, Ok(())) => result,
            (Ok(()), Err(error)) => Err(error),
        }
    }

    fn run_inner(&self, device_url: &str, cancel: &child::Cancel) -> Result<()> {
        let started = std::time::Instant::now();
        let mut session = self.session.clone();
        session
            .environment
            .extend(art_session_environment(&session.directory, device_url));
        self.stage_beat_fixtures(&session, cancel)?;
        println!(
            "==> Native fixtures from {device_url} after {:.1}s (no store push)",
            started.elapsed().as_secs_f64()
        );
        session.write(&self.evidence.join("session.json"))?;
        let mut runnable = Vec::new();
        for batch in &self.batches {
            let mut list = self.nextest(NextestAction::List, batch)?;
            list.args(["--message-format", "json"]);
            logged(
                &mut list,
                &batch.evidence.join("list.json"),
                &batch.evidence.join("list.log"),
                cancel,
            )?;
            let filters = selection::filters(&fs::read(batch.evidence.join("list.json"))?)?;
            if !filters.is_empty() {
                runnable.push(batch);
            }
            for (image, filters) in filters {
                ensure!(
                    session.binaries.contains_key(&image),
                    "selected Android image was not staged: {}",
                    image.display()
                );
                ensure!(
                    session.filters.insert(image, filters).is_none(),
                    "Android batches select the same binary twice"
                );
            }
        }
        ensure!(
            !runnable.is_empty(),
            "Android selection has no runnable cases"
        );
        session.write(&self.evidence.join("session.json"))?;
        let mut reports = Vec::new();
        let mut failures = Vec::new();
        for batch in runnable {
            let result = self.run_batch(batch, cancel);
            let report = batch.evidence.join("junit.xml");
            if report.is_file() {
                reports.push(report);
            }
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
            if child::check(Some(cancel)).is_err() {
                break;
            }
        }
        super::super::results::merge(&reports, &self.evidence.join("junit.xml"))?;
        ensure!(
            failures.is_empty(),
            "Android test batches failed:\n{}",
            failures.join("\n")
        );
        child::check(Some(cancel))
    }

    fn run_batch(&self, batch: &Batch, cancel: &child::Cancel) -> Result<()> {
        let junit = inventory_junit(&self.root);
        if junit.exists() {
            fs::remove_file(&junit)?;
        }
        let mut run = self.nextest(NextestAction::Run, batch)?;
        let result = logged(
            &mut run,
            &batch.evidence.join("run.stdout.log"),
            &batch.evidence.join("run.log"),
            cancel,
        );
        if junit.is_file() {
            fs::copy(&junit, batch.evidence.join("junit.xml"))?;
        }
        result?;
        if !batch.evidence.join("junit.xml").is_file() {
            bail!("Android nextest run did not produce JUnit");
        }
        Ok(())
    }

    fn stage_beat_fixtures(&self, session: &runner::Session, cancel: &child::Cancel) -> Result<()> {
        let archive = self.evidence.join("beat-fixtures.tar");
        logged(
            Command::new("tar")
                .arg("-cf")
                .arg(&archive)
                .arg("-C")
                .arg(self.root.join("crates/kithara-beat/tests/fixtures"))
                .arg("."),
            &self.evidence.join("beat-fixtures.stdout.log"),
            &self.evidence.join("beat-fixtures.log"),
            cancel,
        )?;
        let directory = format!("{}/beat-fixtures", session.directory);
        session.control(
            &["run-as", &session.package, "mkdir", "-p", &directory],
            Some(cancel),
        )?;
        logged(
            session
                .adb()
                .args([
                    "exec-in",
                    "run-as",
                    &session.package,
                    "tar",
                    "-xf",
                    "-",
                    "-C",
                    &directory,
                ])
                .stdin(fs::File::open(&archive)?),
            &self.evidence.join("beat-fixtures-install.stdout.log"),
            &self.evidence.join("beat-fixtures-install.log"),
            cancel,
        )
    }

    fn nextest(&self, action: NextestAction, batch: &Batch) -> Result<Command> {
        let executable = std::env::current_exe()?;
        let runner = serde_json::to_string(&[
            executable.display().to_string(),
            "android".into(),
            "native-runner".into(),
            "--session".into(),
            self.evidence.join("session.json").display().to_string(),
        ])?;
        let mut command = inventory_nextest_command(
            action,
            &self.target,
            &batch.evidence.join("binaries.json"),
            &self.evidence.join("cargo-metadata.json"),
            &runner,
        )?;
        command
            .current_dir(&self.root)
            .envs(&self.environment)
            .env_remove("FFMPEG_DIR")
            .env("CARGO_TARGET_DIR", &self.cargo_target);
        if let Some(filter) = &batch.runner.filter {
            command.args(["-E", filter]);
        }
        if batch.runner.ignore_default_filter {
            command.arg("--ignore-default-filter");
        }
        if let (NextestAction::Run, Some(threads)) = (action, batch.runner.test_threads) {
            command.args(["--test-threads", &threads.to_string()]);
        }
        Ok(command)
    }
}

/// Replay an already-built nextest inventory. `--binaries-metadata` rejects
/// cargo selection and build flags, so this command cannot go through a test
/// lane prefix.
fn inventory_nextest_command(
    action: NextestAction,
    target: &str,
    binaries_metadata: &Path,
    cargo_metadata: &Path,
    runner: &str,
) -> Result<Command> {
    let verb = match action {
        NextestAction::List => "list",
        NextestAction::Run => "run",
        NextestAction::Archive => bail!("an existing Android inventory cannot create an archive"),
    };
    let mut command = Command::new("cargo");
    command.args(["nextest", verb, "--profile", "android"]);
    command
        .arg("--binaries-metadata")
        .arg(binaries_metadata)
        .arg("--cargo-metadata")
        .arg(cargo_metadata)
        .arg("--config")
        .arg(format!("target.{target}.runner={runner}"));
    Ok(command)
}

/// Inventory nextest writes the profile store under the workspace `target`
/// directory, not `CARGO_TARGET_DIR`.
fn inventory_junit(root: &Path) -> PathBuf {
    root.join("target/nextest/android/junit.xml")
}

pub(super) fn logged(
    command: &mut Command,
    stdout: &Path,
    stderr: &Path,
    cancel: &child::Cancel,
) -> Result<()> {
    command
        .stdout(Stdio::from(fs::File::create(stdout)?))
        .stderr(Stdio::from(fs::File::create(stderr)?));
    let status = child::run(command, Some(cancel))
        .with_context(|| format!("running command; see {}", stderr.display()))?;
    if !status.success() {
        bail!("command failed ({status}); see {}", stderr.display());
    }
    Ok(())
}

pub(super) fn sha256(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn art_session_environment(directory: &str, device_url: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "KITHARA_BEAT_FIXTURE_DIR".into(),
            format!("{directory}/beat-fixtures"),
        ),
        (
            "KITHARA_FIXTURE_CACHE".into(),
            format!("{directory}/fixtures"),
        ),
        ("KITHARA_FIXTURE_ORIGIN".into(), device_url.to_owned()),
        ("KITHARA_TEST_SERVER_URL".into(), device_url.to_owned()),
        ("TMPDIR".into(), directory.to_owned()),
    ])
}

fn write_cache_stats(session: &runner::Session, evidence: &Path) -> Result<()> {
    let cache = format!("{}/fixtures", session.directory);
    let output = session.control(
        &["run-as", &session.package, "toybox", "du", "-ak", &cache],
        None,
    )?;
    fs::write(evidence.join("fixture-cache.log"), &output.stdout)?;
    Ok(())
}

/// A timed-out test writes its hang dump inside the session directory, which
/// is removed with the session; the run's evidence is the only place it lasts.
fn pull_hang_dumps(session: &runner::Session, evidence: &Path) -> Result<()> {
    let listed = session.control(
        &[
            "run-as",
            &session.package,
            "toybox",
            "find",
            &session.directory,
            "-name",
            "kithara-hang-*.json",
        ],
        None,
    )?;
    let dumps = evidence.join("hang-dumps");
    for path in String::from_utf8_lossy(&listed.stdout).lines() {
        let Some(name) = Path::new(path).file_name() else {
            continue;
        };
        let dump = session.control(&["run-as", &session.package, "cat", path], None)?;
        fs::create_dir_all(&dumps)?;
        fs::write(dumps.join(name), &dump.stdout)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn inventory_nextest_uses_only_the_binaries_metadata_surface() {
        let binaries = Path::new("binaries.json");
        let cargo_metadata = Path::new("cargo-metadata.json");
        let runner = r#"["xtask","android","native-runner","--session","session.json"]"#;
        for (action, verb) in [(NextestAction::List, "list"), (NextestAction::Run, "run")] {
            let command = inventory_nextest_command(
                action,
                "aarch64-linux-android",
                binaries,
                cargo_metadata,
                runner,
            )
            .unwrap();
            assert_eq!(command.get_program().to_string_lossy(), "cargo");
            assert_eq!(
                args_of(&command),
                [
                    "nextest",
                    verb,
                    "--profile",
                    "android",
                    "--binaries-metadata",
                    "binaries.json",
                    "--cargo-metadata",
                    "cargo-metadata.json",
                    "--config",
                    &format!("target.aarch64-linux-android.runner={runner}"),
                ]
            );
        }
        assert!(
            inventory_nextest_command(
                NextestAction::Archive,
                "aarch64-linux-android",
                binaries,
                cargo_metadata,
                runner
            )
            .is_err()
        );
    }

    #[test]
    fn inventory_junit_lives_under_the_workspace_target() {
        assert_eq!(
            inventory_junit(Path::new("/workspace")),
            Path::new("/workspace/target/nextest/android/junit.xml")
        );
    }

    #[test]
    fn art_session_reads_store_records_from_the_reverse_origin() {
        let env = art_session_environment(
            "/data/user/0/com.kithara.nativetest/files/run-1",
            "http://127.0.0.1:38833",
        );
        assert_eq!(
            env.get("KITHARA_BEAT_FIXTURE_DIR").map(String::as_str),
            Some("/data/user/0/com.kithara.nativetest/files/run-1/beat-fixtures")
        );
        assert_eq!(
            env.get("KITHARA_FIXTURE_CACHE").map(String::as_str),
            Some("/data/user/0/com.kithara.nativetest/files/run-1/fixtures")
        );
        assert_eq!(
            env.get("KITHARA_FIXTURE_ORIGIN").map(String::as_str),
            Some("http://127.0.0.1:38833")
        );
        assert_eq!(
            env.get("KITHARA_TEST_SERVER_URL"),
            env.get("KITHARA_FIXTURE_ORIGIN")
        );
        assert_eq!(
            env.get("TMPDIR").map(String::as_str),
            Some("/data/user/0/com.kithara.nativetest/files/run-1")
        );
    }

    #[test]
    fn product_tree_keeps_only_workspace_packages() {
        let root = Path::new("/workspace");
        let tree = "\
kithara-ffi v0.0.1 (/workspace/crates/kithara-ffi)|android,uniffi\n\
bytes v1.0.0|std\n\
kithara v0.0.1 (/workspace/crates/kithara)|decode,resample-rubato\n\
kithara-stream v0.0.1 (/workspace/crates/kithara-stream)|\n";
        assert_eq!(
            product_features_from_tree(root, tree).unwrap(),
            BTreeMap::from([
                (
                    "kithara".into(),
                    BTreeSet::from(["decode".into(), "resample-rubato".into()])
                ),
                (
                    "kithara-ffi".into(),
                    BTreeSet::from(["android".into(), "uniffi".into()])
                ),
                ("kithara-stream".into(), BTreeSet::new()),
            ])
        );
    }

    /// Features the shipped Android graph enables, per workspace package.
    fn shipped_features(root: &Path) -> BTreeMap<String, BTreeSet<String>> {
        let output = Command::new("cargo")
            .current_dir(root)
            .args([
                "tree",
                "-p",
                "kithara-ffi",
                "--target",
                "aarch64-linux-android",
                "--no-default-features",
                "--features",
                &super::super::super::device_features(crate::BuildProfile::Release)
                    .replace("kithara-ffi/", ""),
                "--edges",
                "normal",
                "--prefix",
                "none",
                "--format",
                "{p}|{f}",
                "--locked",
            ])
            .output()
            .expect("cargo tree runs");
        assert!(
            output.status.success(),
            "cargo tree failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let tree = String::from_utf8(output.stdout).expect("cargo tree prints UTF-8");
        let workspace_prefix = format!("({}/", root.display());
        for line in tree.lines().filter(|line| line.contains(&workspace_prefix)) {
            let (package, enabled) = line.split_once('|').expect("line carries features");
            let name = package
                .split_ascii_whitespace()
                .next()
                .expect("line names a package");
            features.entry(name.to_owned()).or_default().extend(
                enabled
                    .trim_end_matches(" (*)")
                    .split(',')
                    .filter(|feature| !feature.is_empty())
                    .map(str::to_owned),
            );
        }
        features
    }

    /// The device computes no analysis: whatever analysis code ships with the
    /// player, the engines that produce it stay behind features the device does
    /// not enable.
    #[test]
    fn the_android_product_compiles_no_analysis_engine() {
        let features = shipped_features(&crate::testing::workspace::root());

        for (package, engine) in [
            (
                "kithara-analysis",
                &["analysis-beat", "analysis-waveform"][..],
            ),
            ("kithara-beat", &["nn", "dsp"]),
            ("kithara-key", &["dsp"]),
            ("kithara-waveform", &["dsp"]),
        ] {
            let enabled = features.get(package).cloned().unwrap_or_default();
            let on: Vec<_> = engine
                .iter()
                .filter(|feature| enabled.contains(**feature))
                .collect();
            assert!(
                on.is_empty(),
                "the Android product enables {package} engine features {on:?}"
            );
        }
    }

    /// The player reads served analysis documents, so the analysis crate ships
    /// with the Android product.
    #[test]
    fn the_android_product_reads_analysis() {
        let features = shipped_features(&crate::testing::workspace::root());

        assert!(
            features.contains_key("kithara-analysis"),
            "the player reads served analysis documents"
        );
    }

    #[test]
    fn nextest_inventory_drops_images_that_were_not_packaged() {
        let mut inventory = serde_json::json!({
            "rust-build-meta": {"keep": true},
            "rust-binaries": {
                "kithara-assets": {
                    "binary-id": "kithara-assets",
                    "kind": "lib",
                    "binary-path": "/tmp/kithara_assets-lib"
                },
                "kithara-assets::crash_recovery": {
                    "binary-id": "kithara-assets::crash_recovery",
                    "kind": "test",
                    "binary-path": "/tmp/crash_recovery"
                }
            }
        });
        let mut packaged = BTreeMap::new();
        packaged.insert(PathBuf::from("/tmp/crash_recovery"), "abc".into());
        build::retain_packaged_inventory(&mut inventory, &packaged).unwrap();
        let binaries = inventory["rust-binaries"].as_object().unwrap();
        assert!(binaries.contains_key("kithara-assets::crash_recovery"));
        assert!(!binaries.contains_key("kithara-assets"));
        assert_eq!(inventory["rust-build-meta"]["keep"].as_bool(), Some(true));
    }

    #[test]
    fn apk_packaging_rejects_test_images_that_still_carry_the_static_graph() {
        assert!(build::is_shared_graph_library("libkithara_test_dylib.so"));
        assert!(build::is_shared_graph_library(
            "libkithara_test_dylib-0123abcd.so"
        ));
        assert!(!build::is_shared_graph_library("libkithara_test_abc.so"));
        let fat = build::oversized_test_libraries(&[
            ("libkithara_test_dylib.so".into(), 600 * 1024 * 1024),
            ("libkithara_test_abc.so".into(), 400 * 1024 * 1024),
            ("libstd-50ea.so".into(), 5 * 1024 * 1024),
        ]);
        assert_eq!(fat.len(), 1);
        assert_eq!(fat[0].0, "libkithara_test_abc.so");
    }
}
