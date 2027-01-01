use std::{collections::BTreeMap, env, ffi::OsString, path::Path};

use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use kithara_devtools::{Ctx, util::nightly_toolchain, verdict::ChildFailure};
use serde::Deserialize;
use serde_json::Value;

use super::prebuilt;
use crate::{ci::process::Process, consts};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(super) enum Browser {
    #[default]
    Chrome,
    Firefox,
    Safari,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(super) enum Suite {
    #[default]
    All,
    #[value(name = "webcodecs")]
    WebCodecs,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(super) enum AudioRoute {
    Include,
    #[default]
    Exclude,
}

#[derive(Debug, Default, Args)]
pub(crate) struct TestArgs {
    #[arg(value_enum, default_value_t)]
    pub(super) browser: Browser,
    #[arg(value_enum, default_value_t)]
    pub(super) suite: Suite,
    #[arg(value_enum, default_value_t)]
    pub(super) audio_route: AudioRoute,
    /// Compile Safari suites into `.ci-artifacts/apple-safari` and skip the browser.
    #[arg(long, conflicts_with = "prebuilt")]
    pub(super) build_only: bool,
    /// Run Safari suites from `.ci-artifacts/apple-safari` without Cargo.
    #[arg(long)]
    pub(super) prebuilt: bool,
}

impl TestArgs {
    pub(super) fn browser_name(&self) -> &'static str {
        match self.browser {
            Browser::Chrome => "chrome",
            Browser::Firefox => "firefox",
            Browser::Safari => "safari",
        }
    }

    pub(super) fn suite_name(&self) -> &'static str {
        match self.suite {
            Suite::All => "all",
            Suite::WebCodecs => "webcodecs",
        }
    }

    pub(super) fn audio_route_name(&self) -> &'static str {
        match self.audio_route {
            AudioRoute::Include => "include",
            AudioRoute::Exclude => "exclude",
        }
    }

    fn split_phase(&self) -> Result<SplitPhase> {
        match (self.build_only, self.prebuilt) {
            (false, false) => Ok(SplitPhase::Whole),
            (true, false) => Ok(SplitPhase::BuildOnly),
            (false, true) => Ok(SplitPhase::Prebuilt),
            (true, true) => anyhow::bail!("--build-only and --prebuilt cannot run together"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SplitPhase {
    Whole,
    BuildOnly,
    Prebuilt,
}

#[derive(Debug, Deserialize)]
struct LibraryTests {
    #[serde(rename = "default-features")]
    default_features: bool,
    features: Vec<String>,
    #[serde(default)]
    tests: Vec<String>,
}

fn libraries<'a>(
    packages: impl Iterator<Item = (&'a str, &'a Value)>,
) -> Result<Vec<(String, LibraryTests)>> {
    let mut selected = Vec::new();
    for (name, metadata) in packages {
        let Some(entry) = metadata
            .pointer("/kithara/wasm-lib-tests")
            .filter(|entry| !entry.is_null())
        else {
            continue;
        };
        let settings = serde_json::from_value(entry.clone()).with_context(|| {
            format!("{name}: [package.metadata.kithara.wasm-lib-tests] needs a boolean default-features and a features list")
        })?;
        selected.push((name.to_owned(), settings));
    }
    Ok(selected)
}

pub(super) fn environment(args: &TestArgs, bin: &Path) -> Result<BTreeMap<OsString, OsString>> {
    let path = env::join_paths(
        std::iter::once(bin.to_path_buf())
            .chain(env::split_paths(&env::var_os("PATH").unwrap_or_default())),
    )
    .context("build browser test runner search path")?;
    let (key, program) = match args.browser {
        Browser::Chrome => ("CHROMEDRIVER", "chromedriver"),
        Browser::Firefox => ("GECKODRIVER", "geckodriver"),
        Browser::Safari => ("SAFARIDRIVER", "safaridriver"),
    };
    let driver = env::var_os(key)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| program.into());
    Ok(BTreeMap::from([
        (OsString::from("PATH"), path),
        (key.into(), driver),
        (
            "CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER".into(),
            "wasm_test_runner".into(),
        ),
        ("WASM_BINDGEN_TEST_TIMEOUT".into(), "300".into()),
    ]))
}

/// The fixture binaries cargo reported building, keyed by the variable that
/// names each one to the runner's protocol test.
pub(super) fn fixture_binaries(messages: &str) -> Result<BTreeMap<OsString, OsString>> {
    let mut binaries = BTreeMap::new();
    for message in messages
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        let target = message.pointer("/target/name").and_then(Value::as_str);
        let executable = message.get("executable").and_then(Value::as_str);
        if let (Some(target), Some(executable)) = (target, executable)
            && let Some((_, variable)) = consts::WASM_RUNNER_FIXTURE_VARIABLES
                .iter()
                .find(|(name, _)| *name == target)
        {
            binaries.insert(OsString::from(variable), OsString::from(executable));
        }
    }
    if binaries.len() != consts::WASM_RUNNER_FIXTURE_VARIABLES.len() {
        anyhow::bail!("cargo did not report every runner protocol fixture binary: {binaries:?}");
    }
    Ok(binaries)
}

pub(super) fn execute(args: &TestArgs, ctx: &Ctx, process: &Process) -> Result<()> {
    if args.suite == Suite::WebCodecs && args.browser != Browser::Chrome {
        return Err(ChildFailure::inherited(
            "the WebCodecs suite requires chrome".to_owned(),
            Some(2),
        ));
    }
    let phase = args.split_phase()?;
    if phase != SplitPhase::Whole && args.browser != Browser::Safari {
        anyhow::bail!("--build-only and --prebuilt require safari");
    }
    if phase == SplitPhase::Prebuilt {
        return prebuilt::replay(args, process);
    }
    let metadata = ctx.metadata()?;
    let selected = libraries(
        metadata
            .workspace_packages()
            .into_iter()
            .map(|p| (p.name.as_str(), &p.metadata)),
    )?;
    // Every suite below rebuilds `std` for the WASM target.
    crate::ci::ensure_nightly(process, &nightly_toolchain())?;
    let cargo = ctx.config.tools.program("cargo");
    process.run(
        cargo,
        &[
            "build",
            "-p",
            "kithara-integration-tests",
            "--features",
            "all",
            "--bin",
            "test_server",
        ],
        "build browser fixture server",
    )?;
    process.run(
        cargo,
        &[
            "build",
            "-p",
            "kithara-wasm-test-runner",
            "--bin",
            "wasm_test_runner",
        ],
        "build browser test runner",
    )?;

    let target = metadata.target_directory.as_std_path();
    let toolchain = format!("+{}", nightly_toolchain());
    if phase == SplitPhase::BuildOnly {
        let suites = planned_suites(args, &selected)?;
        return prebuilt::build(args, process, cargo, &toolchain, target, &suites);
    }

    let vars = environment(args, &target.join("debug"))?;
    let mut fixtures = process.command(cargo);
    fixtures
        .arg(&toolchain)
        .args(consts::WASM_TEST_ARGS)
        .args(consts::WASM_RUNNER_FIXTURES)
        .args(["--no-run", "--message-format=json"]);
    let built = process.capture_command(&mut fixtures, "build runner protocol fixtures")?;
    let mut protocol = process.command(cargo);
    protocol
        .args(consts::WASM_RUNNER_PROTOCOL_TEST)
        .envs(&vars)
        .envs(fixture_binaries(&built)?);
    process.run_command(&mut protocol, "wasm runner protocol")?;
    run_suites(args, &selected, process, cargo, &toolchain, &vars)
}

/// Cargo runs all selected binaries after one build of each exact package
/// and feature variant. Do not unify features across different packages.
fn planned_suites(
    args: &TestArgs,
    selected: &[(String, LibraryTests)],
) -> Result<Vec<(String, Vec<String>)>> {
    let mut suites: Vec<(String, Vec<String>)> = Vec::new();
    let mut run = |label: &str, selection: &[&str]| {
        let selection: Vec<String> = selection.iter().map(|arg| (*arg).to_owned()).collect();
        let identity = build_identity(&selection);
        if let Some((_, existing)) = suites
            .iter_mut()
            .find(|(_, existing)| build_identity(existing) == identity)
        {
            for (index, arg) in selection.iter().enumerate() {
                if arg == "--lib" {
                    existing.push(arg.clone());
                }
                if arg == "--test" {
                    existing.extend([arg.clone(), selection[index + 1].clone()]);
                }
            }
        } else {
            suites.push((label.to_owned(), selection));
        }
        Ok::<(), anyhow::Error>(())
    };
    run("wasm encoder session", consts::WASM_ENCODER_TEST)?;
    for (package, settings) in selected {
        let mut selection = vec!["-p", package.as_str(), "--lib"];
        if !settings.default_features {
            selection.push("--no-default-features");
        }
        let features = settings.features.join(",");
        if !features.is_empty() {
            selection.extend(["--features", &features]);
        }
        for test in &settings.tests {
            selection.extend(["--test", test.as_str()]);
        }
        run(&format!("wasm library {package}"), &selection)?;
    }
    run(
        "wasm platform main-thread sync",
        consts::WASM_PLATFORM_MAIN_THREAD_TEST,
    )?;
    if args.audio_route == AudioRoute::Include {
        run("wasm FFI observer", consts::WASM_OBSERVER_TEST)?;
    }
    run("wasm DSP layout", consts::WASM_LAYOUT_TEST)?;
    if args.audio_route == AudioRoute::Include {
        run("wasm analysis observers", consts::WASM_ANALYSIS_TEST)?;
    }
    if args.suite == Suite::All {
        run("wasm browser integration", consts::WASM_INTEGRATION_TEST)?;
        if args.audio_route == AudioRoute::Include {
            run("wasm live graph", consts::WASM_LIVE_GRAPH_TEST)?;
        }
    }
    if args.browser == Browser::Chrome {
        run("wasm WebCodecs", consts::WASM_WEBCODECS_TEST)?;
    }
    Ok(suites)
}

fn run_suites(
    args: &TestArgs,
    selected: &[(String, LibraryTests)],
    process: &Process,
    cargo: &str,
    toolchain: &str,
    vars: &BTreeMap<OsString, OsString>,
) -> Result<()> {
    for (label, selection) in planned_suites(args, selected)? {
        let mut command = process.command(cargo);
        command
            .arg(toolchain)
            .args(consts::WASM_TEST_ARGS)
            .args(selection)
            .args(["--", "--nocapture"])
            .envs(vars);
        process.run_command(&mut command, &label)?;
    }
    Ok(())
}

/// Target selectors do not alter the feature graph. Keep all other arguments
/// in the identity, with feature order normalized for declarative metadata.
fn build_identity(selection: &[String]) -> Vec<String> {
    let mut identity = Vec::new();
    let mut args = selection.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--lib" => {}
            "--test" => {
                args.next();
            }
            "--features" => {
                let mut features: Vec<_> = args
                    .next()
                    .into_iter()
                    .flat_map(|value| value.split(','))
                    .collect();
                features.sort_unstable();
                identity.extend([arg.clone(), features.join(",")]);
            }
            _ => identity.push(arg.clone()),
        }
    }
    identity
}

#[cfg(test)]
mod tests {
    use std::fs;

    use clap::Parser;
    use kithara_devtools::common::project::ProjectConfig;

    use super::*;
    use crate::ci::process::{Recording, Step};

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: TestArgs,
    }

    #[test]
    fn one_cargo_invocation_per_library_feature_variant() {
        let (_root, ctx) = workspace("");
        let metadata = serde_json::json!({"kithara": {"wasm-lib-tests": {"default-features": false, "features": ["wasm"]}}});
        let selected = libraries(std::iter::once(("kithara-ffi", &metadata))).unwrap();
        let args = TestArgs {
            browser: Browser::Chrome,
            suite: Suite::WebCodecs,
            audio_route: AudioRoute::Include,
            ..TestArgs::default()
        };
        let process = Process::recording(&ctx.root, Recording::default());
        run_suites(
            &args,
            &selected,
            &process,
            "cargo",
            "+nightly",
            &BTreeMap::new(),
        )
        .unwrap();
        let recording = process.recorded().unwrap();
        let ffi: Vec<_> = recording
            .steps()
            .iter()
            .filter(|step| values(step, "-p") == ["kithara-ffi"])
            .collect();
        assert_eq!(ffi.len(), 1);
        assert!(ffi[0].args.contains(&"--lib".to_owned()));
        assert_eq!(values(ffi[0], "--test"), ["web-observer", "web-bootstrap"]);
    }

    #[test]
    fn matching_library_and_integration_targets_share_all_four_browser_builds() {
        let (_root, ctx) = workspace("");
        let metadata: Vec<_> = [
            ("kithara-platform", true, vec![]),
            ("kithara-dsp", true, vec!["spectrum"]),
            ("kithara-decode", false, vec!["client-reqwest", "symphonia", "tls-rustls", "webcodecs"]),
            ("kithara-ffi", false, vec!["wasm"]),
        ].into_iter().map(|(name, defaults, features)| (name, serde_json::json!({"kithara": {"wasm-lib-tests": {"default-features": defaults, "features": features}}}))).collect();
        let selected =
            libraries(metadata.iter().map(|(name, settings)| (*name, settings))).unwrap();
        let args = TestArgs {
            browser: Browser::Chrome,
            suite: Suite::WebCodecs,
            audio_route: AudioRoute::Include,
            ..TestArgs::default()
        };
        let process = Process::recording(&ctx.root, Recording::default());
        run_suites(
            &args,
            &selected,
            &process,
            "cargo",
            "+nightly",
            &BTreeMap::new(),
        )
        .unwrap();
        let recording = process.recorded().unwrap();
        for (package, targets) in [
            ("kithara-platform", vec!["wasm_main_thread"]),
            ("kithara-dsp", vec!["layout"]),
            ("kithara-decode", vec!["webcodecs_browser"]),
            ("kithara-ffi", vec!["web-observer", "web-bootstrap"]),
        ] {
            let builds: Vec<_> = recording
                .steps()
                .iter()
                .filter(|step| values(step, "-p") == [package])
                .collect();
            assert_eq!(builds.len(), 1, "{package}");
            assert!(builds[0].args.contains(&"--lib".to_owned()), "{package}");
            assert_eq!(values(builds[0], "--test"), targets, "{package}");
        }
    }

    #[test]
    fn different_default_feature_policies_keep_separate_browser_builds() {
        let (_root, ctx) = workspace("");
        let selected = vec![(
            "kithara-ffi".to_owned(),
            LibraryTests {
                default_features: true,
                features: vec!["wasm".to_owned()],
                tests: Vec::new(),
            },
        )];
        let args = TestArgs {
            browser: Browser::Chrome,
            suite: Suite::WebCodecs,
            audio_route: AudioRoute::Include,
            ..TestArgs::default()
        };
        let process = Process::recording(&ctx.root, Recording::default());
        run_suites(
            &args,
            &selected,
            &process,
            "cargo",
            "+nightly",
            &BTreeMap::new(),
        )
        .unwrap();
        let recording = process.recorded().unwrap();
        assert_eq!(
            recording
                .steps()
                .iter()
                .filter(|step| values(step, "-p") == ["kithara-ffi"])
                .count(),
            2
        );
    }

    #[test]
    fn browser_arguments_keep_the_just_command_surface() {
        let args = TestCli::try_parse_from(["wasm-test"]).unwrap().args;
        assert_eq!(args.browser, Browser::Chrome);
        assert_eq!(args.suite, Suite::All);
        assert_eq!(args.audio_route, AudioRoute::Exclude);
        let args = TestCli::try_parse_from(["wasm-test", "chrome", "webcodecs", "include"])
            .unwrap()
            .args;
        assert_eq!(args.suite, Suite::WebCodecs);
        assert_eq!(args.audio_route, AudioRoute::Include);
        assert!(TestCli::try_parse_from(["wasm-test", "chrome", "unknown"]).is_err());
    }

    fn workspace(settings: &str) -> (tempfile::TempDir, Ctx) {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"declared\", \"defaults\", \"none\"]\nresolver = \"3\"\n",
        )
        .unwrap();
        for (name, metadata) in [
            ("declared", settings),
            (
                "defaults",
                "[package.metadata.kithara.wasm-lib-tests]\ndefault-features = true\nfeatures = []\n",
            ),
            ("none", ""),
        ] {
            let dir = root.path().join(name);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n{metadata}"
                ),
            )
            .unwrap();
        }
        let ctx = Ctx::load_from_manifest(&root.path().join("Cargo.toml")).unwrap();
        (root, ctx)
    }

    mod consts {
        pub(super) const COMPLETE_NIGHTLY: &str = "rustfmt-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrust-src\nrust-std-wasm32-unknown-unknown\n";
        pub(super) const FIXTURE_MESSAGES: &str = concat!(
            r#"{"reason":"compiler-artifact","target":{"name":"wasm_bindgen_test","kind":["lib"]},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"browser","kind":["test"]},"executable":"/deps/browser-1.wasm"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"worker","kind":["test"]},"executable":"/deps/worker-2.wasm"}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
        );
    }

    #[test]
    fn protocol_fixtures_need_both_modes() {
        let found = fixture_binaries(consts::FIXTURE_MESSAGES).unwrap();
        assert_eq!(found.len(), 2);
        let browser_only = consts::FIXTURE_MESSAGES
            .lines()
            .filter(|line| !line.contains("worker-2"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(fixture_binaries(&browser_only).is_err());
    }

    /// `rustup` auto-installs a nightly that a lane names first without the
    /// parts that rebuild `std`. The suite completes the nightly before it
    /// builds anything.
    #[test]
    fn a_bare_nightly_is_completed_before_any_build() {
        let (_root, ctx) = workspace("");
        let process = Process::recording(
            &ctx.root,
            Recording::default()
                .with_reply(
                    &["rustup", "component", "list", "--installed", "--toolchain"],
                    "rustfmt-aarch64-apple-darwin\n",
                )
                .with_reply(
                    &[ctx.config.tools.program("cargo")],
                    consts::FIXTURE_MESSAGES,
                ),
        );
        let args = TestArgs {
            browser: Browser::Safari,
            suite: Suite::All,
            audio_route: AudioRoute::Include,
            ..TestArgs::default()
        };

        execute(&args, &ctx, &process).unwrap();
        let nightly = nightly_toolchain();
        let recording = process.recorded().unwrap();
        let steps = recording.steps();
        assert_eq!(steps[0].program, "rustup");
        assert_eq!(values(&steps[0], "--toolchain"), [nightly.as_str()]);
        assert_eq!(steps[1].program, "rustup");
        assert_eq!(
            steps[1].args,
            [
                "toolchain",
                "install",
                nightly.as_str(),
                "--profile",
                "minimal",
                "--component",
                "rustfmt",
                "--component",
                "clippy",
                "--component",
                "rust-src",
                "--target",
                "wasm32-unknown-unknown",
                "--no-self-update",
            ]
        );
        assert_eq!(steps[2].program, ctx.config.tools.program("cargo"));
        assert_eq!(steps[2].args[..2], ["build", "-p"]);
    }

    fn values<'a>(step: &'a Step, flag: &'a str) -> Vec<&'a str> {
        step.args
            .windows(2)
            .filter(|pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
            .collect()
    }

    fn prepares_the_runner(steps: &[Step], target: &Path) {
        let builds = &steps[..2];
        assert_eq!(values(&builds[0], "-p"), ["kithara-integration-tests"]);
        assert_eq!(values(&builds[0], "--bin"), ["test_server"]);
        assert_eq!(values(&builds[1], "-p"), ["kithara-wasm-test-runner"]);
        assert_eq!(values(&builds[1], "--bin"), ["wasm_test_runner"]);
        for build in builds {
            assert_eq!(build.args[0], "build");
            assert!(
                !build
                    .env
                    .contains_key("CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER")
            );
        }
        let fixtures = &steps[2];
        assert_eq!(values(fixtures, "-p"), ["kithara-wasm-runner-fixture"]);
        assert_eq!(values(fixtures, "--target"), ["wasm32-unknown-unknown"]);
        assert!(fixtures.args.iter().any(|arg| arg == "--no-run"));
        let protocol = &steps[3];
        assert_eq!(values(protocol, "-p"), ["kithara-wasm-test-runner"]);
        assert_eq!(values(protocol, "--test"), ["protocol"]);
        assert_eq!(
            protocol.env["KITHARA_WASM_RUNNER_FIXTURE_BROWSER"],
            "/deps/browser-1.wasm"
        );
        assert_eq!(
            protocol.env["KITHARA_WASM_RUNNER_FIXTURE_WORKER"],
            "/deps/worker-2.wasm"
        );
        assert_eq!(
            env::split_paths(&protocol.env["PATH"]).next().unwrap(),
            target
        );
    }

    #[test]
    fn browser_suites_preserve_library_closure_runner_order_and_route_selection() {
        let (root, ctx) = workspace(
            "[package.metadata.kithara.wasm-lib-tests]\ndefault-features = false\nfeatures = [\"first\", \"second\"]\ntests = [\"fixture\"]\n",
        );
        let target = ctx
            .metadata()
            .unwrap()
            .target_directory
            .as_std_path()
            .join("debug");
        fs::remove_file(root.path().join("Cargo.toml")).unwrap();
        for (browser, suite, audio_route) in [
            (Browser::Chrome, Suite::WebCodecs, AudioRoute::Include),
            (Browser::Firefox, Suite::All, AudioRoute::Exclude),
            (Browser::Safari, Suite::All, AudioRoute::Include),
        ] {
            let args = TestArgs {
                browser,
                suite,
                audio_route,
                ..TestArgs::default()
            };
            let process = Process::recording(
                &ctx.root,
                Recording::default()
                    .with_reply(
                        &["rustup", "component", "list", "--installed", "--toolchain"],
                        consts::COMPLETE_NIGHTLY,
                    )
                    .with_reply(
                        &[ctx.config.tools.program("cargo")],
                        consts::FIXTURE_MESSAGES,
                    ),
            );
            execute(&args, &ctx, &process).unwrap();
            let recording = process.recorded().unwrap();
            let steps = recording.steps();
            assert_eq!(steps[0].program, "rustup");
            assert_eq!(values(&steps[0], "--toolchain"), [nightly_toolchain()]);
            prepares_the_runner(&steps[1..5], &target);
            let tests = &steps[5..];
            for step in tests {
                assert_eq!(
                    step.env["CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER"],
                    "wasm_test_runner"
                );
                assert_eq!(step.env["WASM_BINDGEN_TEST_TIMEOUT"], "300");
                assert_eq!(env::split_paths(&step.env["PATH"]).next().unwrap(), target);
                assert_eq!(values(step, "--target"), ["wasm32-unknown-unknown"]);
                assert_eq!(values(step, "--profile"), ["test-release"]);
                assert!(
                    step.args.ends_with(&["--".into(), "--nocapture".into()]),
                    "every browser test streams its console output before the summary: {:?}",
                    step.args
                );
                assert_eq!(
                    values(step, "-Z"),
                    [
                        "build-std=std,panic_abort,core,alloc",
                        "build-std-features=optimize_for_size"
                    ]
                );
            }
            let libs: Vec<_> = tests
                .iter()
                .filter(|step| step.args.iter().any(|arg| arg == "--lib"))
                .collect();
            assert_eq!(libs.len(), 2);
            let declared = libs
                .iter()
                .find(|step| values(step, "-p") == ["declared"])
                .unwrap();
            assert!(
                declared
                    .args
                    .iter()
                    .any(|arg| arg == "--no-default-features")
            );
            assert_eq!(values(declared, "--features"), ["first,second"]);
            assert_eq!(values(declared, "--test"), ["fixture"]);
            let defaults = libs
                .iter()
                .find(|step| values(step, "-p") == ["defaults"])
                .unwrap();
            assert!(
                !defaults
                    .args
                    .iter()
                    .any(|arg| arg == "--no-default-features")
            );
            assert!(values(defaults, "--features").is_empty());
            let has = |test| {
                tests
                    .iter()
                    .any(|step| values(step, "--test").contains(&test))
            };
            assert!(has("session") && has("layout") && has("wasm_main_thread"));
            assert_eq!(has("web-observer"), audio_route == AudioRoute::Include);
            assert_eq!(has("web-bootstrap"), audio_route == AudioRoute::Include);
            assert_eq!(has("web-analysis"), audio_route == AudioRoute::Include);
            assert_eq!(has("ffi_web"), suite == Suite::All);
            assert_eq!(has("suite_heavy"), suite == Suite::All);
            assert_eq!(
                has("suite_live_web_audio"),
                suite == Suite::All && audio_route == AudioRoute::Include
            );
            assert_eq!(has("webcodecs_browser"), browser == Browser::Chrome);
        }
    }

    #[test]
    fn incomplete_library_metadata_refuses_before_any_build_or_test() {
        let (_root, ctx) =
            workspace("[package.metadata.kithara.wasm-lib-tests]\ndefault-features = true\n");
        let process = Process::recording(&ctx.root, Recording::default());
        let args = TestArgs {
            browser: Browser::Chrome,
            suite: Suite::All,
            audio_route: AudioRoute::Exclude,
            ..TestArgs::default()
        };
        let error = execute(&args, &ctx, &process).unwrap_err();
        assert!(format!("{error:#}").contains("declared"));
        assert!(process.recorded().unwrap().steps().is_empty());
    }

    #[test]
    fn unsupported_browser_suite_refuses_before_metadata_or_process_work() {
        let ctx = Ctx::new(std::path::PathBuf::new(), ProjectConfig::default());
        let process = Process::recording(&ctx.root, Recording::default());
        let args = TestArgs {
            browser: Browser::Firefox,
            suite: Suite::WebCodecs,
            audio_route: AudioRoute::Exclude,
            ..TestArgs::default()
        };
        assert!(execute(&args, &ctx, &process).is_err());
        assert!(process.recorded().unwrap().steps().is_empty());
    }
}
