use std::{
    env,
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use cargo_metadata::{Message, TargetKind};
use kithara_devtools::{Ctx, cargo};
use tracing::info;

use crate::{child, job};

pub(super) struct Consumer<'a> {
    pub(super) cancel: &'a child::Cancel,
    pub(super) directory: &'a Path,
    pub(super) capture: &'a Path,
    pub(super) target: &'a Path,
    pub(super) cargo_home: &'a cargo::GitHome,
}

pub(crate) fn run(ctx: &Ctx) -> Result<()> {
    ensure!(
        cfg!(any(target_os = "linux", target_os = "macos")),
        "test utilities check requires Linux or macOS"
    );
    let cancel = child::Cancel::install()?;
    let root = ctx
        .root
        .join(env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()));
    fs::create_dir_all(&root)?;
    let source = tempfile::tempdir()?;
    let directory = source.path().join("consumer");
    let capture = source.path().join("capture");
    fs::create_dir(&directory)?;
    fs::create_dir(&capture)?;
    let target = tempfile::Builder::new()
        .prefix("test-utils-check-")
        .tempdir_in(&root)?;
    let shared = match env::var_os("CARGO_HOME") {
        Some(home) => PathBuf::from(home),
        None => PathBuf::from(
            env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .context("Cargo home requires HOME or USERPROFILE")?,
        )
        .join(".cargo"),
    };
    let cargo_home = cargo::isolated_git_home(&shared, || {
        child::check(Some(&cancel))
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::Interrupted, error))
    })?;
    let consumer = Consumer {
        cancel: &cancel,
        directory: &directory,
        capture: &capture,
        target: target.path(),
        cargo_home: &cargo_home,
    };
    consumer.prepare(&ctx.root)?;
    consumer.instrumentation()?;
    consumer.closure()?;
    consumer.capabilities()
}

impl Consumer<'_> {
    pub(super) fn capabilities(&self) -> Result<()> {
        let toolchain = self.checked(cargo::rustc("rustc").arg("-vV"), "toolchain", Some(30))?;
        info!(toolchain = toolchain.trim(), "test utilities toolchain");
        for offline in [false, true] {
            for features in [
                "test",
                "defaults",
                "mock",
                "temp-dir",
                "http-server",
                "test,multithread",
                "test,hang",
                "test,devtools",
                "facade-test",
            ] {
                let label = format!("native-{features}-offline-{offline}");
                let report = self.checked(
                    self.cargo(&[
                        "test",
                        "--no-run",
                        "--message-format=json",
                        "--locked",
                        "--features",
                        features,
                    ])
                    .env("CARGO_NET_OFFLINE", offline.to_string()),
                    &format!("{label}-build"),
                    None,
                )?;
                let binary = test_binary(&report)?;
                let report = self.checked(&mut self.native_command(&binary)?, &label, Some(300))?;
                info!(label, report = report.trim(), "native consumer passed");
                if !offline && features == "test,hang" {
                    self.watchdog(&binary)?;
                }
            }
            for features in ["test,devtools,mock", "facade-test"] {
                self.checked(
                    self.cargo(&[
                        "check",
                        "--tests",
                        "--locked",
                        "--target",
                        "wasm32-unknown-unknown",
                        "--features",
                        features,
                    ])
                    .env("CARGO_NET_OFFLINE", offline.to_string()),
                    &format!("wasm-compile-only-{features}-offline-{offline}"),
                    None,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn cargo(&self, args: &[&str]) -> Command {
        let mut command = Command::new("cargo");
        command
            .current_dir(self.directory)
            .env("CARGO_TARGET_DIR", self.target)
            .env("CARGO_HOME", self.cargo_home.path())
            .env("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never")
            .args(args);
        for name in [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTDOCFLAGS",
            "RUSTC_WORKSPACE_WRAPPER",
        ] {
            command.env_remove(name);
        }
        command
    }

    pub(super) fn checked(
        &self,
        command: &mut Command,
        label: &str,
        seconds: Option<u64>,
    ) -> Result<String> {
        let output = self.execute(command, label, seconds)?;
        ensure!(
            output.status.success(),
            "{label}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).with_context(|| format!("{label} stdout is not UTF-8"))
    }

    fn closure(&self) -> Result<()> {
        self.checked(
            self.cargo(&[
                "metadata",
                "--locked",
                "--all-features",
                "--format-version",
                "1",
            ])
            .env("CARGO_NET_OFFLINE", "true"),
            "metadata",
            Some(300),
        )?;
        let mut forbidden = Vec::new();
        for triple in [
            "x86_64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "wasm32-unknown-unknown",
        ] {
            for features in [
                "",
                "test",
                "defaults",
                "facade",
                "facade-test",
                "devtools",
                "mock,multithread,hang,devtools",
            ] {
                let label = format!("closure-{triple}-{features}");
                let tree = self.checked(
                    self.cargo(&[
                        "tree",
                        "--locked",
                        "--edges",
                        "normal,build",
                        "--prefix",
                        "depth",
                        "--format",
                        "{p} {f}",
                        "--target",
                        triple,
                        "--features",
                        features,
                    ])
                    .env("CARGO_NET_OFFLINE", "true"),
                    &label,
                    Some(300),
                )?;
                forbidden.extend(forbidden_paths(&tree)?);
                info!(
                    label,
                    nodes = tree.lines().count(),
                    "normal/build closure includes host macros"
                );
            }
        }
        forbidden.sort();
        forbidden.dedup();
        ensure!(
            forbidden.is_empty(),
            "forbidden closure:\n{}",
            forbidden.join("\n")
        );
        Ok(())
    }

    pub(super) fn execute(
        &self,
        command: &mut Command,
        label: &str,
        seconds: Option<u64>,
    ) -> Result<Output> {
        let stdout = self.capture.join(format!("{label}.stdout"));
        let stderr = self.capture.join(format!("{label}.stderr"));
        info!(label, ?command, "test utilities command");
        command
            .current_dir(self.directory)
            .stdin(Stdio::null())
            .stdout(File::create(&stdout)?)
            .stderr(File::create(&stderr)?);
        let mut process = child::spawn(command)?;
        let status = child::supervise(
            &mut process,
            Some(self.cancel),
            seconds.map(Duration::from_secs),
        );
        let stdout = fs::read(stdout)?;
        let stderr = fs::read(stderr)?;
        let status = status.with_context(|| {
            format!(
                "{label}: {}\n{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            )
        })?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    pub(super) fn instrumentation(&self) -> Result<()> {
        for features in ["", "facade", "instrumented"] {
            let report = self.checked(
                &mut self.cargo(&[
                    "build",
                    "--example",
                    "instrumentation",
                    "--message-format=json",
                    "--locked",
                    "--features",
                    features,
                ]),
                &format!("instrumentation-build-{features}"),
                None,
            )?;
            let mut library = None;
            let mut executable = None;
            for line in report.lines() {
                let message = serde_json::from_str::<Message>(line)
                    .context("instrumentation Cargo message is not JSON")?;
                let Message::CompilerArtifact(artifact) = message else {
                    continue;
                };
                ensure!(
                    artifact.target.name != "kithara_test_args",
                    "test argument compiler reached production instrumentation"
                );
                ensure!(
                    features == "instrumented" || artifact.target.name != "usdt",
                    "USDT-off build pulled in usdt/DTrace"
                );
                if artifact.target.name == "instrumentation" {
                    ensure!(
                        artifact.target.kind == [TargetKind::Example] && !artifact.profile.test,
                        "instrumentation artifact is not a runnable example"
                    );
                    ensure!(
                        executable.is_none(),
                        "multiple instrumentation example executables"
                    );
                    executable = Some(
                        artifact
                            .executable
                            .context("instrumentation example executable")?
                            .into_std_path_buf(),
                    );
                }
                if artifact.target.name == "kithara_test_macros" {
                    ensure!(library.is_none(), "multiple instrumentation macro units");
                    library = artifact.filenames.into_iter().next();
                }
            }
            let library = library.context("instrumentation macro artifact")?;
            let name = library
                .file_stem()
                .and_then(|name| name.strip_prefix("lib"))
                .context("native macro library name")?;
            let inputs = fs::read_to_string(library.with_file_name(format!("{name}.d")))?;
            ensure!(
                inputs.contains("/src/lib.rs"),
                "missing macro source inputs"
            );
            ensure!(
                !["/src/test/", "/src/asset/", "/src/fixture.rs"]
                    .iter()
                    .any(|path| inputs.contains(path)),
                "test-only compiler inputs reached production instrumentation:\n{inputs}"
            );
            info!(features, "production macro inputs exclude the test DSL");
            let executable = executable.context("instrumentation example artifact")?;
            self.checked(
                &mut self.native_command(&executable)?,
                &format!("instrumentation-run-{features}"),
                Some(300),
            )?;
        }
        Ok(())
    }

    fn native_command(&self, binary: &Path) -> Result<Command> {
        let libdir = self.checked(
            cargo::rustc("rustc").args(["--print", "target-libdir"]),
            "native-target-libdir",
            Some(30),
        )?;
        let (variable, libraries) = cargo::library_path(binary, Path::new(libdir.trim()))?;
        let mut command = Command::new(binary);
        command.env(variable, libraries);
        Ok(command)
    }

    fn prepare(&self, root: &Path) -> Result<()> {
        let checkout = self.checked(
            kithara_devtools::common::git::workspace_command()?
                .arg("-C")
                .arg(root)
                .args(["rev-parse", "HEAD"]),
            "source-revision",
            Some(30),
        )?;
        let pin = match (
            env::var("KITHARA_TEST_UTILS_REV").ok(),
            env::var("KITHARA_TEST_UTILS_GIT_URL").ok(),
        ) {
            (Some(revision), Some(repository)) => {
                Some((job::repository_url(&repository)?, revision))
            }
            (None, None) => job::source_repository(&|name| env::var(name).ok())?
                .map(|repository| (repository, checkout.trim().to_owned())),
            _ => anyhow::bail!(
                "a Git pin requires KITHARA_TEST_UTILS_REV and KITHARA_TEST_UTILS_GIT_URL together"
            ),
        };
        if let Some((_, revision)) = &pin {
            ensure!(
                revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "Git pin requires a full SHA"
            );
        }
        if let Some((url, revision)) = &pin {
            self.cargo_home.seed_source(url, revision, root)?;
        }
        fs::create_dir_all(self.directory.join("src"))?;
        fs::copy(
            root.join("xtask/tests/fixtures/test_utils.rs"),
            self.directory.join("src/lib.rs"),
        )?;
        fs::create_dir(self.directory.join("examples"))?;
        fs::copy(
            root.join("xtask/tests/fixtures/instrumentation.rs"),
            self.directory.join("examples/instrumentation.rs"),
        )?;
        fs::write(
            self.directory.join("Cargo.toml"),
            manifest(
                root,
                pin.as_ref().map(|(url, rev)| (url.as_str(), rev.as_str())),
            )?,
        )?;
        info!(source = checkout.trim(), pin = ?pin, "test utilities");
        self.checked(
            self.cargo(&["generate-lockfile"])
                .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true"),
            "prepare-lock",
            Some(300),
        )?;
        self.checked(&mut self.cargo(&["fetch", "--locked"]), "fetch", Some(300))?;
        Ok(())
    }

    pub(super) fn watchdog(&self, binary: &Path) -> Result<()> {
        let output = self.execute(
            self.native_command(binary)?
                .args([
                    "--ignored",
                    "--exact",
                    "watchdog::hang_watchdog_fires",
                    "--nocapture",
                ])
                .env("KITHARA_HANG_DUMP_DIR", self.capture),
            "hang-child",
            Some(10),
        )?;
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(
            !output.status.success()
                && diagnostics.contains("[HangDetector] `test-utils-watchdog` no progress for 1s")
                && diagnostics
                    .contains("[kithara_hang_detector] hang detected: test-utils-watchdog"),
            "watchdog did not reject the stuck child: {diagnostics}"
        );
        let dump = fs::read_dir(self.capture)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .find(|path| {
                path.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .starts_with("kithara-hang-test-utils-watchdog-")
                })
            })
            .context("watchdog JSON dump")?;
        let dump: serde_json::Value = serde_json::from_slice(&fs::read(dump)?)?;
        ensure!(
            dump["schema"] == "kithara.hang.v1" && dump["label"] == "test-utils-watchdog",
            "unexpected watchdog dump: {dump}"
        );
        Ok(())
    }
}

pub(super) fn manifest(root: &Path, pin: Option<(&str, &str)>) -> Result<String> {
    let workspace: toml::Value = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    let dependencies = workspace
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .context("workspace dependencies")?;
    let mut manifest: toml::Value = toml::from_str(
        r#"
[workspace]
resolver = "2"
[workspace.dependencies]
[package]
name = "test-utils-check"
version = "0.0.0"
edition = "2024"
publish = false
[features]
default = []
defaults = ["kithara-test-utils/default"]
facade = ["dep:kithara"]
facade-test = ["facade", "kithara/test"]
instrumented = ["kithara-test-utils/flash", "kithara-test-utils/hang", "kithara-test-utils/no-block", "usdt"]
usdt = ["kithara-test-utils/usdt"]
http-server = ["kithara-test-utils/http-server"]
mock = ["dep:unimock", "kithara-test-utils/mock"]
temp-dir = ["kithara-test-utils/temp-dir"]
test = ["kithara-test-utils/test"]
multithread = ["dep:kithara-platform", "kithara-platform/tokio-rt-multi-thread"]
hang = ["kithara-test-utils/hang"]
devtools = ["dep:kithara-config", "dep:kithara-derive"]
[dependencies]
kithara = { default-features = false, optional = true }
kithara-config = { optional = true }
kithara-derive = { features = ["config"], optional = true }
kithara-test-utils = { default-features = false }
unimock = { workspace = true, optional = true }
[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
kithara-platform = { optional = true }
[target.'cfg(target_arch = "wasm32")'.dependencies]
kithara-test-utils = { default-features = false, features = ["subscriber"] }
wasm-bindgen-test = { workspace = true }
"#,
    )?;
    let registry = manifest["workspace"]["dependencies"]
        .as_table_mut()
        .context("consumer workspace dependencies")?;
    for name in ["unimock", "wasm-bindgen-test"] {
        registry.insert(
            name.into(),
            dependencies
                .get(name)
                .context("workspace registry dependency")?
                .clone(),
        );
    }
    let replace = |consumer: &mut toml::Value| -> Result<()> {
        for (name, dependency) in consumer.as_table_mut().context("consumer dependencies")? {
            if name == "kithara" || name.starts_with("kithara-") {
                let table = dependency
                    .as_table_mut()
                    .context("Kithara dependency table")?;
                if let Some((url, revision)) = pin {
                    table.insert("git".into(), url.into());
                    table.insert("rev".into(), revision.into());
                } else {
                    let relative = dependencies
                        .get(name)
                        .and_then(|dependency| dependency.get("path"))
                        .and_then(toml::Value::as_str)
                        .with_context(|| format!("workspace dependency path for {name}"))?;
                    let path = root.join(relative).canonicalize()?;
                    table.insert(
                        "path".into(),
                        path.to_str().context("UTF-8 dependency path")?.into(),
                    );
                }
            }
        }
        Ok(())
    };
    replace(&mut manifest["dependencies"])?;
    for (_, target) in manifest["target"]
        .as_table_mut()
        .context("consumer target dependencies")?
    {
        replace(&mut target["dependencies"])?;
    }
    toml::to_string(&manifest).context("serialize consumer manifest")
}

pub(super) fn test_binary(report: &str) -> Result<PathBuf> {
    let binaries = Message::parse_stream(report.as_bytes())
        .filter_map(|message| match message {
            Ok(Message::CompilerArtifact(artifact)) if artifact.profile.test => {
                artifact.executable.map(|path| Ok(path.into_std_path_buf()))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let [binary] = binaries.as_slice() else {
        anyhow::bail!("expected one consumer test executable, got {binaries:?}")
    };
    Ok(binary.clone())
}

pub(super) fn forbidden_paths(tree: &str) -> Result<Vec<String>> {
    ensure!(!tree.is_empty(), "empty dependency closure");
    let mut path = Vec::new();
    let mut forbidden = Vec::new();
    for line in tree.lines() {
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        let depth = line[..digits]
            .parse::<usize>()
            .context("cargo tree depth")?;
        let package = line[digits..]
            .split_whitespace()
            .next()
            .context("cargo tree package")?;
        ensure!(
            depth <= path.len(),
            "cargo tree has no parent at depth {depth}"
        );
        path.truncate(depth);
        path.push(package);
        if matches!(
            package,
            "kithara-workspace-hack"
                | "kithara-net"
                | "kithara-events"
                | "kithara-audio"
                | "kithara-play"
                | "reqwest"
                | "wreq"
                | "boring"
                | "boring2"
                | "cpal"
                | "firewheel"
                | "usdt"
        ) {
            forbidden.push(path.join(" -> "));
        }
    }
    Ok(forbidden)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::signals;

    fn fixture_package(directory: &Path, name: &str) -> Result<()> {
        fs::create_dir_all(directory)?;
        fs::write(directory.join("lib.rs"), "")?;
        fs::write(
            directory.join("Cargo.toml"),
            format!(
                "[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n[lib]\npath='lib.rs'\n[features]\ndefault=[]\ntest=[]\nmock=[]\ntemp-dir=[]\nhttp-server=[]\ntokio-rt-multi-thread=[]\nsubscriber=[]\nflash=[]\nhang=[]\nno-block=[]\nusdt=[]\nconfig=[]\n"
            ),
        )?;
        Ok(())
    }

    fn fixture(root: &Path) -> Result<(PathBuf, String)> {
        let source = root.join("source");
        fs::create_dir(&source)?;
        let mut workspace: toml::Value = toml::from_str(
            "[workspace]\nresolver='2'\nmembers=['crates/*']\n[workspace.dependencies]\n",
        )?;
        for name in ["unimock", "wasm-bindgen-test"] {
            let directory = root.join(name);
            fixture_package(&directory, name)?;
            workspace["workspace"]["dependencies"]
                .as_table_mut()
                .context("fixture dependencies")?
                .insert(
                    name.into(),
                    toml::Value::Table(toml::Table::from_iter([(
                        "path".into(),
                        directory.to_str().context("fixture path")?.into(),
                    )])),
                );
        }
        for name in [
            "kithara",
            "kithara-config",
            "kithara-derive",
            "kithara-test-utils",
            "kithara-platform",
        ] {
            fixture_package(&source.join("crates").join(name), name)?;
        }
        fs::write(source.join("Cargo.toml"), toml::to_string(&workspace)?)?;
        let originals = crate::testing::workspace::root().join("xtask/tests/fixtures");
        let fixtures = source.join("xtask/tests/fixtures");
        fs::create_dir_all(&fixtures)?;
        for name in ["test_utils.rs", "instrumentation.rs"] {
            fs::copy(originals.join(name), fixtures.join(name))?;
        }
        for arguments in [
            vec!["init", "--quiet"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "consumer source",
            ],
        ] {
            let output = kithara_devtools::common::git::workspace_command()?
                .arg("-C")
                .arg(&source)
                .args(arguments)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let output = kithara_devtools::common::git::workspace_command()?
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()?;
        ensure!(output.status.success());
        Ok((source, String::from_utf8(output.stdout)?.trim().to_owned()))
    }

    #[test]
    #[ignore = "run: just test run --lane=tooling '--narrow=package(=xtask) & test(=test_utils::consumer::tests::prepare_lock_resolves_the_real_git_pin_offline_from_the_checkout)'"]
    fn prepare_fixture_child() -> Result<()> {
        let _signals = signals();
        let cancel = child::Cancel::install()?;
        let root = PathBuf::from(env::var_os("KITHARA_PREPARE_LOCK_ROOT").context("fixture root")?);
        let directory = root.join("consumer");
        let capture = root.join("capture");
        fs::create_dir(&directory)?;
        fs::create_dir(&capture)?;
        let home = cargo::isolated_git_home(&root.join("shared"), || Ok(()))?;
        let consumer = Consumer {
            cancel: &cancel,
            directory: &directory,
            capture: &capture,
            target: &root.join("target"),
            cargo_home: &home,
        };
        consumer.prepare(&root.join("source"))?;
        let manifest = fs::read_to_string(directory.join("Cargo.toml"))?;
        assert_eq!(
            manifest
                .matches("git = \"https://example.invalid/kithara.git\"")
                .count(),
            6
        );
        assert_eq!(manifest.matches("rev = ").count(), 6);
        let lock = fs::read_to_string(directory.join("Cargo.lock"))?;
        assert!(lock.contains("git+https://example.invalid/kithara.git"));
        assert!(home.path().join("git/checkouts").is_dir());
        assert!(!root.join("shared/git").exists());
        Ok(())
    }

    #[test]
    fn prepare_lock_resolves_the_real_git_pin_offline_from_the_checkout() -> Result<()> {
        let _signals = signals();
        let cancel = child::Cancel::install()?;
        let root = tempfile::tempdir()?;
        let (_, revision) = fixture(root.path())?;
        let output = child::output(
            Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "test_utils::consumer::tests::prepare_fixture_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("KITHARA_PREPARE_LOCK_ROOT", root.path())
                .env("KITHARA_TEST_UTILS_REV", revision)
                .env(
                    "KITHARA_TEST_UTILS_GIT_URL",
                    "https://example.invalid/kithara.git",
                )
                .env("CARGO_NET_OFFLINE", "true")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE"),
            Some(&cancel),
            Duration::from_secs(30),
        )?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
