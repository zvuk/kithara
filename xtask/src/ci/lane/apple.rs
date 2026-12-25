use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools::{
    common::{git::is_valid_git_sha, tools::ToolsConfig},
    junit::parse_junit,
    test::{NextestAction, ResolvedLane},
    verdict::ChildFailure,
};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::{nextest, tools as job_tools};
use crate::{
    apple::{ios_deployment_target, require_local_framework, set_simulator_bindgen_args},
    child,
    ci::{build_cache, config::CiConfig, process::Process, verdict, xcresult},
    consts,
    test_server::TestServer,
};

/// The two Apple lanes a parameter cannot describe. Each keeps resources open
/// during a run (cache, server, or simulator). One reports the test outcome
/// instead of the build outcome.
fn preflight(process: &Process, tools: &ToolsConfig) -> Result<()> {
    process.require_os(&["macos"], "Apple")?;
    let xcodebuild = tools.program("xcodebuild");
    process.require_tools(&[
        "cargo",
        tools.program("just"),
        tools.program("kache"),
        tools.program("sccache"),
        tools.program("swift"),
        xcodebuild,
        tools.program("xcodegen"),
        tools.program("xcrun"),
    ])?;
    let version = process.capture(xcodebuild, &["-version"], "xcodebuild -version")?;
    let actual = version
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("Xcode "))
        .context("xcodebuild -version did not report an Xcode version")?;
    info!(xcode = actual, "Apple toolchain selected");
    process.run(
        xcodebuild,
        &["-checkFirstLaunchStatus"],
        "Xcode first launch readiness",
    )?;
    Ok(())
}

pub(crate) fn swift_test(
    process: &Process,
    tools: &ToolsConfig,
    swiftpm_cache: &Path,
) -> Result<()> {
    preflight(process, tools)?;
    require_local_framework(process.root())?;
    // SwiftPM writes xUnit on request, so this lane needs no conversion.
    let report = process.root().join("target/xcresult/swift-test.junit.xml");
    if let Some(parent) = report.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut command = process.command(tools.program("swift"));
    command
        .env("KITHARA_LOCAL_DEV", "1")
        .arg("test")
        .arg("--disable-xctest")
        .arg("--cache-path")
        .arg(swiftpm_cache)
        .arg("--xunit-output")
        .arg(&report)
        .args(["--skip", "PlayerConstructionTests"]);
    process.run_command(&mut command, "Swift package tests")?;

    // The native scope pool is process-global. A separate runner keeps the
    // lifecycle regression independent of every other player-owning suite.
    let lifecycle_report = process
        .root()
        .join("target/xcresult/swift-lifecycle.junit.xml");
    verdict::with_report(
        process.root(),
        "apple-swift-test-lifecycle",
        &lifecycle_report,
        || {
            let mut command = process.command(tools.program("swift"));
            command
                .env("KITHARA_LOCAL_DEV", "1")
                .args(["test", "--disable-xctest", "--skip-build"])
                .arg("--cache-path")
                .arg(swiftpm_cache)
                .arg("--xunit-output")
                .arg(&lifecycle_report)
                .args(["--filter", "PlayerConstructionTests"]);
            process.run_command(&mut command, "Swift player construction lifecycle")
        },
    )
}

/// Run simulator tests on a device of their own, with an owned fixture server
/// and cancellation cleanup.
pub(crate) fn ios_test(
    process: &Process,
    config: &CiConfig,
    tools: &ToolsConfig,
    device_name: &str,
) -> Result<()> {
    let phase = ios_phase(process)?;
    // Producer checkouts include the job ID. Target snapshots key that path,
    // so no later producer can restore one. Retained slots still serve retries.
    match phase {
        IosPhase::Whole => ios_simulator_tests(
            process,
            config,
            tools,
            SimulatorRun {
                device_name,
                from_archive: false,
            },
        ),
        IosPhase::Produce => ios_produce(process, config, tools),
        IosPhase::Consume => ios_consume(process, config, tools, device_name),
    }
}

#[derive(Clone, Copy)]
struct SimulatorRun<'a> {
    device_name: &'a str,
    from_archive: bool,
}

fn ios_simulator_tests(
    process: &Process,
    config: &CiConfig,
    tools: &ToolsConfig,
    run: SimulatorRun<'_>,
) -> Result<()> {
    let SimulatorRun {
        device_name,
        from_archive,
    } = run;
    let artifacts = process.root().join(consts::IOS_ARTIFACTS_DIR);
    if !process.is_recording() {
        match fs::remove_dir_all(&artifacts) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("remove previous iOS diagnostics"),
        }
    }
    preflight(process, tools)?;
    let cancel = child::Cancel::install()?;
    let formatter = prepare_formatter(process, config, &cancel)?;
    let nextest_bin = nextest::prepare(process, &config.pins, tools.program("cargo"))?;
    let server = TestServer::start(process, &artifacts.join("test-server.log"), Some(&cancel))?;
    let simulator = Simulator::create(
        process,
        tools.program("xcrun"),
        device_name,
        &config.pins.ios_simulator_device_type,
    )?;
    run_on_simulator(
        simulator,
        server,
        tools,
        &formatter,
        nextest_bin.as_deref(),
        &cancel,
        from_archive,
    )
}

fn run_on_simulator(
    simulator: Simulator<'_>,
    server: TestServer,
    tools: &ToolsConfig,
    formatter: &Path,
    nextest_bin: Option<&Path>,
    cancel: &child::Cancel,
    from_archive: bool,
) -> Result<()> {
    let outcome = simulator.boot(cancel).and_then(|()| {
        ios_swift_tests(
            &simulator,
            tools,
            server.url(),
            formatter,
            cancel,
            from_archive,
        )
        .and_then(|()| {
            ios_rust_tests(
                &simulator,
                tools,
                nextest_bin,
                server.url(),
                cancel,
                from_archive,
            )
        })
    });
    let stopped = server.stop();
    let deleted = simulator.delete();
    if stopped.is_ok() && deleted.is_ok() {
        info!("iOS test resources released");
    } else {
        warn!(server = ?stopped, simulator = ?deleted, "iOS test cleanup failed");
    }
    outcome.and(stopped).and(deleted)
}

fn ios_swift_tests(
    simulator: &Simulator<'_>,
    tools: &ToolsConfig,
    server_url: &str,
    formatter: &Path,
    cancel: &child::Cancel,
    from_archive: bool,
) -> Result<()> {
    let process = simulator.process;
    let mut command = process.command(tools.program("just"));
    command
        .env("KITHARA_IOS_DESTINATION", simulator.destination())
        .env("KITHARA_IOS_RESULT_DIR", consts::IOS_ARTIFACTS_DIR)
        .env("KITHARA_IOS_XCBEAUTIFY", formatter)
        .env("KITHARA_LOCAL_DEV", "1")
        .env("KITHARA_TEST_SERVER_URL", server_url)
        // The framework comes from the producer; this job only runs its suite.
        .args(["platform", "apple", "test", "--skip-build"]);
    if from_archive {
        command.env("KITHARA_IOS_XCODE_ACTION", "test-without-building");
    }
    let swift = run_owned(process, &mut command, "iOS Swift tests", cancel);
    let bundle = process
        .root()
        .join(consts::IOS_ARTIFACTS_DIR)
        .join(consts::IOS_RESULT_BUNDLE);
    let report = if bundle.exists() {
        xcresult::write_junit(
            process,
            tools.program("xcrun"),
            &bundle,
            &process.root().join(consts::IOS_SWIFT_JUNIT),
        )
    } else {
        ensure!(
            process.is_recording() || swift.is_err(),
            "iOS Swift tests produced no XCResult"
        );
        Ok(())
    };
    if let Err(error) = &report
        && swift.is_err()
    {
        warn!(%error, "could not convert the failed Swift attempt to JUnit");
    }
    swift.and(report)
}

fn ios_rust_tests(
    simulator: &Simulator<'_>,
    tools: &ToolsConfig,
    nextest_bin: Option<&Path>,
    server_url: &str,
    cancel: &child::Cancel,
    from_archive: bool,
) -> Result<()> {
    if from_archive {
        return ios_rust_from_archive(simulator, tools, nextest_bin, server_url, cancel);
    }
    let process = simulator.process;
    let mut command = process.command(tools.program("just"));
    command.args([
        "test",
        "run",
        "--lane=apple",
        "--platform=ios",
        "--net-backend=apple",
        "--target",
        consts::IOS_SIMULATOR_TARGET,
        "--profile",
        "ios",
        "--no-tests=fail",
    ]);
    if let Some(bin) = nextest_bin {
        nextest::prepend(&mut command, bin)?;
    }
    run_ios_rust_command(simulator, &mut command, server_url, cancel, true)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IosPhase {
    Whole,
    Produce,
    Consume,
}

fn ios_phase(process: &Process) -> Result<IosPhase> {
    match process
        .environment_var("KITHARA_CI_PHASE")
        .and_then(|value| value.into_string().ok())
        .as_deref()
    {
        None => Ok(IosPhase::Whole),
        Some("produce") => Ok(IosPhase::Produce),
        Some("consume") => Ok(IosPhase::Consume),
        Some(other) => bail!("KITHARA_CI_PHASE `{other}` is not produce or consume"),
    }
}

fn ios_produce(process: &Process, config: &CiConfig, tools: &ToolsConfig) -> Result<()> {
    preflight(process, tools)?;
    let cancel = child::Cancel::install()?;
    let formatter = prepare_formatter(process, config, &cancel)?;
    let nextest_bin = nextest::prepare(process, &config.pins, tools.program("cargo"))?;
    let mut swift = process.command(tools.program("just"));
    swift
        .env("KITHARA_IOS_XCODE_ACTION", "build-for-testing")
        .env("KITHARA_IOS_DESTINATION", "generic/platform=iOS Simulator")
        .env("KITHARA_IOS_XCBEAUTIFY", &formatter)
        .env("KITHARA_LOCAL_DEV", "1")
        .args(["platform", "apple", "test", "--skip-build"]);
    run_owned(process, &mut swift, "iOS Swift build-for-testing", &cancel)?;
    if process.is_recording() {
        let mut rust = process.command(tools.program("just"));
        rust.args(["test", "run", "--lane=apple", "--platform=ios", "--no-run"]);
        return run_owned(process, &mut rust, "iOS Rust archive", &cancel);
    }
    let archive = ios_archive_path(process);
    if let Some(parent) = archive.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let sdk = process.capture(
        tools.program("xcrun"),
        &["--sdk", "iphonesimulator", "--show-sdk-path"],
        "locate the iOS Simulator SDK",
    )?;
    let mut command = ios_archive_command(process, &archive)?;
    command.env(
        "IPHONEOS_DEPLOYMENT_TARGET",
        ios_deployment_target(process.root())?,
    );
    set_simulator_bindgen_args(&mut command, Path::new(sdk.trim()))?;
    if let Some(bin) = nextest_bin.as_deref() {
        nextest::prepend(&mut command, bin)?;
    }
    run_owned(process, &mut command, "iOS Rust archive", &cancel)?;
    require_xctestrun(process)?;
    publish_ios_build(process, &archive)
}

fn ios_consume(
    process: &Process,
    config: &CiConfig,
    tools: &ToolsConfig,
    device_name: &str,
) -> Result<()> {
    if !process.is_recording() {
        require_ios_build(process)?;
    }
    ios_simulator_tests(
        process,
        config,
        tools,
        SimulatorRun {
            device_name,
            from_archive: true,
        },
    )?;
    if !process.is_recording() {
        build_cache::release_ios_build(&ios_build_root(process))?;
    }
    Ok(())
}

fn ios_rust_from_archive(
    simulator: &Simulator<'_>,
    tools: &ToolsConfig,
    nextest_bin: Option<&Path>,
    server_url: &str,
    cancel: &child::Cancel,
) -> Result<()> {
    let process = simulator.process;
    let archive = ios_archive_path(process);
    let mut command = if process.is_recording() {
        let mut command = process.command(tools.program("just"));
        command.args([
            "test",
            "run",
            "--lane=apple",
            "--platform=ios",
            "--profile",
            "ios",
            "--no-tests=fail",
            "--archive-file",
        ]);
        command.arg(archive);
        command
    } else {
        let mut command = ios_replay_command(process, &archive)?;
        if let Some(bin) = nextest_bin {
            nextest::prepend(&mut command, bin)?;
        }
        command
    };
    run_ios_rust_command(
        simulator,
        &mut command,
        server_url,
        cancel,
        !process.is_recording(),
    )
}

fn ios_sim_runner(xcrun: &str, uuid: &str, core_simctl: &Path, is_recording: bool) -> String {
    if !is_recording && xcrun == "xcrun" && core_simctl.is_file() {
        format!("{} spawn {uuid}", core_simctl.display())
    } else {
        format!("{xcrun} simctl spawn {uuid}")
    }
}

/// Shared Simulator SDK lookup, bindgen/env setup, and `JUnit` verdict for
/// iOS Rust tests. Removes `SDKROOT` because Cargo builds host dependencies
/// beside the simulator target.
fn run_ios_rust_command(
    simulator: &Simulator<'_>,
    command: &mut Command,
    server_url: &str,
    cancel: &child::Cancel,
    configure_sdk: bool,
) -> Result<()> {
    let process = simulator.process;
    if configure_sdk {
        let sdk = process.capture(
            simulator.xcrun,
            &["--sdk", "iphonesimulator", "--show-sdk-path"],
            "locate the iOS Simulator SDK",
        )?;
        set_simulator_bindgen_args(command, Path::new(sdk.trim()))?;
    }
    command
        .env(
            "CARGO_TARGET_AARCH64_APPLE_IOS_SIM_RUNNER",
            ios_sim_runner(
                simulator.xcrun,
                &simulator.uuid,
                Path::new(consts::CORE_SIMULATOR_SIMCTL),
                process.is_recording(),
            ),
        )
        .env(
            "IPHONEOS_DEPLOYMENT_TARGET",
            ios_deployment_target(process.root())?,
        )
        .env("SIMCTL_CHILD_KITHARA_TEST_SERVER_URL", server_url)
        .env_remove("SDKROOT");
    for name in consts::IOS_TIMEOUT_ENV_VARS {
        if let Some(value) = process.job_text(name) {
            command.env(format!("SIMCTL_CHILD_{name}"), value);
        }
    }
    let report = process.root().join(consts::IOS_RUST_JUNIT);
    if process.is_recording() {
        return run_owned(process, command, "iOS Rust tests", cancel);
    }
    verdict::with_report(process.root(), consts::IOS_RUST_REPORT, &report, || {
        run_owned(process, command, "iOS Rust tests", cancel)?;
        let xml = fs::read_to_string(&report)
            .with_context(|| format!("read iOS Rust JUnit at {}", report.display()))?;
        let cases = parse_junit(&xml).context("invalid iOS Rust JUnit")?;
        ensure!(!cases.is_empty(), "iOS Rust JUnit has no executed cases");
        if let Some(case) = cases.iter().find(|case| case.failing()) {
            bail!(
                "iOS Rust JUnit reports a failure in {} {}",
                case.suite,
                case.name
            );
        }
        Ok(())
    })
}

fn ios_build_root(process: &Process) -> PathBuf {
    process
        .environment_path("CARGO_TARGET_DIR")
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| process.target_dir())
}

fn ios_archive_path(process: &Process) -> PathBuf {
    ios_build_root(process).join("ios-measured/rust.tar.zst")
}

fn ios_lane_args() -> Vec<String> {
    [
        "--lane=apple",
        "--platform=ios",
        "--net-backend=apple",
        "--target",
        consts::IOS_SIMULATOR_TARGET,
        "--profile",
        consts::IOS_NEXTEST_PROFILE,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn ios_resolved_lane(process: &Process) -> Result<(ResolvedLane, Vec<String>)> {
    let project = kithara_devtools::common::project::ProjectConfig::load(process.root())?;
    kithara_devtools::test::resolve_lane_for_workspace(
        &project,
        process.root(),
        &ios_lane_args(),
        kithara_test_args::discovery::test_targets_for_platform,
    )
}

fn ios_archive_command(process: &Process, archive: &Path) -> Result<Command> {
    let (lane, build) = ios_resolved_lane(process)?;
    let mut command = lane.command(NextestAction::Archive, &build)?;
    command.arg("--archive-file").arg(archive);
    Ok(process.configured_command(command))
}

fn ios_replay_command(process: &Process, archive: &Path) -> Result<Command> {
    let (lane, _) = ios_resolved_lane(process)?;
    let runtime = ["--profile", consts::IOS_NEXTEST_PROFILE, "--no-tests=fail"].map(str::to_owned);
    let command = lane.command_from_archive(NextestAction::Run, archive, &runtime)?;
    Ok(process.configured_command(command))
}

fn publish_ios_build(process: &Process, archive: &Path) -> Result<()> {
    let source =
        utf8_var(process, "CI_COMMIT_SHA").context("the iOS archive needs CI_COMMIT_SHA")?;
    ensure!(
        is_valid_git_sha(&source),
        "CI_COMMIT_SHA `{source}` is not the commit that compiled the iOS suite"
    );
    let checkout = process
        .root()
        .canonicalize()
        .with_context(|| format!("canonicalize {}", process.root().display()))?;
    let checkout = checkout
        .to_str()
        .context("the iOS producer checkout is not utf-8")?;
    let digest = ios_archive_sha256(archive)?;
    let dotenv = process.root().join(".ci-artifacts/ios/clone.env");
    if let Some(parent) = dotenv.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    build_cache::retain_ios_build(&ios_build_root(process))?;
    fs::write(
        &dotenv,
        format!(
            "GIT_CLONE_PATH={checkout}\nKITHARA_IOS_SOURCE={source}\nKITHARA_IOS_ARCHIVE_SHA256={digest}\n"
        ),
    )
    .with_context(|| format!("write {}", dotenv.display()))
}

fn require_ios_build(process: &Process) -> Result<()> {
    let exported = utf8_var(process, "GIT_CLONE_PATH").context(
        "the iOS consumer needs GIT_CLONE_PATH from the producer dotenv; refusing another checkout",
    )?;
    let expected = Path::new(&exported)
        .canonicalize()
        .with_context(|| format!("canonicalize producer checkout {exported}"))?;
    let here = process
        .root()
        .canonicalize()
        .with_context(|| format!("canonicalize {}", process.root().display()))?;
    if expected != here {
        bail!(
            "consumer checkout {} is not the producer checkout {}",
            here.display(),
            expected.display()
        );
    }
    let source = utf8_var(process, "KITHARA_IOS_SOURCE")
        .context("the iOS consumer needs KITHARA_IOS_SOURCE from the producer dotenv")?;
    let sha = utf8_var(process, "CI_COMMIT_SHA").context("the iOS consumer needs CI_COMMIT_SHA")?;
    if source != sha {
        bail!("iOS archive was built from {source}, this job is {sha}");
    }
    let expected_digest = utf8_var(process, "KITHARA_IOS_ARCHIVE_SHA256")
        .context("the iOS consumer needs KITHARA_IOS_ARCHIVE_SHA256")?;
    let archive = ios_archive_path(process);
    let actual = ios_archive_sha256(&archive)?;
    if actual != expected_digest {
        bail!("iOS Rust archive contents do not match the producer receipt");
    }
    require_xctestrun(process)
}

fn ios_archive_sha256(archive: &Path) -> Result<String> {
    Ok(hex::encode(Sha256::digest(
        fs::read(archive)
            .with_context(|| format!("read iOS Rust archive {}", archive.display()))?,
    )))
}

fn utf8_var(process: &Process, name: &str) -> Option<String> {
    process
        .environment_var(name)
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
}

fn require_xctestrun(process: &Process) -> Result<()> {
    let root = crate::apple::derived_data_path(process);
    if crate::apple::xctestrun_present(&root)? {
        return Ok(());
    }
    bail!(
        "iOS build-for-testing left no xctestrun under {}",
        root.display()
    )
}

fn run_owned(
    process: &Process,
    command: &mut Command,
    label: &str,
    cancel: &child::Cancel,
) -> Result<()> {
    child::check(Some(cancel))?;
    child::isolate(command);
    if let Some(mut command) = process.spawn(command, label)? {
        info!(step = label, "starting");
        let status = child::supervise(&mut command, Some(cancel), None)?;
        if !status.success() {
            return Err(ChildFailure::inherited(label.to_owned(), status.code()));
        }
    }
    Ok(())
}

fn prepare_formatter(
    process: &Process,
    config: &CiConfig,
    cancel: &child::Cancel,
) -> Result<PathBuf> {
    if process.is_recording() {
        return Ok("<xcbeautify>".into());
    }
    let started = Instant::now();
    let version = &config.pins.xcbeautify_version;
    let digest = &config.pins.xcbeautify_macos_universal_sha256;
    let version_key = cargo_metadata::semver::Version::parse(version)
        .context("xcbeautify pin must be an exact semantic version")?;
    let key = format!("{version_key}-{digest}");
    let cache = job_tools::cache_directory(process, "xcbeautify")?;
    let root = cache.join(&key);
    let executable = root.join("xcbeautify");
    let installed = {
        let _lock = job_tools::lock_installation(&cache, "xcbeautify", &key)?;
        child::check(Some(cancel))?;
        let installed = !job_tools::present(&executable)?;
        if installed {
            let temp = tempfile::tempdir_in(&cache)?;
            install_formatter(process, config, temp.path(), cancel)?;
            let release = temp.path().join("release");
            ensure!(
                job_tools::present(&release.join("xcbeautify"))?,
                "xcbeautify {version} archive has no release/xcbeautify"
            );
            fs::create_dir_all(&root)?;
            fs::rename(release.join("xcbeautify"), &executable)
                .context("publish pinned xcbeautify")?;
        }
        installed
    };
    process.note_cache(
        "xcbeautify tool",
        if installed { "installed" } else { "reused" },
        format!(
            "{version} at {} in {:.1} s",
            executable.display(),
            started.elapsed().as_secs_f64()
        ),
    );
    Ok(executable)
}

fn install_formatter(
    process: &Process,
    config: &CiConfig,
    dir: &Path,
    cancel: &child::Cancel,
) -> Result<()> {
    let version = &config.pins.xcbeautify_version;
    let url = format!(
        "https://github.com/cpisciotta/xcbeautify/releases/download/{version}/xcbeautify-{version}-universal-apple-macosx.zip"
    );
    let archive = dir.join("xcbeautify.zip");
    run_owned(
        process,
        process
            .command("/usr/bin/curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--max-time",
                consts::XCBEAUTIFY_DOWNLOAD_TIMEOUT_SECS,
                "--output",
            ])
            .arg(&archive)
            .arg(url),
        "download pinned xcbeautify",
        cancel,
    )?;
    let actual = hex::encode(Sha256::digest(fs::read(&archive)?));
    ensure!(
        actual == config.pins.xcbeautify_macos_universal_sha256,
        "xcbeautify {version} checksum mismatch: {actual}"
    );
    run_owned(
        process,
        process
            .command("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&archive)
            .arg(dir),
        "extract pinned xcbeautify",
        cancel,
    )
}

/// A simulator the lane created for one run. Devices accumulate retired app
/// containers and symbol caches, so each lives for one run. It is deleted at
/// exit and replaced if a killed run left it behind.
struct Simulator<'a> {
    process: &'a Process,
    xcrun: &'a str,
    uuid: String,
    live: bool,
}

impl<'a> Simulator<'a> {
    fn create(process: &'a Process, xcrun: &'a str, name: &str, device_type: &str) -> Result<Self> {
        let name = simulator_name(process, name)?;
        process.ensure(
            xcrun,
            &["simctl", "delete", &name],
            "delete the simulator a killed run left",
            device_absent,
        )?;
        let uuid = process.capture(
            xcrun,
            &["simctl", "create", &name, device_type],
            "create the run's simulator",
        )?;
        Ok(Self {
            process,
            xcrun,
            uuid: uuid.trim().to_owned(),
            live: true,
        })
    }

    /// The `xcodebuild` destination naming this device and no other.
    fn destination(&self) -> String {
        format!("platform=iOS Simulator,id={}", self.uuid)
    }

    fn boot(&self, cancel: &child::Cancel) -> Result<()> {
        run_owned(
            self.process,
            self.process
                .command(self.xcrun)
                .args(["simctl", "bootstatus", &self.uuid, "-b"]),
            "boot the run's iOS simulator",
            cancel,
        )?;
        let runtime = self.process.capture(
            self.xcrun,
            &["simctl", "getenv", &self.uuid, "SIMULATOR_RUNTIME_VERSION"],
            "read the iOS simulator runtime",
        )?;
        info!(uuid = %self.uuid, runtime = runtime.trim(), target = consts::IOS_SIMULATOR_TARGET, "iOS simulator selected");
        Ok(())
    }

    /// [`Drop`] does the same, logging rather than returning, for a run that
    /// leaves early.
    fn delete(mut self) -> Result<()> {
        self.take_down()
    }

    fn take_down(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.live) {
            return Ok(());
        }
        self.process.run(
            self.xcrun,
            &["simctl", "delete", &self.uuid],
            "delete the run's simulator",
        )
    }
}

/// A registration owns one live job per slot. Reusing its name also reaps the
/// simulator a killed predecessor left, without touching another slot's device.
fn simulator_name(process: &Process, base: &str) -> Result<String> {
    match (
        process.job_var("CI_RUNNER_ID"),
        process.job_var("CI_CONCURRENT_ID"),
    ) {
        (None, None)
            if process.job_var("GITLAB_CI").as_deref() != Some(std::ffi::OsStr::new("true")) =>
        {
            Ok(base.to_owned())
        }
        (Some(runner), Some(slot)) => {
            let runner = runner.to_str().context("CI_RUNNER_ID is not UTF-8")?;
            let slot = slot.to_str().context("CI_CONCURRENT_ID is not UTF-8")?;
            ensure!(
                !runner.is_empty()
                    && !slot.is_empty()
                    && runner.bytes().all(|byte| byte.is_ascii_digit())
                    && slot.bytes().all(|byte| byte.is_ascii_digit()),
                "the simulator needs decimal CI_RUNNER_ID and CI_CONCURRENT_ID"
            );
            Ok(format!("{base}-{runner}-{slot}"))
        }
        _ => bail!("the simulator needs both CI_RUNNER_ID and CI_CONCURRENT_ID"),
    }
}

impl Drop for Simulator<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.take_down() {
            warn!(%error, uuid = %self.uuid, "the run's simulator was not deleted");
        }
    }
}

/// `simctl` refuses to delete a device that does not exist, which is the state
/// the delete is there to reach.
fn device_absent(output: &Output) -> bool {
    output.status.code() == Some(consts::SIMCTL_INVALID_DEVICE_EXIT)
        && String::from_utf8_lossy(&output.stderr).contains(consts::SIMCTL_INVALID_DEVICE)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        thread,
    };

    use anyhow::{Context, Result};
    use kithara_devtools::common::tools::ToolsConfig;
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};

    use self::consts::{SERVER_READY_TIMEOUT, UUID};
    use super::{Simulator, ios_sim_runner, ios_test, run_on_simulator};
    use crate::{
        child::Cancel,
        ci::{
            config::fixture,
            process::{Process, Recording},
        },
        consts::{IOS_RUST_JUNIT, IOS_SWIFT_JUNIT},
        test_server::TestServer,
        testing::{install_script, signals},
    };

    mod consts {
        use std::time::Duration;

        pub(super) const SERVER_READY_TIMEOUT: Duration = Duration::from_secs(10);
        pub(super) const UUID: &str = "5F1C0B6E-0000-4000-8000-000000000001";
    }

    const APPLE_MANIFEST: &str = r#"
[workspace.metadata.apple]
framework-name = "Fixture"
bundle-id = "test.fixture"
short-version = "1.0"
deployment-target = "17.3"
"#;

    #[cfg(target_os = "macos")]
    #[test]
    fn ios_produce_reaches_preflight_without_a_snapshot_client() {
        let _signals = signals();
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        for tool in [
            "cargo",
            "just",
            "kache",
            "sccache",
            "swift",
            "xcodebuild",
            "xcodegen",
            "xcrun",
        ] {
            crate::testing::install_double(&bin, tool);
        }
        let process = Process::new(
            directory.path(),
            BTreeMap::from([
                ("PATH".into(), bin.into_os_string()),
                ("KITHARA_CI_PHASE".into(), "produce".into()),
                (
                    "KITHARA_TEST_STDOUT".into(),
                    "Xcode 99.1\nBuild version fixture".into(),
                ),
                (
                    "KITHARA_TEST_RULES".into(),
                    "xcodebuild:-checkFirstLaunchStatus:*=69".into(),
                ),
            ]),
        );

        let error = ios_test(&process, &fixture(), &ToolsConfig::default(), "unused").unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<kithara_devtools::verdict::ChildFailure>()
                .unwrap()
                .exit_code(),
            69
        );
    }

    #[test]
    fn an_initialized_xcode_is_not_rejected_for_its_version() {
        let directory = tempfile::tempdir().unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["xcodebuild", "-version"],
                "Xcode 99.1\nBuild version 99A1\n",
            ),
        );
        super::preflight(&process, &ToolsConfig::default()).unwrap();
        let recording = process.recorded().unwrap();
        assert!(
            recording
                .steps()
                .iter()
                .any(|step| step.args == ["-checkFirstLaunchStatus"])
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_uninitialized_xcode_stops_before_building() {
        let _signals = signals();
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        for tool in [
            "cargo",
            "just",
            "kache",
            "sccache",
            "swift",
            "xcodebuild",
            "xcodegen",
            "xcrun",
        ] {
            crate::testing::install_double(&bin, tool);
        }
        let process = Process::new(
            directory.path(),
            BTreeMap::from([
                ("PATH".into(), bin.into_os_string()),
                (
                    "KITHARA_TEST_STDOUT".into(),
                    "Xcode 99.1\nBuild version 99A1".into(),
                ),
                (
                    "KITHARA_TEST_RULES".into(),
                    "xcodebuild:-checkFirstLaunchStatus:*=69".into(),
                ),
            ]),
        );
        let error = super::preflight(&process, &ToolsConfig::default()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Xcode first launch readiness failed (exit code 69)"),
            "{error:#}"
        );
    }

    #[test]
    fn swift_tests_require_the_producer_framework_and_never_rebuild_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let tools = ToolsConfig::default();
        let process = Process::recording(
            root,
            Recording::default().with_reply(
                &["xcodebuild", "-version"],
                "Xcode 99.1\nBuild version 99A1",
            ),
        );
        let missing = super::swift_test(&process, &tools, root).unwrap_err();
        assert!(missing.to_string().contains("XCFramework"));
        fs::create_dir_all(root.join("apple/KitharaFFIInternal.xcframework")).unwrap();
        super::swift_test(&process, &tools, root).unwrap();
        let recording = process.recorded().unwrap();
        assert!(recording.steps().iter().all(|step| step.program != "just"));
        let mut swift = recording
            .steps()
            .iter()
            .filter(|step| step.program == "swift");
        let test = swift.next().unwrap();
        assert_eq!(test.program, "swift");
        assert_eq!(test.args[..2], ["test", "--disable-xctest"]);
        assert_eq!(test.env["KITHARA_LOCAL_DEV"], "1");
        assert_eq!(
            test.args[test.args.len() - 2..],
            ["--skip", "PlayerConstructionTests"]
        );
        let lifecycle = swift.next().unwrap();
        assert!(swift.next().is_none());
        assert_eq!(
            lifecycle.args[..3],
            ["test", "--disable-xctest", "--skip-build"]
        );
        assert_eq!(lifecycle.env["KITHARA_LOCAL_DEV"], "1");
        assert_eq!(
            lifecycle.args[lifecycle.args.len() - 2..],
            ["--filter", "PlayerConstructionTests"]
        );
        assert!(
            test.args
                .iter()
                .any(|arg| arg.ends_with("swift-test.junit.xml"))
        );
        assert!(
            lifecycle
                .args
                .iter()
                .any(|arg| arg.ends_with("swift-lifecycle.junit.xml"))
        );
    }

    #[test]
    fn ios_produce_builds_without_booting_a_simulator() {
        let _signals = signals();
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Cargo.toml"), APPLE_MANIFEST).unwrap();
        let config = fixture();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_env("KITHARA_CI_PHASE", "produce")
                .with_reply(
                    &["xcodebuild", "-version"],
                    "Xcode 99.1\nBuild version 99A1",
                ),
        );

        ios_test(&process, &config, &ToolsConfig::default(), "project-lane").unwrap();

        let recording = process.recorded().unwrap();
        let steps = recording.steps();
        assert!(
            steps
                .iter()
                .all(|step| step.args != ["simctl", "create", "project-lane", "type"]),
            "the producer does not boot a simulator"
        );
        let suite = steps
            .iter()
            .find(|step| step.args == ["platform", "apple", "test", "--skip-build"])
            .unwrap();
        assert_eq!(suite.env["KITHARA_IOS_XCODE_ACTION"], "build-for-testing");
        assert_eq!(
            suite.env["KITHARA_IOS_DESTINATION"],
            "generic/platform=iOS Simulator"
        );
        let rust = steps
            .iter()
            .find(|step| step.label == "iOS Rust archive")
            .unwrap();
        assert!(rust.args.iter().any(|arg| arg == "--no-run"));
    }

    #[test]
    fn ios_consume_runs_the_archive_without_cargo_opts() {
        let _signals = signals();
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Cargo.toml"), APPLE_MANIFEST).unwrap();
        let config = fixture();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_env("KITHARA_CI_PHASE", "consume")
                .with_reply(
                    &["xcodebuild", "-version"],
                    "Xcode 99.1\nBuild version 99A1",
                )
                .with_reply(&["xcrun", "simctl", "create"], UUID),
        );

        ios_test(&process, &config, &ToolsConfig::default(), "project-lane").unwrap();

        let recording = process.recorded().unwrap();
        let steps = recording.steps();
        let suite = steps
            .iter()
            .find(|step| step.args == ["platform", "apple", "test", "--skip-build"])
            .unwrap();
        assert_eq!(
            suite.env["KITHARA_IOS_XCODE_ACTION"],
            "test-without-building"
        );
        let rust = steps
            .iter()
            .find(|step| step.label == "iOS Rust tests")
            .unwrap();
        assert!(rust.args.iter().any(|arg| arg == "--archive-file"));
        assert!(rust.args.iter().all(|arg| {
            arg != "-p" && arg != "--package" && arg != "--target" && arg != "--features"
        }));
        assert_eq!(steps.last().unwrap().args, ["simctl", "delete", UUID]);
    }

    #[test]
    fn ios_receipt_checks_the_canonical_xcode_slot_not_alias_decoys() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let checkout = directory.path().join("apple-ios-test/11509903");
        let (target, xctestrun) = ios_attempt_layout(&checkout)?;
        let producer = ios_receipt_process(&checkout, &target);
        let archive = super::ios_archive_path(&producer);
        fs::create_dir_all(archive.parent().context("archive parent")?)?;
        fs::write(&archive, "compiled archive bytes")?;
        let consumer = assert_ios_publication(&checkout, &target, &archive)?;
        fs::remove_file(xctestrun)?;
        for root in [
            target.join(crate::consts::APPLE_DERIVED_DATA_DIR),
            crate::ci::apple_derived_data_beside(&target).context("alias sibling")?,
        ] {
            fs::create_dir_all(&root)?;
            fs::write(root.join("stale.xctestrun"), "not this producer's build")?;
        }
        assert!(super::require_ios_build(&consumer).is_err());
        Ok(())
    }

    fn ios_attempt_layout(checkout: &Path) -> Result<(PathBuf, PathBuf)> {
        fs::create_dir_all(checkout)?;
        let cache = checkout
            .parent()
            .context("checkout parent")?
            .join(".kithara.target");
        let slot = cache.join("apple-ios-test-0");
        fs::create_dir_all(&slot)?;
        std::os::unix::fs::symlink(&slot, cache.join("build"))?;
        std::os::unix::fs::symlink(&slot, checkout.join("target"))?;
        let xctestrun =
            cache.join("apple-ios-test-0.apple-derived-data/Build/Products/suite.xctestrun");
        fs::create_dir_all(xctestrun.parent().context("xctestrun parent")?)?;
        fs::write(&xctestrun, "Xcode build-for-testing output")?;
        Ok((checkout.join("../.kithara.target/build"), xctestrun))
    }

    fn ios_receipt_process(checkout: &Path, target: &Path) -> Process {
        Process::new(
            checkout,
            BTreeMap::from([
                ("CARGO_TARGET_DIR".into(), target.as_os_str().to_os_string()),
                (
                    "CI_COMMIT_SHA".into(),
                    "0123456789abcdef0123456789abcdef01234567".into(),
                ),
            ]),
        )
    }

    fn assert_ios_publication(checkout: &Path, target: &Path, archive: &Path) -> Result<Process> {
        let producer = ios_receipt_process(checkout, target);
        super::require_xctestrun(&producer)?;
        super::publish_ios_build(&producer, archive)?;
        let slot = target.canonicalize()?;
        let cache = slot.parent().context("published iOS build root")?;
        super::build_cache::enforce_budget(&[cache.to_path_buf()], 0)?;
        let dotenv = fs::read_to_string(checkout.join(".ci-artifacts/ios/clone.env"))?;
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(fs::read(archive)?));
        assert_eq!(
            dotenv,
            format!(
                "GIT_CLONE_PATH={}\nKITHARA_IOS_SOURCE=0123456789abcdef0123456789abcdef01234567\nKITHARA_IOS_ARCHIVE_SHA256={digest}\n",
                checkout.canonicalize()?.display()
            )
        );
        let mut vars = BTreeMap::from([
            ("CARGO_TARGET_DIR".into(), target.as_os_str().to_os_string()),
            (
                "CI_COMMIT_SHA".into(),
                "0123456789abcdef0123456789abcdef01234567".into(),
            ),
        ]);
        for line in dotenv.lines() {
            let (name, value) = line.split_once('=').context("dotenv binding")?;
            vars.insert(name.into(), value.into());
        }
        let consumer = Process::new(checkout, vars);
        super::require_ios_build(&consumer)?;
        Ok(consumer)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ios_phase_commands_execute_the_pinned_nextest_contract() -> Result<()> {
        use kithara_devtools::test::{NextestAction, inventory_args};

        let project = crate::testing::workspace::root();
        let pins = fixture().pins;
        let version = std::process::Command::new("cargo-nextest")
            .args(["nextest", "--version"])
            .output()?;
        assert!(version.status.success());
        assert!(
            String::from_utf8_lossy(&version.stdout).starts_with(&format!(
                "cargo-nextest {} ",
                pins.cargo_tool_version("cargo-nextest")?
            ))
        );
        let planning = Process::new(&project, BTreeMap::new());
        let (lane, _) = super::ios_resolved_lane(&planning)?;
        let directory = nextest_phase_fixture(&project, &lane.features)?;
        let checkout = directory.path().join("checkout");
        let root = checkout.as_path();
        let (target, _) = ios_attempt_layout(root)?;
        let process = Process::new(
            &project,
            BTreeMap::from([("CARGO_TARGET_DIR".into(), target.clone().into_os_string())]),
        )
        .with_toolchain(&pins.stable_toolchain);
        let archive = super::ios_archive_path(&ios_receipt_process(root, &target));
        fs::create_dir_all(archive.parent().context("archive parent")?)?;
        let mut invalid = super::ios_archive_command(&process, &archive)?;
        invalid.current_dir(root).arg("--no-tests=fail");
        let output = invalid.output()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("unexpected argument '--no-tests'")
        );
        assert!(!archive.exists());
        let mut build = super::ios_archive_command(&process, &archive)?;
        build.current_dir(root);
        phase_cli(&mut build)?;
        assert!(archive.is_file());
        assert_ios_publication(root, &target, &archive)?;
        let runtime = [
            "--profile",
            crate::consts::IOS_NEXTEST_PROFILE,
            "--no-tests=fail",
        ]
        .map(str::to_owned);
        let mut list =
            lane.command_from_archive(NextestAction::List, &archive, &inventory_args(&runtime)?)?;
        list.current_dir(root)
            .env("CARGO", "/usr/bin/false")
            .args(["--list-type", "binaries-only"]);
        let output = phase_cli(&mut list)?;
        assert!(!output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(crate::consts::IOS_SIMULATOR_TARGET)
        );

        assert_native_replay_contract(&process, &lane, root, &archive, &runtime)
    }

    #[cfg(target_os = "macos")]
    fn assert_native_replay_contract(
        process: &Process,
        lane: &super::ResolvedLane,
        root: &Path,
        archive: &Path,
        runtime: &[String],
    ) -> Result<()> {
        use kithara_devtools::test::NextestAction;
        // Native fixture execution proves selection/JUnit without booting a simulator.
        let host = std::process::Command::new("rustc").arg("-vV").output()?;
        let host = String::from_utf8(host.stdout)?;
        let host = host
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .context("rustc host")?;
        let host_archive = root.join("host.tar.zst");
        let build_args = [
            "--target",
            host,
            "--profile",
            crate::consts::IOS_NEXTEST_PROFILE,
        ]
        .map(str::to_owned);
        let mut build = lane.command(NextestAction::Archive, &build_args)?;
        build
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .arg("--archive-file")
            .arg(&host_archive);
        phase_cli(&mut build)?;
        let ios_replay = super::ios_replay_command(process, archive)?;
        let mut run = super::ios_replay_command(process, &host_archive)?;
        let ios_args = ios_replay.get_args().collect::<Vec<_>>();
        let host_args = run.get_args().collect::<Vec<_>>();
        assert_eq!(
            &ios_args[..ios_args.len() - 1],
            &host_args[..host_args.len() - 1]
        );
        run.current_dir(root).env("CARGO", "/usr/bin/false");
        phase_cli(&mut run)?;
        let xml = fs::read_to_string(root.join("target/nextest/ios/junit.xml"))?;
        let cases = kithara_devtools::junit::parse_junit(&xml)?;
        assert!(!cases.is_empty());
        assert!(cases.iter().all(|case| !case.failing()
            && (case.name.starts_with("platform_ios_") || case.name.starts_with("platform_all_"))));
        eprintln!(
            "Native fixture JUnit: {} executed passing cases; production iOS runtime is not qualified by this fixture",
            cases.len()
        );

        assert_replay_selection(lane, root, &host_archive, runtime)?;
        assert_replay_boundaries(process, lane, root, &host_archive, runtime)
    }

    #[cfg(target_os = "macos")]
    fn assert_replay_selection(
        lane: &super::ResolvedLane,
        root: &Path,
        host_archive: &Path,
        runtime: &[String],
    ) -> Result<()> {
        use kithara_devtools::test::{NextestAction, inventory_args};
        for filter in [
            "test(=platform_ios_contract)",
            "not test(=platform_ios_contract)",
        ] {
            let selected = lane.clone().filtered(filter.into())?;
            let mut list = selected.command_from_archive(
                NextestAction::List,
                host_archive,
                &inventory_args(runtime)?,
            )?;
            list.current_dir(root).env("CARGO", "/usr/bin/false");
            let output = phase_cli(&mut list)?;
            let inventory =
                kithara_devtools::test::parse_inventory(&String::from_utf8(output.stdout)?)?;
            assert!(!inventory.is_empty());
            let mut run =
                selected.command_from_archive(NextestAction::Run, host_archive, runtime)?;
            run.current_dir(root).env("CARGO", "/usr/bin/false");
            phase_cli(&mut run)?;
            let xml = fs::read_to_string(root.join("target/nextest/ios/junit.xml"))?;
            let cases = kithara_devtools::junit::parse_junit(&xml)?;
            assert_eq!(cases.len(), inventory.len());
            assert!(cases.iter().all(|case| !case.failing()));
        }

        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn assert_replay_boundaries(
        process: &Process,
        lane: &super::ResolvedLane,
        root: &Path,
        host_archive: &Path,
        runtime: &[String],
    ) -> Result<()> {
        use kithara_devtools::test::NextestAction;
        let empty = lane.clone().filtered("test(=not_a_fixture_case)".into())?;
        let mut run = empty.command_from_archive(NextestAction::Run, host_archive, runtime)?;
        run.current_dir(root);
        let output = run.output()?;
        assert_eq!(
            output.status.code(),
            Some(4),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let draft = [
            "--profile",
            crate::consts::IOS_NEXTEST_PROFILE,
            "--no-tests=pass",
        ]
        .map(str::to_owned);
        let mut run = empty.command_from_archive(NextestAction::Run, host_archive, &draft)?;
        run.current_dir(root);
        phase_cli(&mut run)?;

        let mut missing = super::ios_replay_command(process, &root.join("missing.tar.zst"))?;
        missing.current_dir(root).env("CARGO", "/usr/bin/false");
        assert!(!missing.output()?.status.success());
        let mut invalid = super::ios_replay_command(process, host_archive)?;
        invalid
            .current_dir(root)
            .args(["--target", crate::consts::IOS_SIMULATOR_TARGET]);
        assert_eq!(invalid.output()?.status.code(), Some(2));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn phase_cli(command: &mut std::process::Command) -> Result<std::process::Output> {
        let output = command.output()?;
        anyhow::ensure!(
            output.status.success(),
            "{command:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!(
            "Pinned nextest phase passed: {:?}",
            command.get_args().collect::<Vec<_>>()
        );
        Ok(output)
    }

    #[cfg(target_os = "macos")]
    fn nextest_phase_fixture(project: &Path, features: &[String]) -> Result<tempfile::TempDir> {
        let directory = tempfile::tempdir()?;
        let checkout = directory.path().join("checkout");
        fs::create_dir(&checkout)?;
        let root = checkout.as_path();
        let metadata = cargo_metadata::MetadataCommand::new()
            .current_dir(project)
            .no_deps()
            .exec()?;
        let owners = features
            .iter()
            .filter_map(|feature| feature.split_once('/').map(|(owner, _)| owner))
            .collect::<std::collections::BTreeSet<_>>();
        let source = "#[test] fn platform_ios_contract() {}\n#[test] fn platform_all_contract() {}\n#[test] fn generic_must_not_run() { panic!(\"platform selection lost\"); }\n";
        let mut members = Vec::new();
        for package in metadata.workspace_packages() {
            let name = package.name.to_string();
            members.push(name.clone());
            let package_root = root.join(&name);
            fs::create_dir_all(package_root.join("src"))?;
            fs::create_dir(package_root.join("tests"))?;
            let features = package
                .features
                .keys()
                .map(|name| (name.clone(), Vec::<String>::new()))
                .collect::<BTreeMap<_, _>>();
            let tests = package
                .targets
                .iter()
                .filter(|target| target.kind.contains(&cargo_metadata::TargetKind::Test))
                .map(|target| {
                    let path = format!("tests/{}.rs", target.name);
                    fs::write(package_root.join(&path), source)?;
                    Ok(serde_json::json!({"name":target.name,"path":path}))
                })
                .collect::<Result<Vec<_>>>()?;
            let dependencies = package.dependencies.iter().filter(|dependency| dependency.kind == cargo_metadata::DependencyKind::Normal && owners.contains(dependency.name.as_str()) && dependency.name != name)
                .map(|dependency| (dependency.rename.as_ref().unwrap_or(&dependency.name).clone(),serde_json::json!({"package":dependency.name,"path":format!("../{}",dependency.name)})))
                .collect::<BTreeMap<_,_>>();
            let manifest = serde_json::json!({"package":{"name":name,"version":"0.0.0","edition":"2024"},"features":features,"test":tests,"dependencies":dependencies});
            fs::write(package_root.join("Cargo.toml"), toml::to_string(&manifest)?)?;
            fs::write(package_root.join("src/lib.rs"), source)?;
        }
        let original: toml::Value =
            toml::from_str(&fs::read_to_string(project.join("Cargo.toml"))?)?;
        let manifest = serde_json::json!({"workspace":{"members":members,"resolver":"2"},"profile":original["profile"]});
        fs::write(root.join("Cargo.toml"), toml::to_string(&manifest)?)?;
        fs::create_dir(root.join(".config"))?;
        fs::copy(
            project.join(".config/nextest.toml"),
            root.join(".config/nextest.toml"),
        )?;
        Ok(directory)
    }

    #[test]
    fn ios_rust_runner_bypasses_only_the_default_xcrun_on_real_hosts() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let core = directory.path().join("simctl");
        let missing = directory.path().join("missing-simctl");
        fs::write(&core, "fixture")?;
        for (xcrun, recording, path, expected) in [
            (
                "xcrun",
                false,
                core.as_path(),
                format!("{} spawn {UUID}", core.display()),
            ),
            (
                "/fixture/xcrun",
                false,
                core.as_path(),
                format!("/fixture/xcrun simctl spawn {UUID}"),
            ),
            (
                "xcrun",
                true,
                core.as_path(),
                format!("xcrun simctl spawn {UUID}"),
            ),
            (
                "xcrun",
                false,
                missing.as_path(),
                format!("xcrun simctl spawn {UUID}"),
            ),
        ] {
            assert_eq!(ios_sim_runner(xcrun, UUID, path, recording), expected);
        }
        Ok(())
    }

    #[test]
    fn ios_lane_uses_the_bound_server_url_and_deletes_its_device() {
        let _signals = signals();
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Cargo.toml"), APPLE_MANIFEST).unwrap();
        let config = fixture();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_reply(
                    &["xcodebuild", "-version"],
                    "Xcode 99.1\nBuild version 99A1",
                )
                .with_reply(&["xcrun", "simctl", "create"], UUID),
        );

        ios_test(&process, &config, &ToolsConfig::default(), "project-lane").unwrap();

        let recording = process.recorded().unwrap();
        let steps = recording.steps();
        let server = steps
            .iter()
            .position(|step| step.env.contains_key("TEST_SERVER_PORT"))
            .unwrap();
        assert_eq!(steps[server].env["TEST_SERVER_PORT"], "0");
        let suite = steps
            .iter()
            .position(|step| step.args == ["platform", "apple", "test", "--skip-build"])
            .unwrap();
        let rust = steps
            .iter()
            .position(|step| step.label == "iOS Rust tests")
            .unwrap();
        assert!(
            steps[rust]
                .args
                .windows(2)
                .any(|args| args == ["--target", "aarch64-apple-ios-sim"])
        );
        assert!(steps[rust].args.iter().any(|arg| arg == "--platform=ios"));
        assert!(steps[rust].args.iter().any(|arg| arg == "--no-tests=fail"));
        assert_eq!(
            steps[rust].env["CARGO_TARGET_AARCH64_APPLE_IOS_SIM_RUNNER"],
            format!("xcrun simctl spawn {UUID}")
        );
        assert_eq!(steps[rust].env["IPHONEOS_DEPLOYMENT_TARGET"], "17.3");
        assert_eq!(
            steps[rust].env["SIMCTL_CHILD_KITHARA_TEST_SERVER_URL"],
            steps[suite].env["KITHARA_TEST_SERVER_URL"]
        );
        assert!(suite < rust);
        assert!(server < suite);
        assert_eq!(
            steps[suite].env["KITHARA_IOS_DESTINATION"],
            format!("platform=iOS Simulator,id={UUID}")
        );
        assert_eq!(
            steps[suite].env["KITHARA_IOS_RESULT_DIR"],
            crate::consts::IOS_ARTIFACTS_DIR
        );
        assert_eq!(
            steps[suite].env["KITHARA_TEST_SERVER_URL"],
            "http://127.0.0.1:<assigned at run time>"
        );
        let last = steps.last().unwrap();
        assert_eq!(last.program, "xcrun");
        assert_eq!(last.args, ["simctl", "delete", UUID]);
        assert!(rust < steps.len() - 1);
    }

    #[test]
    fn ios_rust_tests_forward_timeout_env_vars_across_simctl_on_both_paths() {
        let _signals = signals();
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Cargo.toml"), APPLE_MANIFEST).unwrap();
        let config = fixture();
        let timeout_values = [
            ("KITHARA_TEST_FLASH_TIMEOUT_SECS", "3"),
            ("KITHARA_TEST_QUICK_TIMEOUT_SECS", "7"),
            ("KITHARA_TEST_LONG_TIMEOUT_SECS", "15"),
            ("KITHARA_TEST_HEAVY_TIMEOUT_SECS", "45"),
            ("KITHARA_TEST_NETWORK_TIMEOUT_SECS", "120"),
        ];

        for phase in [None, Some("consume")] {
            let mut recording_with = Recording::default()
                .with_reply(
                    &["xcodebuild", "-version"],
                    "Xcode 99.1\nBuild version 99A1",
                )
                .with_reply(&["xcrun", "simctl", "create"], UUID);
            if let Some(phase) = phase {
                recording_with = recording_with.with_env("KITHARA_CI_PHASE", phase);
            }
            for (name, value) in timeout_values {
                recording_with = recording_with.with_env(name, value);
            }
            let process_with = Process::recording(directory.path(), recording_with);
            ios_test(
                &process_with,
                &config,
                &ToolsConfig::default(),
                "project-lane",
            )
            .unwrap();
            let recorded_with = process_with.recorded().unwrap();
            let rust_with = recorded_with
                .steps()
                .iter()
                .find(|step| step.label == "iOS Rust tests")
                .unwrap();
            for (name, value) in timeout_values {
                assert_eq!(
                    rust_with
                        .env
                        .get(&format!("SIMCTL_CHILD_{name}"))
                        .map(String::as_str),
                    Some(value)
                );
            }

            let mut recording_without = Recording::default()
                .with_reply(
                    &["xcodebuild", "-version"],
                    "Xcode 99.1\nBuild version 99A1",
                )
                .with_reply(&["xcrun", "simctl", "create"], UUID);
            if let Some(phase) = phase {
                recording_without = recording_without.with_env("KITHARA_CI_PHASE", phase);
            }
            let process_without = Process::recording(directory.path(), recording_without);
            ios_test(
                &process_without,
                &config,
                &ToolsConfig::default(),
                "project-lane",
            )
            .unwrap();
            let recorded_without = process_without.recorded().unwrap();
            let rust_without = recorded_without
                .steps()
                .iter()
                .find(|step| step.label == "iOS Rust tests")
                .unwrap();
            for (name, _) in timeout_values {
                assert!(
                    !rust_without
                        .env
                        .contains_key(&format!("SIMCTL_CHILD_{name}"))
                );
            }
        }
    }

    const SWIFT_PASS: &str =
        r#"{"testNodes":[{"nodeType":"Test Case","name":"swiftPass()","result":"Passed"}]}"#;
    const SWIFT_FAIL: &str = include_str!("../../../tests/fixtures/xcresult-tests.json");
    const RUST_FAIL: &str = r#"
<testsuites>
  <testsuite name="kithara-ffi" tests="1" failures="1">
    <testcase classname="kithara-ffi" name="platform_ios_storage_uses_the_ios_documents_directory" time="0.01">
      <failure message="unexpected Documents root"/>
    </testcase>
  </testsuite>
</testsuites>
"#;

    #[test]
    fn a_successful_rust_exit_requires_executed_passing_cases() -> Result<()> {
        let skipped = r#"<testsuites><testsuite><testcase classname="ffi" name="storage">
            <skipped/>
        </testcase></testsuite></testsuites>"#;
        for (report, diagnostic) in [
            ("<testsuites/>", "no executed cases"),
            ("<testsuites>", "parse junit xml"),
            (skipped, "no executed cases"),
            (
                RUST_FAIL,
                "platform_ios_storage_uses_the_ios_documents_directory",
            ),
        ] {
            let (directory, error) = failed_ios_attempt("rust-success", SWIFT_PASS, report)?;
            assert!(format!("{error:#}").contains(diagnostic), "{error:#}");
            assert_eq!(
                fs::read_to_string(
                    directory
                        .path()
                        .join(".ci-artifacts/junit/apple-ios-test-rust.xml")
                )?,
                report
            );
        }
        Ok(())
    }

    #[test]
    fn a_swift_failure_keeps_its_status_and_failed_case() -> Result<()> {
        let (directory, error) = failed_ios_attempt("swift-failure", SWIFT_FAIL, RUST_FAIL)?;
        assert!(
            error
                .to_string()
                .contains("iOS Swift tests failed (exit code 65)")
        );
        assert!(
            fs::read_to_string(directory.path().join(IOS_SWIFT_JUNIT))?
                .contains("<failure message=")
        );
        assert!(!directory.path().join("rust-started").exists());
        Ok(())
    }

    #[test]
    fn a_swift_report_conversion_error_preserves_the_original_failure() -> Result<()> {
        let (_, error) = failed_ios_attempt("swift-failure", "invalid xcresult json", RUST_FAIL)?;
        assert!(
            error
                .to_string()
                .contains("iOS Swift tests failed (exit code 65)")
        );
        Ok(())
    }

    #[test]
    fn a_rust_failure_keeps_the_swift_report_and_stages_rust_junit() -> Result<()> {
        let (directory, error) = failed_ios_attempt("rust-failure", SWIFT_PASS, RUST_FAIL)?;
        assert!(
            error
                .to_string()
                .contains("iOS Rust tests failed (exit code 100)")
        );
        assert!(directory.path().join(IOS_SWIFT_JUNIT).is_file());
        assert_eq!(
            fs::read_to_string(
                directory
                    .path()
                    .join(".ci-artifacts/junit/apple-ios-test-rust.xml")
            )?,
            RUST_FAIL
        );
        Ok(())
    }

    #[test]
    fn an_empty_rust_selection_cannot_publish_stale_evidence() -> Result<()> {
        let (directory, error) = failed_ios_attempt("missing-rust-case", SWIFT_PASS, RUST_FAIL)?;
        assert!(
            error
                .to_string()
                .contains("iOS Rust tests failed (exit code 4)")
        );
        assert!(!directory.path().join(IOS_RUST_JUNIT).exists());
        assert!(
            !directory
                .path()
                .join(".ci-artifacts/junit/apple-ios-test-rust.xml")
                .exists()
        );
        Ok(())
    }

    #[test]
    fn an_interrupted_swift_or_rust_child_releases_the_attempt() -> Result<()> {
        for stage in ["cancel-swift", "cancel-rust"] {
            let (directory, error) = failed_ios_attempt(stage, SWIFT_PASS, RUST_FAIL)?;
            assert!(error.to_string().contains("cancelled"), "{error:#}");
            assert_reaped(&directory.path().join("suite.pid"))?;
        }
        Ok(())
    }

    #[test]
    fn a_cached_formatter_is_reused_without_downloading() -> Result<()> {
        let _signals = signals();
        let directory = tempfile::tempdir()?;
        let process = Process::new(
            directory.path(),
            BTreeMap::from([
                (
                    "CARGO_HOME".into(),
                    directory.path().join("cargo").into_os_string(),
                ),
                ("KITHARA_CACHE_TRUST".into(), "review".into()),
            ]),
        );
        let config = fixture();
        let cache = super::job_tools::cache_directory(&process, "xcbeautify")?;
        let root = cache.join(format!(
            "{}-{}",
            config.pins.xcbeautify_version, config.pins.xcbeautify_macos_universal_sha256
        ));
        fs::create_dir_all(&root)?;
        let formatter = root.join("xcbeautify");
        install_script(&formatter, "#!/bin/sh\nexit 0\n");
        let cancel = Cancel::install()?;
        assert_eq!(
            super::prepare_formatter(&process, &config, &cancel)?,
            formatter
        );
        Ok(())
    }

    fn failed_ios_attempt(
        mode: &str,
        swift_result: &str,
        rust_result: &str,
    ) -> Result<(tempfile::TempDir, anyhow::Error)> {
        let _signals = signals();
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("Cargo.toml"), APPLE_MANIFEST)?;
        let bin = root.join("bin");
        fs::create_dir_all(&bin)?;
        fs::create_dir_all(root.join("target/debug"))?;
        let (xcrun, trace) = xcrun(root);
        install_script(&bin.join("cargo"), "#!/bin/sh\nexit 0\n");
        install_script(
            &root.join("target/debug/test_server"),
            r#"#!/bin/sh
set -eu
printf '%s\n' "$$" > fixture-server.pid
printf 'test server listening on http://127.0.0.1:%s/\n' "$FIXTURE_PORT"
exec /bin/sleep 30
"#,
        );
        let suite = bin.join("just");
        install_script(
            &suite,
            r#"#!/bin/sh
set -eu
if [ "$1" = test ]; then
    test "${SDKROOT+x}" != x
    test "$BINDGEN_EXTRA_CLANG_ARGS_aarch64_apple_ios_sim" = '--target=arm64-apple-ios-simulator -isysroot /fixture/sdk'
    test "$IPHONEOS_DEPLOYMENT_TARGET" = 17.3
    test "$CARGO_TARGET_AARCH64_APPLE_IOS_SIM_RUNNER" = "$FIXTURE_XCRUN simctl spawn $FIXTURE_UUID"
fi
case "$1:$MODE" in
  platform:cancel-swift|test:cancel-rust)
    printf '%s\n' "$$" > suite.pid
    kill -TERM "$PPID"
    exec /bin/sleep 30
    ;;
esac
if [ "$1" = platform ]; then
    mkdir -p "$KITHARA_IOS_RESULT_DIR/ios-test.xcresult"
    if [ "$MODE" = swift-failure ]; then exit 65; fi
    exit 0
fi
touch rust-started
case "$MODE" in
    rust-success) /bin/cp rust-result.xml target/nextest/ios/junit.xml; exit 0 ;;
    rust-failure) /bin/cp rust-result.xml target/nextest/ios/junit.xml; exit 100 ;;
    missing-rust-case) printf 'no tests to run\n' >&2; exit 4 ;;
esac
exit 1
"#,
        );
        fs::write(root.join("swift-result.json"), swift_result)?;
        fs::write(root.join("rust-result.xml"), rust_result)?;
        let stale = root.join(IOS_RUST_JUNIT);
        fs::create_dir_all(
            stale
                .parent()
                .context("Rust JUnit has a parent directory")?,
        )?;
        fs::write(stale, "stale")?;

        let health = tiny_http::Server::http("127.0.0.1:0").map_err(anyhow::Error::from_boxed)?;
        let port = health
            .server_addr()
            .to_ip()
            .context("fixture health TCP address")?
            .port();
        let process = Process::new(
            root,
            BTreeMap::from([
                (
                    "PATH".into(),
                    format!("{}:/usr/bin:/bin", bin.display()).into(),
                ),
                ("FIXTURE_PORT".into(), port.to_string().into()),
                ("FIXTURE_UUID".into(), UUID.into()),
                ("FIXTURE_XCRUN".into(), xcrun.clone().into_os_string()),
                ("MODE".into(), mode.into()),
                ("SDKROOT".into(), "/fixture/inherited-sdk".into()),
            ]),
        );
        let tools: ToolsConfig = serde_json::from_value(serde_json::json!({
            "just": {"program": suite},
            "xcrun": {"program": xcrun}
        }))?;
        let cancel = Cancel::install()?;
        let server = thread::scope(|scope| -> Result<_> {
            let reply = scope.spawn(|| -> Result<()> {
                let request = health
                    .recv_timeout(SERVER_READY_TIMEOUT)?
                    .context("fixture server readiness request")?;
                assert_eq!(request.url(), "/health");
                request.respond(tiny_http::Response::from_string("ok"))?;
                Ok(())
            });
            let server = TestServer::start(&process, &root.join("server.log"), Some(&cancel))?;
            reply
                .join()
                .map_err(|_| anyhow::anyhow!("fixture health responder panicked"))??;
            Ok(server)
        })?;
        let simulator = Simulator::create(&process, tools.program("xcrun"), "fixture", "type")?;
        let error = run_on_simulator(
            simulator,
            server,
            &tools,
            Path::new("formatter"),
            None,
            &cancel,
            false,
        )
        .err()
        .context("failure fixture unexpectedly passed")?;
        assert_reaped(&root.join("fixture-server.pid"))?;
        assert!(fs::read_to_string(trace)?.ends_with(&format!("simctl delete {UUID}\n")));
        Ok((directory, error))
    }

    fn assert_reaped(pid_file: &Path) -> Result<()> {
        let pid = fs::read_to_string(pid_file)?.trim().parse()?;
        assert_eq!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH));
        Ok(())
    }

    /// Fake `xcrun` that creates one device and mimics `simctl` delete.
    /// Removes the created device, rejects unknown names as invalid, and
    /// refuses `refused-` names.
    fn xcrun(directory: &Path) -> (PathBuf, PathBuf) {
        let trace = directory.join("trace");
        let program = directory.join("xcrun");
        install_script(
            &program,
            &format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> '{trace}'\n\
                 case \"$1\" in\n\
                 xcresulttool) exec /bin/cat swift-result.json ;;\n\
                 --sdk) echo /fixture/sdk; exit 0 ;;\n\
                 esac\n\
                 case \"$2\" in\n\
                 create) echo {UUID} ;;\n\
                 getenv) echo 26.5 ;;\n\
                 delete) case \"$3\" in\n\
                 {UUID}) ;;\n\
                 refused-*) echo 'Unable to delete a device in use' >&2; exit 1 ;;\n\
                 *) echo \"Invalid device: $3\" >&2; exit 148 ;;\n\
                 esac ;;\n\
                 esac\n",
                trace = trace.display()
            ),
        );
        (program, trace)
    }

    #[test]
    fn parallel_runner_slots_create_and_reap_only_their_own_simulator() {
        let directory = tempfile::tempdir().unwrap();
        let mut names = std::collections::BTreeSet::new();
        for runner in ["10395", "10612", "10898", "10902"] {
            for slot in ["0", "1"] {
                let expected = format!("project-lane-{runner}-{slot}");
                assert!(names.insert(expected.clone()));
                for _ in 0..2 {
                    let process = Process::recording(
                        directory.path(),
                        Recording::default()
                            .with_env("CI_RUNNER_ID", runner)
                            .with_env("CI_CONCURRENT_ID", slot)
                            .with_reply(&["xcrun", "simctl", "create"], UUID),
                    );
                    let simulator =
                        Simulator::create(&process, "xcrun", "project-lane", "type").unwrap();
                    simulator.delete().unwrap();
                    let recorded = process.recorded().unwrap();
                    assert_eq!(recorded.steps()[0].args, ["simctl", "delete", &expected]);
                    assert_eq!(
                        recorded.steps()[1].args,
                        ["simctl", "create", &expected, "type"]
                    );
                    assert_eq!(recorded.steps()[2].args, ["simctl", "delete", UUID]);
                }
            }
        }
    }

    #[test]
    fn incomplete_or_invalid_runner_identity_cannot_delete_a_shared_simulator() {
        let directory = tempfile::tempdir().unwrap();
        for (runner, slot) in [
            (None, None),
            (Some("1"), None),
            (None, Some("0")),
            (Some(""), Some("0")),
            (Some("1"), Some("bad")),
        ] {
            let mut recording = Recording::default().with_env("GITLAB_CI", "true");
            if let Some(runner) = runner {
                recording = recording.with_env("CI_RUNNER_ID", runner);
            }
            if let Some(slot) = slot {
                recording = recording.with_env("CI_CONCURRENT_ID", slot);
            }
            let process = Process::recording(directory.path(), recording);
            assert!(Simulator::create(&process, "xcrun", "project-lane", "type").is_err());
            assert!(process.recorded().unwrap().steps().is_empty());
        }
    }

    /// `simctl` rejects deleting an absent leftover device. The run still
    /// creates its own device and deletes that one.
    #[test]
    fn a_run_owns_a_fresh_simulator_and_deletes_it() {
        let directory = tempfile::tempdir().unwrap();
        let (program, trace) = xcrun(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());

        let simulator =
            Simulator::create(&process, program.to_str().unwrap(), "project-lane", "type").unwrap();
        let destination = simulator.destination();
        let name = super::simulator_name(&process, "project-lane").unwrap();
        simulator.delete().unwrap();

        assert_eq!(destination, format!("platform=iOS Simulator,id={UUID}"));
        assert_eq!(
            fs::read_to_string(&trace).unwrap(),
            format!(
                "simctl delete {name}\n\
                 simctl create {name} type\n\
                 simctl delete {UUID}\n"
            )
        );
    }

    /// A run that leaves early still gives its device back.
    #[test]
    fn a_simulator_dropped_without_a_delete_is_still_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let (program, trace) = xcrun(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());

        drop(
            Simulator::create(&process, program.to_str().unwrap(), "project-lane", "type").unwrap(),
        );

        let trace = fs::read_to_string(&trace).unwrap();
        assert!(
            trace.ends_with(&format!("simctl delete {UUID}\n")),
            "{trace}"
        );
    }

    /// Only an absent device lets the run proceed. A leftover that refuses
    /// deletion would collide under the same name.
    #[test]
    fn a_leftover_that_refuses_to_go_stops_the_run() {
        let directory = tempfile::tempdir().unwrap();
        let (program, trace) = xcrun(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());

        let created =
            Simulator::create(&process, program.to_str().unwrap(), "refused-lane", "type");

        assert!(created.is_err());
        assert_eq!(
            fs::read_to_string(&trace).unwrap(),
            format!(
                "simctl delete {}\n",
                super::simulator_name(&process, "refused-lane").unwrap()
            )
        );
    }
}
