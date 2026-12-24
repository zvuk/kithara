use std::{collections::BTreeMap, path::Path, process::Command};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools_context::common::project::{ProjectConfig, TestRunner};

use super::{
    NextestAction, ResolvedLane, UnitGraph,
    build_scope::{self, PlatformScan},
    command::requested_lane,
    request::TestRequest,
    resolve::runner_passthrough,
    selection::select_lane,
    unit_graph::{cargo_test_command, graph_command},
};

/// The resolution shared with a native `just test run` invocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Configuration {
    lane: ResolvedLane,
    runner_args: Vec<String>,
    cargo_args: Vec<String>,
}

impl Configuration {
    /// Renders a locked native Cargo build with the lane's environment.
    #[must_use]
    pub fn cargo_build(&self, root: &Path, cargo: &Path, targets: &[String]) -> Command {
        let options;
        let arguments = if targets.is_empty() {
            self.cargo_args.as_slice()
        } else {
            options = without_narrowing_flags(&self.cargo_args);
            &options
        };
        let mut command = cargo_test_command(&self.lane, root, cargo);
        command.arg("--locked").args(arguments).args(targets);
        command
    }

    /// The native command, optionally narrowed by the owner to a set of targets.
    ///
    /// # Errors
    /// Returns an error if the runner cannot express the requested selection.
    pub fn command(&self, narrowed: Option<(&[String], &str)>, root: &Path) -> Result<Command> {
        let mut args = self.runner_args.clone();
        let mut lane = self.lane.clone();
        if let Some((targets, filter)) = narrowed {
            let at = args
                .iter()
                .position(|arg| arg == "--")
                .unwrap_or(args.len());
            let mut runner_args = without_narrowing_flags(&args[..at]);
            runner_args.extend(targets.iter().cloned());
            runner_args.push("--no-tests=fail".to_owned());
            runner_args.extend_from_slice(&args[at..]);
            args = runner_args;
            lane.cargo.lib = false;
            lane.cargo.bins.clear();
            lane.cargo.tests.clear();
            lane = lane.filtered(filter.to_owned())?;
        }
        let mut command = lane.command(NextestAction::Run, &args)?;
        command.current_dir(root);
        Ok(command)
    }

    /// The lane environment before its runner-specific additions.
    #[must_use]
    pub fn lane(&self) -> &ResolvedLane {
        &self.lane
    }

    /// Resolves typed test options from the request owned by the test harness.
    ///
    /// # Errors
    /// Returns an error if the request or its Cargo build options are unsupported.
    pub fn resolve(
        project: &ProjectConfig,
        root: &Path,
        args: &[String],
        mut environment: BTreeMap<String, String>,
        scan_platform: PlatformScan,
    ) -> Result<Self> {
        let request = TestRequest::parse(args)?;
        ensure!(
            !request.draft && !request.rest_of_draft,
            "resolve the full test configuration"
        );
        let test = &project.test;
        let name = select_lane(test, &request)?;
        let mut lane = requested_lane(test, name, &request)?;
        environment.append(&mut lane.env);
        lane.env = environment;
        let lane = build_scope::narrow(lane, &request, test, root, scan_platform)?;
        let runner_args = runner_passthrough(&lane, request.execution_args());
        let cargo_args = graph_options(&lane, &runner_args)?;
        Ok(Self {
            lane,
            runner_args,
            cargo_args,
        })
    }

    delegate::delegate! {
        to self {
            /// Resolve the Cargo graph for the same runner request and optional target flags.
            ///
            /// # Errors
            /// Returns Cargo diagnostics on failure or rejects a malformed graph.
            #[expr(UnitGraph::from_command($))]
            #[call(graph_command)]
            pub fn graph(&self, root: &Path, cargo: &Path, targets: &[String]) -> Result<UnitGraph>;

            /// Renders the Cargo unit-graph command for this configuration.
            /// Native rustc wrappers are disabled for graph introspection.
            #[must_use]
            #[expr(graph_command($))]
            #[call(cargo_build)]
            pub fn graph_command(&self, root: &Path, cargo: &Path, targets: &[String]) -> Command;
        }
    }
}

fn without_narrowing_flags(args: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(name, _)| (name, true));
        match name {
            "--bin" | "--test" | "--example" | "--bench" | "--no-tests" => {
                if !inline {
                    args.next();
                }
            }
            "--lib" | "--bins" | "--tests" | "--examples" | "--benches" | "--all-targets" => {}
            _ => kept.push(arg.clone()),
        }
    }
    kept
}

fn graph_options(lane: &ResolvedLane, args: &[String]) -> Result<Vec<String>> {
    let (cargo_caller, _) = super::resolve::split_at_separator(args);
    let mut options = lane.cargo_args("--profile", super::resolve::selects_packages(cargo_caller));
    let mut args = cargo_caller.iter();
    while let Some(flag) = args.next() {
        let (name, inline) = flag
            .split_once('=')
            .map_or((flag.as_str(), false), |(name, _)| (name, true));
        match name {
            "-p"
            | "--package"
            | "--target"
            | "--lib"
            | "--bin"
            | "--test"
            | "--example"
            | "--bench"
            | "--workspace"
            | "--exclude"
            | "--all-targets"
            | "--tests"
            | "--bins"
            | "--examples"
            | "--benches"
            | "--no-default-features"
            | "--all-features"
            | "--features"
            | "-F"
            | "--release"
            | "--config"
            | "--target-dir"
            | "--manifest-path"
            | "--jobs"
            | "-j" => {
                options.push(flag.clone());
                if !inline
                    && matches!(
                        name,
                        "-p" | "--package"
                            | "--target"
                            | "--bin"
                            | "--test"
                            | "--example"
                            | "--bench"
                            | "--exclude"
                            | "--features"
                            | "-F"
                            | "--config"
                            | "--target-dir"
                            | "--manifest-path"
                            | "--jobs"
                            | "-j"
                    )
                {
                    options.push(
                        args.next()
                            .with_context(|| format!("{flag} needs a value"))?
                            .clone(),
                    );
                }
            }
            "-P" | "--profile" | "--cargo-profile" => {
                let value = if inline {
                    None
                } else {
                    Some(
                        args.next()
                            .with_context(|| format!("{flag} needs a value"))?,
                    )
                };
                if name == "--cargo-profile"
                    || matches!(lane.runner, TestRunner::Cargo(_)) && lane.cargo.profile.is_none()
                {
                    if let Some(value) = value {
                        options.extend(["--profile".to_owned(), value.clone()]);
                    } else {
                        options.push(flag.replacen(name, "--profile", 1));
                    }
                }
            }
            "-E"
            | "--filterset"
            | "--retries"
            | "--test-threads"
            | "--failure-output"
            | "--success-output"
            | "--status-level"
            | "--final-status-level"
            | "--no-tests"
            | "--run-ignored"
            | "--partition"
            | "--color" => {
                if !inline {
                    args.next()
                        .with_context(|| format!("{flag} needs a value"))?;
                }
            }
            "--locked"
            | "--timings"
            | "--no-run"
            | "--no-capture"
            | "--no-fail-fast"
            | "--fail-fast"
            | "--ignore-default-filter" => {}
            _ => bail!("cannot derive a Cargo graph for test runner argument {flag}"),
        }
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, ffi::OsStr, fs, path::Path};

    use kithara_devtools_context::common::project::TestCargoOptions;
    use kithara_test_args::discovery::test_targets_for_platform;

    use super::*;
    use crate::pinned_cargo;

    #[test]
    fn doc_arguments_are_consumed_for_runner_and_graph_commands() {
        let root = crate::testing::root();
        let project = ProjectConfig::load(&root).expect("project config");
        let args = ["--lane=apple-doc", "--workspace"].map(str::to_owned);
        let query = Configuration::resolve(
            &project,
            &root,
            &args,
            BTreeMap::new(),
            test_targets_for_platform,
        )
        .expect("resolved documentation configuration");
        let (lane, remaining) =
            crate::resolve_lane_for_workspace(&project, &root, &args, test_targets_for_platform)
                .expect("public documentation resolution");
        assert_eq!(query.lane(), &lane);
        assert!(remaining.is_empty());
        assert!(query.runner_args.is_empty(), "{:?}", query.runner_args);
        let command = query
            .command(None, &root)
            .expect("native documentation command");
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().expect("UTF-8 argument"))
            .collect();
        assert_eq!(
            args.iter().filter(|arg| **arg == "--workspace").count(),
            1,
            "{args:?}"
        );
        let build = query.cargo_build(&root, Path::new("cargo"), &[]);
        let args: Vec<_> = build
            .get_args()
            .map(|arg| arg.to_str().expect("UTF-8 argument"))
            .collect();
        assert_eq!(
            args.iter().filter(|arg| **arg == "--workspace").count(),
            1,
            "{args:?}"
        );
    }

    #[test]
    fn execution_filter_keeps_the_build_and_intersects_the_caller_filter() {
        let root = crate::testing::root();
        let project = ProjectConfig::load(&root).unwrap();
        let resolve = |args: &[&str]| {
            Configuration::resolve(
                &project,
                &root,
                &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
                BTreeMap::new(),
                test_targets_for_platform,
            )
            .unwrap()
        };
        let full = resolve(&["--lane=tooling"]);
        let selected = resolve(&[
            "--lane=tooling",
            "--execution-filter=package(=kithara-devtools-test)",
            "-E",
            "test(=one)",
        ]);
        let automatic = resolve(&[
            "--lane=tooling",
            "--execution-filter=package(=kithara-devtools-test)",
            "--filter-origin=automatic",
            "-E",
            "test(=one)",
        ]);
        assert_eq!(full.cargo_args, selected.cargo_args);
        assert_eq!(full.cargo_args, automatic.cargo_args);
        assert_eq!(full.lane.cargo, selected.lane.cargo);
        assert_eq!(full.lane.cargo, automatic.lane.cargo);
        assert!(
            automatic
                .command(None, &root)
                .unwrap()
                .get_args()
                .any(|arg| arg == "--no-tests=pass")
        );
        let run = selected.command(None, &root).unwrap();
        let args = run
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        let filters = args
            .windows(2)
            .filter(|pair| pair[0] == "-E")
            .map(|pair| pair[1])
            .collect::<Vec<_>>();
        assert_eq!(filters.len(), 1);
        assert!(
            filters[0].contains("package(=kithara-devtools-test)")
                && filters[0].contains("test(=one)")
                && filters[0].contains('&')
        );
    }

    #[test]
    fn graph_uses_cargo_options_without_nextest_runtime_flags() {
        let root = crate::testing::root();
        let project = ProjectConfig::load(&root).unwrap();
        let args = [
            "--lane=tooling",
            "--profile",
            "ci",
            "--timings",
            "--narrow=package(=kithara-devtools-test)",
            "-E",
            "test(=one)",
        ]
        .map(str::to_owned);
        let mut query = Configuration::resolve(
            &project,
            &root,
            &args,
            BTreeMap::new(),
            test_targets_for_platform,
        )
        .unwrap();
        let wrappers = [
            ("RUSTC_WRAPPER", "native-cache-wrapper"),
            ("RUSTC_WORKSPACE_WRAPPER", "native-workspace-wrapper"),
        ];
        query
            .lane
            .env
            .extend(wrappers.map(|(key, value)| (key.to_owned(), value.to_owned())));
        assert_eq!(query.lane().cargo.packages, ["kithara-devtools-test"]);
        let requested = query.lane.cargo_args("--profile", false);
        let command = query.cargo_build(&root, Path::new("nightly-cargo"), &[]);
        let actual = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        let mut expected = vec!["test", "--no-run", "--locked"];
        expected.extend(requested.iter().map(String::as_str));
        assert_eq!(actual, expected);
        assert_eq!(command.get_current_dir(), Some(root.as_path()));
        let graph = query.graph_command(&root, Path::new("nightly-cargo"), &[]);
        for (key, value) in wrappers {
            assert!(
                command
                    .get_envs()
                    .any(|(name, actual)| name == key && actual == Some(OsStr::new(value)))
            );
            assert!(
                graph
                    .get_envs()
                    .any(|(name, value)| name == key && value.is_some_and(OsStr::is_empty))
            );
        }
    }

    #[test]
    fn target_narrowing_keeps_package_features_profile_and_compilation_platform() {
        let args = [
            "--workspace",
            "--exclude",
            "demo-ui",
            "--test",
            "first",
            "--test=second",
            "--no-tests",
            "pass",
            "--no-tests=warn",
            "--all-targets",
            "--features",
            "test-mode",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--profile",
            "test-release",
        ]
        .map(str::to_owned);
        assert_eq!(
            without_narrowing_flags(&args),
            [
                "--workspace",
                "--exclude",
                "demo-ui",
                "--features",
                "test-mode",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--profile",
                "test-release",
            ]
        );
    }

    #[test]
    fn pinned_nightly_fixture_ignores_ambient_toolchain_and_compiler_wrappers() {
        let executable = std::env::current_exe().unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let output = Command::new(&executable)
            .args([
                format!("{module}::a_pinned_nightly_graph_matches_stable_artifacts"),
                "--exact".to_owned(),
                "--nocapture".to_owned(),
            ])
            .env("RUSTUP_TOOLCHAIN", "missing-d2-ambient-toolchain")
            .env("RUSTC_WRAPPER", &executable)
            .env("RUSTC_WORKSPACE_WRAPPER", &executable)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn a_pinned_nightly_graph_matches_stable_artifacts() {
        let checkout = tempfile::tempdir().unwrap();
        assert_pinned_nightly_parity(checkout.path());
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        #[test]
        fn pinned_nightly_parity_accepts_symlinked_noncanonical_roots() {
            let checkout = tempfile::tempdir().unwrap();
            let physical = checkout.path().join("physical");
            fs::create_dir_all(physical.join("nested")).unwrap();
            let linked = checkout.path().join("linked");
            std::os::unix::fs::symlink(&physical, &linked).unwrap();
            assert_pinned_nightly_parity(&linked.join("nested/.."));
        }
    }

    #[test]
    fn pinned_nightly_parity_runs_concurrently() {
        let checkout = tempfile::tempdir().unwrap();
        let roots: Vec<_> = (0..2)
            .map(|index| {
                let root = checkout.path().join(format!("subject-{index}"));
                fs::create_dir(&root).unwrap();
                root
            })
            .collect();
        let start = std::sync::Barrier::new(roots.len());
        std::thread::scope(|scope| {
            let handles: Vec<_> = roots
                .iter()
                .map(|root| {
                    scope.spawn(|| {
                        start.wait();
                        assert_pinned_nightly_parity(root);
                    })
                })
                .collect();
            for handle in handles {
                handle.join().expect("parity fixture worker");
            }
        });
    }

    /// Artifact parity is independent of the host's compiler-cache processes.
    fn assert_pinned_nightly_parity(root: &Path) {
        let repo = crate::testing::root();
        let pins: toml::Value =
            toml::from_str(&fs::read_to_string(repo.join(".config/ci-pins.toml")).unwrap())
                .unwrap();
        let nightly = pins["nightly_toolchain"].as_str().unwrap();
        let stable = pins["stable_toolchain"].as_str().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn subject() {}\n").unwrap();
        fs::create_dir(root.join("tests")).unwrap();
        fs::write(
            root.join("tests/integration.rs"),
            "#[test]\nfn integration() { subject::subject(); }\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.toml"),
            concat!(
                "[package]\nname = \"subject\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
                "[features]\nparity = []\n",
                "[[test]]\nname = \"integration\"\nrequired-features = [\"parity\"]\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"subject\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let cargo_home = root.join("cargo-home");
        fs::create_dir(&cargo_home).unwrap();
        let lane = ResolvedLane {
            env: BTreeMap::from([
                ("RUSTUP_TOOLCHAIN".to_owned(), stable.to_owned()),
                ("CARGO_HOME".to_owned(), cargo_home.display().to_string()),
                (
                    "CARGO_TARGET_DIR".to_owned(),
                    root.join("target").display().to_string(),
                ),
            ]),
            backend: "none".to_owned(),
            lane: "subject".to_owned(),
            cargo: TestCargoOptions {
                lib: true,
                tests: vec!["integration".to_owned()],
                ..Default::default()
            },
            runner: TestRunner::default(),
            features: vec!["parity".to_owned()],
        };
        let cargo_args = lane.cargo_args("--profile", false);
        let query = Configuration {
            lane,
            cargo_args,
            runner_args: Vec::new(),
        };
        let graph_cargo = pinned_cargo(nightly, &query.lane().env).unwrap();
        let graph = query.graph(root, &graph_cargo, &[]).unwrap();
        assert_eq!(graph.targets().len(), 2);
        let native_cargo = pinned_cargo(stable, &query.lane().env).unwrap();
        for warm in [false, true] {
            let artifact = query
                .cargo_build(root, &native_cargo, &[])
                .env_remove("RUSTC_WRAPPER")
                .env_remove("RUSTC_WORKSPACE_WRAPPER")
                .arg("--message-format=json")
                .output()
                .unwrap();
            assert!(
                artifact.status.success(),
                "{}",
                String::from_utf8_lossy(&artifact.stderr)
            );
            graph.verify_artifacts(&artifact.stdout).unwrap();
            if warm {
                let artifacts: Vec<serde_json::Value> = artifact
                    .stdout
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| serde_json::from_slice(line).unwrap())
                    .filter(|message: &serde_json::Value| message["reason"] == "compiler-artifact")
                    .collect();
                assert!(!artifacts.is_empty());
                assert!(artifacts.iter().all(|artifact| artifact["fresh"] == true));
            }
        }
    }
}
