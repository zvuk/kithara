use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::Command,
};

use anyhow::Result;
use kithara_devtools_context::{
    common::project::{
        AuditClippyConfig, HealthConfig, KnownFlake, LintExcludeConfig, OrphansConfig, PerfConfig,
        ProjectConfig, ProjectIdentity, QualityConfig, StressConfig, TestCargoOptions,
        TestCargoRunner, TestCommandConfig, TestFlashConfig, TestLaneConfig, TestLoadConfig,
        TestNetBackendConfig, TestNextestRunner, TestNoBlockConfig, TestRunner, WorkspaceScan,
    },
    consts as ctx_consts,
    verdict::ChildFailure,
};
use kithara_test_args::discovery::test_targets_for_platform;
use tempfile::TempDir;

use super::{
    command::{execute, requested_lane, requested_lane_for_workspace},
    consts,
    request::TestRequest,
    selection::{lane_features, requested, select_lane, validate_config},
    *,
};

fn lane_command(
    test: &TestCommandConfig,
    lane_name: &str,
    request: &TestRequest,
) -> Result<Command> {
    requested_lane(test, lane_name, request)?.command(NextestAction::Run, &request.passthrough)
}

fn args_of(cmd: &Command) -> Vec<String> {
    cmd.get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn envs_of(cmd: &Command) -> Vec<(String, String)> {
    cmd.get_envs()
        .filter_map(|(key, value)| {
            value.map(|value| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
        })
        .collect()
}

/// One lane's command under `caller`, with the lane's own defaults.
fn command_of(
    project: &ProjectConfig,
    lane: &str,
    action: NextestAction,
    caller: &[&str],
) -> Result<Command> {
    let caller = caller
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect::<Vec<_>>();
    resolve(&project.test, &requested(&project.test, lane, None)?)?.command(action, &caller)
}

/// A lane that sets every typed key, so a render shows the order of each.
fn typed_lane() -> TestLaneConfig {
    TestLaneConfig {
        default_flash: Some(false),
        cargo: TestCargoOptions {
            profile: Some("test-release".to_owned()),
            packages: vec!["demo".to_owned()],
            tests: vec!["suite".to_owned()],
            lib: true,
            ..TestCargoOptions::default()
        },
        runner: TestRunner::Nextest(TestNextestRunner {
            filter: Some("test(fast)".to_owned()),
            test_threads: Some(1),
            ignore_default_filter: true,
        }),
        ..TestLaneConfig::default()
    }
}

/// The features a lane resolves to for `request`.
fn features_for(
    test: &TestCommandConfig,
    lane_name: &str,
    request: &TestRequest,
) -> Result<BTreeSet<String>> {
    let resolved = resolve(test, &requested(test, lane_name, Some(request))?)?;
    Ok(resolved.features.into_iter().collect())
}

/// An argument as the snapshot prints it: quoted when the shell would
/// otherwise split it.
fn quoted(arg: &str) -> String {
    if arg.is_empty() || arg.contains(char::is_whitespace) {
        format!("'{arg}'")
    } else {
        arg.to_owned()
    }
}

/// Every lane of `tests/fixtures/test-lanes.toml` renders the command
/// `test-lane-commands.txt` records, alone and under the two callers the
/// gates are: one that names a profile and one that names a filterset. The
/// fixture's lanes between them set every typed key, so a change to how a
/// key becomes an argument shows up as a reviewed diff.
#[test]
fn every_typed_lane_key_renders_the_recorded_command() {
    let fixtures = testing::package().join("tests/fixtures");
    let test: TestCommandConfig = toml::from_str(
        &fs::read_to_string(fixtures.join("test-lanes.toml")).expect("the lane fixture exists"),
    )
    .expect("the lane fixture is a test configuration");
    let callers: [&[&str]; 3] = [
        &[],
        &["--profile", "ci", "--timings"],
        &["-E", "test(seek)"],
    ];
    let mut report = String::new();
    for name in test.lanes.keys() {
        for caller in callers {
            let mut args = vec![format!("--lane={name}")];
            args.extend(caller.iter().map(|arg| (*arg).to_owned()));
            let request = TestRequest::parse(&args).expect("parse request");
            let name = select_lane(&test, &request).expect("select lane");
            let command = lane_command(&test, name, &request).expect("lane command");
            report.push_str(&format!("# {name} [{}]\n", caller.join(" ")));
            report.push_str(&format!("  {}", command.get_program().to_string_lossy()));
            for arg in args_of(&command) {
                report.push(' ');
                report.push_str(&quoted(&arg));
            }
            report.push('\n');
            let mut envs = envs_of(&command);
            envs.sort();
            for (key, mut value) in envs {
                if key == "CARGO" && !test.lanes[name].env.contains_key("CARGO") {
                    assert_eq!(
                        value,
                        which::which(
                            cargo_metadata::MetadataCommand::new()
                                .cargo_command()
                                .get_program()
                        )
                        .expect("resolve Cargo")
                        .to_string_lossy()
                    );
                    value = "<cargo>".to_owned();
                }
                report.push_str(&format!("    {key}={value}\n"));
            }
        }
    }
    let snapshot = fixtures.join("test-lane-commands.txt");
    if std::env::var_os("KITHARA_UPDATE_SNAPSHOT").is_some() {
        fs::write(&snapshot, &report).expect("snapshot is writable");
    }
    let expected = fs::read_to_string(&snapshot).expect("the lane snapshot exists");
    assert_eq!(
        report, expected,
        "a test lane renders a different command than the snapshot records; \
         re-record with KITHARA_UPDATE_SNAPSHOT=1 only when the change is intended"
    );
}

pub(super) fn synthetic_project() -> ProjectConfig {
    let packages = |names: &[&str]| TestCargoOptions {
        packages: names.iter().map(|name| (*name).to_owned()).collect(),
        ..TestCargoOptions::default()
    };
    let workspace = TestCargoOptions {
        workspace: true,
        ..TestCargoOptions::default()
    };
    let mut lanes = BTreeMap::new();
    lanes.insert(
        "workspace".to_owned(),
        TestLaneConfig {
            cargo: workspace.clone(),
            ..TestLaneConfig::default()
        },
    );
    lanes.insert(
        "loom".to_owned(),
        TestLaneConfig {
            default_flash: Some(false),
            cargo: workspace,
            runner: TestRunner::Nextest(TestNextestRunner {
                filter: Some("test(loom_model_)".to_owned()),
                ..TestNextestRunner::default()
            }),
            default_features: vec!["demo/loom".to_owned()],
            ..TestLaneConfig::default()
        },
    );
    lanes.insert(
        "toolsmith".to_owned(),
        TestLaneConfig {
            cargo: packages(&["demo-tools"]),
            undeclared_toggles: vec![
                ctx_consts::FLASH_TOGGLE.to_owned(),
                ctx_consts::NO_BLOCK_TOGGLE.to_owned(),
                ctx_consts::LOAD_TOGGLE.to_owned(),
            ],
            ..TestLaneConfig::default()
        },
    );
    lanes.insert(
        "detector".to_owned(),
        TestLaneConfig {
            default_no_block: Some(true),
            default_load: Some(true),
            cargo: packages(&["demo-detector"]),
            ..TestLaneConfig::default()
        },
    );
    lanes.insert(
        "browser".to_owned(),
        TestLaneConfig {
            env: BTreeMap::from([("DEMO_BROWSER".to_owned(), "firefox".to_owned())]),
            default_flash: Some(false),
            cargo: TestCargoOptions {
                tests: vec!["web".to_owned()],
                ..packages(&["demo-web"])
            },
            runner: TestRunner::Cargo(TestCargoRunner {
                name_filters: vec!["selenium".to_owned()],
                no_capture: true,
                ..TestCargoRunner::default()
            }),
            ..TestLaneConfig::default()
        },
    );
    let mut net_backends = BTreeMap::new();
    net_backends.insert(
        "http".to_owned(),
        TestNetBackendConfig {
            features: Vec::new(),
        },
    );
    net_backends.insert(
        "native".to_owned(),
        TestNetBackendConfig {
            features: vec!["demo/native-net".to_owned()],
        },
    );
    ProjectConfig {
        affected: toml::Table::default(),
        ast_grep: kithara_devtools_context::common::project::AstGrepConfig::default(),
        architecture: kithara_devtools_context::common::project::ArchitectureConfig::default(),
        project: ProjectIdentity {
            name: "demo".to_owned(),
        },
        audit_clippy: AuditClippyConfig::default(),
        ci_report: kithara_devtools_context::common::project::CiReportConfig::default(),
        clippy: kithara_devtools_context::common::project::ClippyConfig::default(),
        health: HealthConfig::default(),
        test: TestCommandConfig {
            lanes,
            net_backends,
            platforms: BTreeMap::from([(
                "android".to_owned(),
                kithara_devtools_context::common::project::TestPlatformConfig {
                    filter: "test(/(^|::)platform_android_/)".to_owned(),
                },
            )]),
            required: kithara_devtools_context::common::project::TestRequiredConfig::default(),
            default_lane: "workspace".to_owned(),
            default_backend: "http".to_owned(),
            nextest_config: ".config/nextest.toml".to_owned(),
            known_flakes: Vec::new(),
            required_case_prefixes: BTreeMap::new(),
            features: vec!["base-feature".to_owned()],
            flash: toml::from_str::<TestFlashConfig>("features = ['virtual-time']\ndefault = true")
                .expect("flash config"),
            no_block: toml::from_str::<TestNoBlockConfig>(
                "features = ['nb-detect']\ndefault = false",
            )
            .expect("no-block config"),
            load: toml::from_str::<TestLoadConfig>("features = ['cpu-load']\ndefault = false")
                .expect("load config"),
            loom_lane: "loom".to_owned(),
        },
        lint_exclude: LintExcludeConfig::default(),
        workspace_scan: WorkspaceScan::default(),
        orphans: OrphansConfig::default(),
        quality: QualityConfig::default(),
        perf: PerfConfig::default(),
        stress: StressConfig::default(),
        ext: toml::Table::default(),
        tools: kithara_devtools_context::common::tools::ToolsConfig::default(),
    }
}

#[test]
fn lane_backend_default_does_not_override_an_explicit_request() {
    let mut project = synthetic_project();
    project.test.default_backend = "native".into();
    project
        .test
        .lanes
        .get_mut("workspace")
        .unwrap()
        .default_backend = Some("http".into());
    let default = TestRequest::parse(&["--flash=off".into()]).unwrap();
    let features = features_for(&project.test, "workspace", &default).unwrap();
    let explicit =
        TestRequest::parse(&["--flash=off".into(), "--net-backend=native".into()]).unwrap();
    let requested = features_for(&project.test, "workspace", &explicit).unwrap();
    assert_eq!(features, BTreeSet::from(["base-feature".into()]));
    assert_eq!(
        requested,
        BTreeSet::from(["base-feature".into(), "demo/native-net".into()])
    );
}

#[test]
fn lane_features_flash_and_backend() {
    let project = synthetic_project();
    let test = &project.test;
    let lane = &test.lanes[&test.default_lane];

    let feats = lane_features(
        test,
        lane,
        LaneToggles {
            flash: true,
            no_block: false,
            load: false,
        },
        "native",
    )
    .expect("features");
    assert!(feats.contains("base-feature"));
    assert!(feats.contains("virtual-time"));
    assert!(feats.contains("demo/native-net"));
    assert!(!feats.contains("nb-detect"));

    let feats = lane_features(
        test,
        lane,
        LaneToggles {
            flash: false,
            no_block: false,
            load: false,
        },
        "http",
    )
    .expect("features");
    assert_eq!(feats, BTreeSet::from(["base-feature".to_owned()]));
}

#[test]
fn features_default_request_omits_no_block() {
    let project = synthetic_project();
    let test = &project.test;
    let request = TestRequest::parse(&[]).expect("parse request");

    let feats = features_for(test, &test.default_lane, &request).expect("features");
    assert!(!feats.contains("nb-detect"));
}

#[test]
fn features_default_request_omits_load() {
    let project = synthetic_project();
    let request = TestRequest::parse(&[]).expect("parse request");

    let feats =
        features_for(&project.test, &project.test.default_lane, &request).expect("features");

    assert!(!feats.contains("cpu-load"));
}

#[test]
fn default_lane_command_resolves_cli_then_lane_then_project_backend() {
    let mut project = synthetic_project();
    project
        .test
        .lanes
        .get_mut("workspace")
        .expect("workspace")
        .default_backend = Some("native".to_owned());

    let lane_backend = lane_command(
        &project.test,
        &project.test.default_lane,
        &TestRequest::parse(&[]).expect("parse request"),
    )
    .expect("default lane command");
    assert!(
        args_of(&lane_backend)
            .iter()
            .any(|arg| arg.contains("demo/native-net"))
    );

    let cli_backend = lane_command(
        &project.test,
        &project.test.default_lane,
        &TestRequest::parse(&["--net-backend=http".to_owned()]).expect("parse request"),
    )
    .expect("default lane command");
    assert!(
        !args_of(&cli_backend)
            .iter()
            .any(|arg| arg.contains("demo/native-net"))
    );
}

#[test]
fn lane_backend_must_be_configured() {
    let mut project = synthetic_project();
    project
        .test
        .lanes
        .get_mut("browser")
        .expect("browser")
        .default_backend = Some("missing".to_owned());

    let error = validate_config(&project.test).expect_err("unknown lane backend fails");

    assert!(
        error
            .to_string()
            .contains("test.lanes.browser.default_backend")
    );
}

#[test]
fn no_block_on_adds_features_and_composes_with_flash_and_backend() {
    let project = synthetic_project();
    let test = &project.test;
    let request = TestRequest::parse(&[
        "--flash=on".to_owned(),
        "--no-block=on".to_owned(),
        "--net-backend=native".to_owned(),
    ])
    .expect("parse request");

    let feats = features_for(test, &test.default_lane, &request).expect("features");
    assert!(feats.contains("base-feature"));
    assert!(feats.contains("virtual-time"));
    assert!(feats.contains("demo/native-net"));
    assert!(feats.contains("nb-detect"));
}

#[test]
fn no_block_off_keeps_no_block_features_out() {
    let project = synthetic_project();
    let test = &project.test;
    let request = TestRequest::parse(&[
        "--flash=on".to_owned(),
        "--no-block=off".to_owned(),
        "--net-backend=native".to_owned(),
    ])
    .expect("parse request");

    let feats = features_for(test, &test.default_lane, &request).expect("features");
    assert!(!feats.contains("nb-detect"));
    assert!(feats.contains("virtual-time"));
}

#[test]
fn load_on_adds_features_and_composes_with_other_toggles_and_backend() {
    let project = synthetic_project();
    let request = TestRequest::parse(&[
        "--flash=on".to_owned(),
        "--no-block=on".to_owned(),
        "--load=on".to_owned(),
        "--net-backend=native".to_owned(),
    ])
    .expect("parse request");

    let feats =
        features_for(&project.test, &project.test.default_lane, &request).expect("features");

    assert_eq!(
        feats,
        BTreeSet::from([
            "base-feature".to_owned(),
            "cpu-load".to_owned(),
            "demo/native-net".to_owned(),
            "nb-detect".to_owned(),
            "virtual-time".to_owned(),
        ])
    );
}

#[test]
fn load_off_keeps_load_features_out() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--load=off".to_owned()]).expect("parse request");

    let feats =
        features_for(&project.test, &project.test.default_lane, &request).expect("features");

    assert!(!feats.contains("cpu-load"));
    assert!(feats.contains("virtual-time"));
}

#[test]
fn a_lane_that_asks_for_the_detector_gets_it_without_a_flag() {
    let project = synthetic_project();
    let test = &project.test;
    let request = TestRequest::parse(&[]).expect("parse request");

    let feats = features_for(test, "detector", &request).expect("features");

    assert!(feats.contains("nb-detect"));
}

#[test]
fn a_lane_that_asks_for_load_gets_it_without_a_flag() {
    let project = synthetic_project();
    let request = TestRequest::parse(&[]).expect("parse request");

    let feats = features_for(&project.test, "detector", &request).expect("features");

    assert!(feats.contains("cpu-load"));
}

#[test]
fn an_explicit_off_overrides_the_lane_detector_default() {
    let project = synthetic_project();
    let test = &project.test;
    let request = TestRequest::parse(&["--no-block=off".to_owned()]).expect("parse request");

    let feats = features_for(test, "detector", &request).expect("features");

    assert!(!feats.contains("nb-detect"));
}

#[test]
fn an_explicit_off_overrides_the_lane_load_default() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--load=off".to_owned()]).expect("parse request");

    let feats = features_for(&project.test, "detector", &request).expect("features");

    assert!(!feats.contains("cpu-load"));
    assert!(feats.contains("nb-detect"));
}

#[test]
fn a_lane_without_the_detector_stays_without_it_when_the_gate_asks_for_it() {
    let project = synthetic_project();
    let test = &project.test;
    let request = TestRequest::parse(&["--no-block=on".to_owned()]).expect("parse request");

    let feats = features_for(test, "toolsmith", &request).expect("features");

    assert!(
        !feats.contains("nb-detect"),
        "a lane whose packages do not declare the feature cannot be given it",
    );
}

#[test]
fn a_lane_without_load_stays_without_it_when_asked_for_it() {
    let mut project = synthetic_project();
    project.test.load.enabled = true;
    project
        .test
        .lanes
        .get_mut("toolsmith")
        .expect("toolsmith lane")
        .default_load = Some(true);

    for args in [vec![], vec!["--load=on".to_owned()]] {
        let request = TestRequest::parse(&args).expect("parse request");
        let choice = requested(&project.test, "toolsmith", Some(&request)).expect("lane");
        let feats = features_for(&project.test, "toolsmith", &request).expect("features");

        assert!(!choice.toggles.load);
        assert!(!feats.contains("cpu-load"));
    }
}

#[test]
fn load_resolves_cli_then_lane_then_project_default() {
    let mut project = synthetic_project();
    project.test.load.enabled = true;
    let default = TestRequest::parse(&[]).expect("parse request");

    assert!(
        features_for(&project.test, "workspace", &default)
            .expect("features")
            .contains("cpu-load")
    );

    project
        .test
        .lanes
        .get_mut("workspace")
        .expect("workspace lane")
        .default_load = Some(false);

    assert!(
        !features_for(&project.test, "workspace", &default)
            .expect("features")
            .contains("cpu-load")
    );

    let explicit = TestRequest::parse(&["--load=on".to_owned()]).expect("parse request");
    assert!(
        features_for(&project.test, "workspace", &explicit)
            .expect("features")
            .contains("cpu-load")
    );
}

#[test]
fn a_lane_without_the_virtual_clock_stays_without_it_when_asked_for_it() {
    let project = synthetic_project();
    let test = &project.test;
    let request = TestRequest::parse(&["--flash=on".to_owned()]).expect("parse request");

    let feats = features_for(test, "toolsmith", &request).expect("features");

    assert!(
        !feats.contains("virtual-time"),
        "a lane whose packages do not declare the feature cannot be given it",
    );
}

#[test]
fn no_block_bogus_mode_is_a_typed_error() {
    let error = TestRequest::parse(&["--no-block".to_owned(), "bogus".to_owned()])
        .expect_err("parse invalid no-block");

    assert!(error.to_string().contains("no-block"));
}

#[test]
fn no_block_space_form_parses_to_on() {
    let project = synthetic_project();
    let test = &project.test;
    let request =
        TestRequest::parse(&["--no-block".to_owned(), "on".to_owned()]).expect("parse request");

    let feats = features_for(test, &test.default_lane, &request).expect("features");
    assert!(feats.contains("nb-detect"));
}

#[test]
fn load_equals_and_space_forms_parse_all_toggle_values() {
    for (value, expected) in [
        ("on", true),
        ("true", true),
        ("off", false),
        ("false", false),
    ] {
        for args in [
            vec![format!("--load={value}")],
            vec!["--load".to_owned(), value.to_owned()],
        ] {
            let request = TestRequest::parse(&args).expect("parse request");

            assert_eq!(request.load, Some(expected));
            assert!(request.passthrough.is_empty());
        }
    }
}

#[test]
fn load_invalid_or_missing_value_is_a_typed_error() {
    for args in [
        vec!["--load".to_owned()],
        vec!["--load=".to_owned()],
        vec!["--load=bogus".to_owned()],
        vec!["--load".to_owned(), "bogus".to_owned()],
    ] {
        let error = TestRequest::parse(&args).expect_err("parse invalid load");

        assert!(error.to_string().contains("load"));
    }
}

#[test]
fn the_default_lane_renders_its_selection_features_and_the_callers_profile() {
    let project = synthetic_project();

    let command = command_of(
        &project,
        "workspace",
        NextestAction::Run,
        &["--profile", "perf"],
    )
    .expect("command");

    assert_eq!(command.get_program().to_string_lossy(), "cargo-nextest");
    assert_eq!(
        args_of(&command),
        [
            "nextest",
            "run",
            "--workspace",
            "--features",
            "base-feature,virtual-time",
            "--profile",
            "perf",
        ]
    );
}

#[test]
fn package_scope_replaces_workspace_selection() {
    let mut project = synthetic_project();
    project
        .test
        .lanes
        .get_mut("workspace")
        .expect("workspace lane")
        .cargo
        .exclude
        .push("excluded-package".to_owned());

    let args = args_of(
        &command_of(
            &project,
            "workspace",
            NextestAction::Run,
            &["-p", "one-package"],
        )
        .expect("command"),
    );

    assert!(!args.contains(&"--workspace".to_owned()));
    assert!(!args.contains(&"--exclude".to_owned()));
    assert!(args.windows(2).any(|args| args == ["-p", "one-package"]));
}

#[test]
fn the_inventory_lists_the_same_selection_the_run_builds() {
    let project = synthetic_project();
    let resolved = resolve(
        &project.test,
        &LaneChoice {
            backend: "http",
            lane: "workspace",
            toggles: LaneToggles {
                flash: true,
                no_block: true,
                load: true,
            },
        },
    )
    .expect("resolve");

    let command = resolved
        .command(
            NextestAction::List,
            &["--message-format".to_owned(), "json".to_owned()],
        )
        .expect("list command");

    assert_eq!(
        args_of(&command),
        [
            "nextest",
            "list",
            "--workspace",
            "--features",
            "base-feature,cpu-load,nb-detect,virtual-time",
            "--message-format",
            "json",
        ]
    );
}

#[test]
fn loom_flag_selects_model_lane_and_composes_with_flash() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--loom=on".to_owned(), "--flash=on".to_owned()])
        .expect("parse request");

    let name = select_lane(&project.test, &request).expect("select loom lane");
    assert_eq!(name, "loom");
    let features = features_for(&project.test, name, &request).expect("loom features");
    assert_eq!(
        features,
        BTreeSet::from([
            "base-feature".to_owned(),
            "demo/loom".to_owned(),
            "virtual-time".to_owned(),
        ])
    );
}

#[test]
fn loom_flag_with_no_block_on_composes_features() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--loom=on".to_owned(), "--no-block=on".to_owned()])
        .expect("parse request");

    let name = select_lane(&project.test, &request).expect("select loom lane");
    assert_eq!(name, "loom");
    let features = features_for(&project.test, name, &request).expect("loom features");
    assert_eq!(
        features,
        BTreeSet::from([
            "base-feature".to_owned(),
            "demo/loom".to_owned(),
            "nb-detect".to_owned(),
        ])
    );
}

#[test]
fn loom_flag_with_load_on_composes_features() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--loom=on".to_owned(), "--load=on".to_owned()])
        .expect("parse request");

    let name = select_lane(&project.test, &request).expect("select loom lane");
    let features = features_for(&project.test, name, &request).expect("loom features");

    assert_eq!(name, "loom");
    assert_eq!(
        features,
        BTreeSet::from([
            "base-feature".to_owned(),
            "cpu-load".to_owned(),
            "demo/loom".to_owned(),
        ])
    );
}

#[test]
fn loom_flag_rejects_an_explicit_non_model_lane() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--loom=on".to_owned(), "--lane=workspace".to_owned()])
        .expect("parse request");

    let error = select_lane(&project.test, &request).expect_err("lane conflict");
    assert!(
        error
            .to_string()
            .contains("conflicts with --lane=workspace")
    );
}

#[test]
fn a_lane_that_names_an_environment_runs_with_it() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--lane=browser".to_owned()]).expect("parse request");
    let name = select_lane(&project.test, &request).expect("select browser lane");

    let cmd = lane_command(&project.test, name, &request).expect("browser lane command");

    assert_eq!(
        envs_of(&cmd),
        vec![("DEMO_BROWSER".to_owned(), "firefox".to_owned())]
    );
}

/// A lane says which tests it runs with a filter, never with a runner profile
/// of its own: the caller's profile is how a gate gives every lane one retry
/// policy and one report, and a lane that swapped it out kept neither.
#[test]
fn a_lane_cannot_name_a_runner_profile() {
    let error = toml::from_str::<TestCommandConfig>(
        "[lanes.tools]\ncargo.packages = [\"demo-tools\"]\nrunner.nextest.profile = \"support\"\n",
    )
    .expect_err("a lane that names a runner profile is refused");

    assert!(
        error.to_string().contains("unknown field `profile`"),
        "{error}"
    );
}

#[test]
fn every_lane_takes_the_callers_profile() {
    let project = synthetic_project();
    let request = TestRequest::parse(&["--lane=detector", "--profile", "ci"].map(str::to_owned))
        .expect("parse request");
    let name = select_lane(&project.test, &request).expect("select detector lane");

    let cmd = lane_command(&project.test, name, &request).expect("detector lane command");

    assert!(
        args_of(&cmd)
            .windows(2)
            .any(|pair| pair == ["--profile", "ci"])
    );
}

#[test]
fn nextest_defaults_follow_the_resolved_flash_toggle() {
    let project = synthetic_project();
    for (lane, flags, expected) in [
        ("workspace", vec![], "flash"),
        ("workspace", vec!["--flash=off"], "fast"),
        ("workspace", vec!["--flash=on"], "flash"),
        ("toolsmith", vec!["--flash=on"], "fast"),
    ] {
        let request = TestRequest::parse(&flags.into_iter().map(str::to_owned).collect::<Vec<_>>())
            .expect("mode request");
        let resolved = requested_lane(&project.test, lane, &request).expect("resolved mode");
        for action in [NextestAction::List, NextestAction::Run] {
            let command = resolved.command(action, &[]).expect("mode command");
            assert!(
                envs_of(&command).contains(&("NEXTEST_PROFILE".to_owned(), expected.to_owned())),
                "{lane}: {command:?}"
            );
        }
    }
}

#[test]
fn a_configured_nextest_profile_survives_mode_resolution() {
    let mut project = synthetic_project();
    project
        .test
        .lanes
        .get_mut("workspace")
        .unwrap()
        .env
        .insert("NEXTEST_PROFILE".to_owned(), "stress".to_owned());
    let command = command_of(&project, "workspace", NextestAction::Run, &[]).unwrap();
    assert!(envs_of(&command).contains(&("NEXTEST_PROFILE".to_owned(), "stress".to_owned())));
}

#[test]
fn a_nextest_lane_supplies_cargo_unless_the_lane_names_it() {
    let mut project = synthetic_project();
    let request = TestRequest::parse(&[]).expect("parse request");
    let name = select_lane(&project.test, &request).expect("select default lane");

    let cmd = lane_command(&project.test, name, &request).expect("default lane command");

    assert_eq!(
        envs_of(&cmd),
        vec![
            (
                "CARGO".to_owned(),
                which::which(
                    cargo_metadata::MetadataCommand::new()
                        .cargo_command()
                        .get_program()
                )
                .expect("resolve Cargo")
                .to_string_lossy()
                .into_owned()
            ),
            ("NEXTEST_PROFILE".to_owned(), "flash".to_owned()),
        ]
    );

    project
        .test
        .lanes
        .get_mut("workspace")
        .expect("default lane")
        .env
        .insert("CARGO".to_owned(), "lane-cargo".to_owned());
    let command = lane_command(&project.test, "workspace", &request).expect("lane override");
    assert_eq!(
        envs_of(&command),
        vec![
            ("CARGO".to_owned(), "lane-cargo".to_owned()),
            ("NEXTEST_PROFILE".to_owned(), "flash".to_owned()),
        ]
    );
}

#[test]
fn a_nextest_lane_resolves_relative_cargo_before_its_path_changes() {
    const CHILD: &str = "KITHARA_RELATIVE_CARGO_PROBE";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").map_or("", |(_, rest)| rest);
        let test =
            format!("{module}::a_nextest_lane_resolves_relative_cargo_before_its_path_changes");
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &test, "--nocapture"])
            .env("CARGO", "cargo")
            .env(CHILD, "1")
            .output()
            .expect("run the relative Cargo contract");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "relative Cargo contract failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let temp = TempDir::new().expect("lane PATH directory");
    let mut project = synthetic_project();
    project
        .test
        .lanes
        .get_mut("workspace")
        .expect("default lane")
        .env
        .insert("PATH".to_owned(), temp.path().display().to_string());
    let request = TestRequest::parse(&[]).expect("parse request");
    let command = lane_command(&project.test, "workspace", &request).expect("lane command");
    let envs = envs_of(&command);
    let (_, cargo) = envs
        .iter()
        .find(|(key, _)| key == "CARGO")
        .expect("the lane supplies Cargo");
    let cargo = Path::new(cargo);
    assert!(cargo.is_absolute(), "Cargo remains relative: {cargo:?}");
    assert_eq!(
        cargo.file_name().expect("Cargo filename"),
        format!("cargo{}", std::env::consts::EXE_SUFFIX).as_str()
    );
    assert!(!cargo.starts_with(temp.path()), "Cargo uses the lane PATH");
}

/// A lane is clean only once its report agrees. The verdict lives past
/// the exit code because nextest exits zero on a retried pass, so a lane
/// read by status alone reported a defect that reproduced as a clean run.
///
/// The lane runs a program that exits without building anything while its
/// command line still names the runner profile it would have run under.
#[test]
fn a_green_status_is_not_the_whole_verdict_of_a_retrying_lane() {
    let temp = TempDir::new().expect("temp root");
    fs::create_dir_all(temp.path().join(".config")).expect("create .config");
    fs::write(
        temp.path().join(".config").join("nextest.toml"),
        "[profile.ci]\nretries = 1\n",
    )
    .expect("write nextest config");
    let mut project = synthetic_project();
    project.test.nextest_config = ".config/nextest.toml".to_owned();
    let mut command = Command::new("cargo");
    command.args(["--version", "nextest", "run", "--profile", "ci"]);

    let error = execute(&project.test, temp.path(), "retrying", &mut command)
        .expect_err("a lane that ran a retrying profile is judged by its report")
        .to_string();

    assert!(error.contains("declares no JUnit report"), "{error}");
}

#[cfg(unix)]
mod native {
    use super::*;

    fn failing(args: &[&str]) -> Command {
        let mut command = Command::new("false");
        command.args(args);
        command
    }

    #[test]
    fn a_lane_that_fails_before_its_tests_does_not_inherit_the_previous_report() {
        let temp = TempDir::new().expect("temp root");
        fs::create_dir_all(temp.path().join(".config")).expect("create .config");
        fs::write(
            temp.path().join(".config").join("nextest.toml"),
            consts::RETRYING_PROFILE,
        )
        .expect("write nextest config");
        let store = temp.path().join("target").join("nextest").join("ci");
        fs::create_dir_all(&store).expect("create store");
        fs::write(store.join("junit.xml"), consts::FAILED_AND_RETRIED).expect("leave a report");
        let mut project = synthetic_project();
        project.test.nextest_config = ".config/nextest.toml".to_owned();

        let error = execute(
            &project.test,
            temp.path(),
            "broken",
            &mut failing(&["nextest", "run", "--profile", "ci"]),
        )
        .expect_err("the lane exits non-zero")
        .to_string();

        assert!(error.contains("left no test report"), "{error}");
        assert!(!error.contains("stalled_target"), "{error}");
    }

    #[test]
    fn a_lane_whose_previous_report_cannot_be_removed_still_runs() {
        let temp = TempDir::new().expect("temp root");
        fs::create_dir_all(temp.path().join(".config")).expect("create .config");
        fs::write(
            temp.path().join(".config").join("nextest.toml"),
            consts::RETRYING_PROFILE,
        )
        .expect("write nextest config");
        let report = temp
            .path()
            .join("target")
            .join("nextest")
            .join("ci")
            .join("junit.xml");
        fs::create_dir_all(&report).expect("leave a report path no file removal clears");
        let mut project = synthetic_project();
        project.test.nextest_config = ".config/nextest.toml".to_owned();

        let error = execute(
            &project.test,
            temp.path(),
            "broken",
            &mut failing(&["nextest", "run", "--profile", "ci"]),
        )
        .expect_err("the lane exits non-zero");

        assert_eq!(
            error
                .downcast_ref::<ChildFailure>()
                .map(ChildFailure::exit_code),
            Some(1),
            "{error:#}"
        );
    }
}

#[test]
fn a_tolerated_flake_without_an_owner_is_not_configuration() {
    let mut project = synthetic_project();
    let mut flake = KnownFlake::default();
    flake.test = "kithara_queue::delayed_target".to_owned();
    project.test.known_flakes = vec![flake];

    let error = validate_config(&project.test)
        .expect_err("an entry nobody owns is a flake nobody removes")
        .to_string();

    assert!(error.contains("names no issue"), "{error}");
}

#[test]
fn a_resolved_lane_carries_its_environment_to_the_runner() {
    let project = synthetic_project();

    let resolved = resolve(
        &project.test,
        &requested(&project.test, "browser", None).expect("lane"),
    )
    .expect("resolve");

    assert_eq!(resolved.env["DEMO_BROWSER"], "firefox");
    let command = resolved.command(NextestAction::Run, &[]).expect("command");
    assert_eq!(
        envs_of(&command),
        vec![("DEMO_BROWSER".to_owned(), "firefox".to_owned())]
    );
}

#[test]
fn a_platform_adapter_can_build_a_named_lane_inventory() {
    let project = synthetic_project();
    let command = nextest_command_for_lane(
        &project,
        "loom",
        &["-p".to_owned(), "demo-platform-tests".to_owned()],
        NextestAction::List,
    )
    .expect("named lane inventory");

    assert_eq!(
        args_of(&command),
        [
            "nextest",
            "list",
            "--features",
            "base-feature,demo/loom",
            "-E",
            "test(loom_model_)",
            "-p",
            "demo-platform-tests",
        ]
    );
}

#[test]
fn a_nextest_lane_renders_its_typed_options_in_one_order() {
    let mut project = synthetic_project();
    project.test.lanes.insert("typed".to_owned(), typed_lane());

    let command =
        command_of(&project, "typed", NextestAction::Run, &["--timings"]).expect("command");

    assert_eq!(
        args_of(&command),
        [
            "nextest",
            "run",
            "-p",
            "demo",
            "--cargo-profile",
            "test-release",
            "--lib",
            "--test",
            "suite",
            "--features",
            "base-feature",
            "--test-threads",
            "1",
            "--ignore-default-filter",
            "-E",
            "test(fast)",
            "--timings",
        ]
    );
}

#[test]
fn archive_and_replay_separate_build_options_from_runtime_selection() {
    let mut project = synthetic_project();
    project.test.lanes.insert("typed".to_owned(), typed_lane());
    let lane = resolve(
        &project.test,
        &requested(&project.test, "typed", None).unwrap(),
    )
    .unwrap();
    let build = lane
        .command(
            NextestAction::Archive,
            &[
                "--target".into(),
                "aarch64-apple-ios-sim".into(),
                "--profile".into(),
                "ios".into(),
            ],
        )
        .unwrap();
    assert_eq!(
        args_of(&build),
        [
            "nextest",
            "archive",
            "-p",
            "demo",
            "--cargo-profile",
            "test-release",
            "--lib",
            "--test",
            "suite",
            "--features",
            "base-feature",
            "--target",
            "aarch64-apple-ios-sim",
            "--profile",
            "ios"
        ]
    );
    let replay = lane
        .command_from_archive(
            NextestAction::Run,
            Path::new("suite.tar.zst"),
            &["--profile".into(), "ios".into(), "--no-tests=fail".into()],
        )
        .unwrap();
    assert_eq!(
        args_of(&replay),
        [
            "nextest",
            "run",
            "--test-threads",
            "1",
            "--ignore-default-filter",
            "-E",
            "test(fast)",
            "--profile",
            "ios",
            "--no-tests=fail",
            "--archive-file",
            "suite.tar.zst"
        ]
    );
    let clock = |command: &Command| {
        envs_of(command)
            .into_iter()
            .find(|(name, _)| name == "NEXTEST_PROFILE")
            .unwrap()
    };
    assert_eq!(clock(&build), clock(&replay));
    assert!(
        lane.command_from_archive(NextestAction::Archive, Path::new("suite.tar.zst"), &[])
            .is_err()
    );
    let list = lane
        .command_from_archive(NextestAction::List, Path::new("suite.tar.zst"), &[])
        .unwrap();
    assert!(!args_of(&list).iter().any(|arg| arg == "--test-threads"));
}

/// `nextest list` refuses `--test-threads`; a thread count only shapes a
/// run.
#[test]
fn listing_a_lane_leaves_its_thread_count_to_the_run() {
    let mut project = synthetic_project();
    project.test.lanes.insert("typed".to_owned(), typed_lane());

    let args = args_of(&command_of(&project, "typed", NextestAction::List, &[]).expect("list"));

    assert_eq!(
        args.get(..2),
        Some(["nextest", "list"].map(str::to_owned).as_slice())
    );
    assert!(!args.contains(&"--test-threads".to_owned()), "{args:?}");
}

#[test]
fn a_cargo_lane_hands_its_name_filters_to_the_test_binary() {
    let project = synthetic_project();

    let command = command_of(
        &project,
        "browser",
        NextestAction::Run,
        &["--timings", "--", "--ignored"],
    )
    .expect("command");

    assert_eq!(
        args_of(&command),
        [
            "test",
            "-p",
            "demo-web",
            "--test",
            "web",
            "--features",
            "base-feature",
            "--timings",
            "--",
            "selenium",
            "--nocapture",
            "--ignored",
        ]
    );
}

#[test]
fn a_doc_lane_runs_the_doctests_of_its_selection() {
    let mut project = synthetic_project();
    project.test.lanes.insert(
        "doc".to_owned(),
        TestLaneConfig {
            default_flash: Some(false),
            cargo: TestCargoOptions {
                profile: Some("test-release".to_owned()),
                exclude: vec!["demo-fuzz".to_owned()],
                workspace: true,
                ..TestCargoOptions::default()
            },
            runner: TestRunner::Cargo(TestCargoRunner {
                doc: true,
                ..TestCargoRunner::default()
            }),
            ..TestLaneConfig::default()
        },
    );

    let command =
        command_of(&project, "doc", NextestAction::Run, &["--profile", "ci"]).expect("command");

    assert_eq!(
        args_of(&command),
        [
            "test",
            "--doc",
            "--workspace",
            "--exclude",
            "demo-fuzz",
            "--profile",
            "test-release",
            "--features",
            "base-feature",
        ]
    );
}

#[test]
fn a_cargo_lane_has_no_inventory_to_list() {
    let project = synthetic_project();

    let error = command_of(&project, "browser", NextestAction::List, &[])
        .expect_err("cargo test lists nothing")
        .to_string();

    assert!(error.contains("has no inventory to list"), "{error}");
}

#[test]
fn a_lane_selects_exactly_one_of_the_workspace_and_its_packages() {
    for cargo in [
        TestCargoOptions::default(),
        TestCargoOptions {
            packages: vec!["demo".to_owned()],
            workspace: true,
            ..TestCargoOptions::default()
        },
    ] {
        let mut project = synthetic_project();
        project.test.lanes.insert(
            "odd".to_owned(),
            TestLaneConfig {
                cargo,
                ..TestLaneConfig::default()
            },
        );

        let error = validate_config(&project.test)
            .expect_err("a lane selects one way")
            .to_string();

        assert!(
            error.contains("test.lanes.odd.cargo needs exactly one"),
            "{error}"
        );
    }
}

#[test]
fn an_exclusion_needs_a_workspace_lane() {
    let mut project = synthetic_project();
    project.test.lanes.insert(
        "odd".to_owned(),
        TestLaneConfig {
            cargo: TestCargoOptions {
                exclude: vec!["demo-fuzz".to_owned()],
                packages: vec!["demo".to_owned()],
                ..TestCargoOptions::default()
            },
            ..TestLaneConfig::default()
        },
    );

    let error = validate_config(&project.test)
        .expect_err("exclude narrows only a workspace")
        .to_string();

    assert!(
        error.contains("test.lanes.odd.cargo.exclude needs"),
        "{error}"
    );
}

/// A caller's package selection replaces any lane's workspace
/// selection, so `-p` narrows the doc and loom lanes as it narrows the
/// default one.
#[test]
fn a_caller_package_narrows_every_workspace_lane() {
    let project = synthetic_project();
    for caller in [
        vec!["--package=demo-core"],
        vec!["-p", "demo-core"],
        vec!["-pdemo-core"],
    ] {
        let args =
            args_of(&command_of(&project, "loom", NextestAction::Run, &caller).expect("command"));
        assert!(!args.contains(&"--workspace".to_owned()), "{args:?}");
        for arg in caller {
            assert!(args.iter().any(|actual| actual == arg), "{args:?}");
        }
    }
}

#[test]
fn package_like_test_arguments_preserve_workspace_selection() {
    let mut project = synthetic_project();
    project
        .test
        .lanes
        .get_mut("workspace")
        .expect("workspace lane")
        .cargo
        .exclude = vec!["kithara-ui".to_owned()];
    let caller = ["--", "--skip", "-pkept"];
    let command = command_of(&project, "workspace", NextestAction::Run, &caller)
        .expect("render workspace command");
    let args = args_of(&command);
    assert!(args.contains(&"--workspace".to_owned()), "{args:?}");
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--exclude", "kithara-ui"]),
        "{args:?}"
    );
    assert!(args.ends_with(&caller.map(str::to_owned)), "{args:?}");
}

/// The one difference between the two runners' cargo arguments is the
/// spelling of the Cargo profile.
#[test]
fn the_runners_translate_only_the_profile_flag() {
    let mut project = synthetic_project();
    project.test.lanes.insert("typed".to_owned(), typed_lane());
    let resolved = resolve(
        &project.test,
        &requested(&project.test, "typed", None).expect("lane"),
    )
    .expect("resolve");

    let for_nextest = resolved.cargo_args("--cargo-profile", false);
    let for_cargo = resolved.cargo_args("--profile", false);

    assert_eq!(
        for_nextest
            .iter()
            .map(|arg| if arg == "--cargo-profile" {
                "--profile"
            } else {
                arg.as_str()
            })
            .collect::<Vec<_>>(),
        for_cargo
    );
}

/// nextest unions repeated `-E`, so a caller filterset would widen a
/// filtered lane; the lane's filter and the caller's are intersected into
/// one expression instead, whatever spelling the caller used.
#[test]
fn a_caller_filterset_narrows_a_filtered_lane() {
    let project = synthetic_project();

    let args = args_of(
        &command_of(
            &project,
            "loom",
            NextestAction::Run,
            &[
                "-E",
                "test(seek)",
                "--filterset",
                "test(a)",
                "--filter-expr=test(b)",
                "-Etest(c)",
                "--timings",
            ],
        )
        .expect("command"),
    );

    assert_eq!(
        args.iter().filter(|arg| *arg == "-E").count(),
        1,
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair
            == [
                "-E",
                "(test(loom_model_)) & ((test(seek)) | (test(a)) | (test(b)) | (test(c)))"
            ]),
        "{args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg.starts_with("--filter")),
        "{args:?}"
    );
    assert_eq!(args.last().map(String::as_str), Some("--timings"));
}

/// A filterset flag the caller leaves without a value is a mistyped request,
/// not a request for the lane's whole selection.
#[test]
fn a_caller_filterset_flag_without_a_value_is_refused() {
    let project = synthetic_project();

    for flag in ["-E", "--filterset", "--filter-expr"] {
        let error = command_of(&project, "loom", NextestAction::Run, &["--timings", flag])
            .expect_err("a filterset flag without a value");
        assert!(
            format!("{error:#}").contains(&format!("`{flag}` needs a filterset")),
            "{error:#}"
        );
    }
}

#[test]
fn a_caller_filterset_passes_through_an_unfiltered_lane() {
    let project = synthetic_project();

    let args = args_of(
        &command_of(
            &project,
            "workspace",
            NextestAction::Run,
            &["-E", "test(seek)"],
        )
        .expect("command"),
    );

    assert!(
        args.ends_with(&["-E".to_owned(), "test(seek)".to_owned()]),
        "{args:?}"
    );
}

fn request_of(args: &[&str]) -> Result<TestRequest> {
    TestRequest::parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
}

fn filtersets(args: &[String]) -> Vec<&str> {
    args.windows(2)
        .filter(|pair| pair[0] == "-E")
        .map(|pair| pair[1].as_str())
        .collect()
}

/// A narrowed request only takes tests away: its filterset is intersected
/// with the lane's own and with the caller's, whose filtersets nextest would
/// otherwise union with it.
#[test]
fn a_narrowed_request_runs_only_what_every_filterset_selects() {
    let project = synthetic_project();
    let request = request_of(&["--narrow=test(seek)", "-E", "test(a)", "-E", "test(b)"])
        .expect("parse request");

    let filtered = args_of(&lane_command(&project.test, "loom", &request).expect("command"));
    let unfiltered = args_of(&lane_command(&project.test, "workspace", &request).expect("command"));

    assert_eq!(
        filtersets(&filtered),
        ["((test(loom_model_)) & ((test(seek)))) & ((test(a)) | (test(b)))"],
        "{filtered:?}"
    );
    assert_eq!(
        filtersets(&unfiltered),
        ["(test(seek)) & ((test(a)) | (test(b)))"],
        "{unfiltered:?}"
    );
    assert!(
        !filtered
            .iter()
            .chain(&unfiltered)
            .any(|arg| arg.contains("--narrow")),
        "the harness consumes its own flag"
    );
}

/// A platform restriction is one more intersection: it takes away every test
/// not declared for the platform, whatever the lane, narrow or caller select.
#[test]
fn a_platform_restricted_request_runs_only_the_declared_tests() {
    let project = synthetic_project();
    let request = request_of(&["--platform=android", "--narrow=test(seek)", "-E", "test(a)"])
        .expect("parse request");

    let filtered = args_of(&lane_command(&project.test, "loom", &request).expect("command"));
    let unfiltered = args_of(&lane_command(&project.test, "workspace", &request).expect("command"));

    assert_eq!(
        filtersets(&filtered),
        [
            "(((test(loom_model_)) & ((test(/(^|::)platform_android_/)))) & ((test(seek)))) & ((test(a)))"
        ],
        "{filtered:?}"
    );
    assert_eq!(
        filtersets(&unfiltered),
        ["((test(/(^|::)platform_android_/)) & ((test(seek)))) & ((test(a)))"],
        "{unfiltered:?}"
    );
    assert!(
        !filtered
            .iter()
            .chain(&unfiltered)
            .any(|arg| arg.contains("--platform")),
        "the harness consumes its own flag"
    );
}

/// A platform the configuration does not define is refused with the ones it
/// does, before any lane is planned.
#[test]
fn an_unknown_platform_is_refused_with_the_known_ones() {
    let project = synthetic_project();
    let request = request_of(&["--platform=plan9"]).expect("parse request");
    let error =
        lane_command(&project.test, "workspace", &request).expect_err("an unknown platform");
    let message = format!("{error:#}");
    assert!(
        message.contains("`plan9`") && message.contains("android"),
        "{message}"
    );
    for args in [
        &["--platform"][..],
        &["--platform="],
        &["--platform", "--lane=loom"],
        &["--platform=a", "--platform=b"],
    ] {
        assert!(request_of(args).is_err(), "accepted {args:?}");
    }
}

/// A `cargo test` lane has no filterset, so a narrowed request cannot be
/// honoured there and is refused rather than run whole.
#[test]
fn a_cargo_test_lane_refuses_a_narrowed_request() {
    let project = synthetic_project();
    let request = request_of(&["--narrow=test(seek)"]).expect("parse request");

    let error = lane_command(&project.test, "browser", &request)
        .expect_err("a cargo test lane asked to narrow");

    assert!(
        format!("{error:#}").contains("a filterset cannot narrow"),
        "{error:#}"
    );
}

/// A narrowing flag without a filterset is a mistyped request, not a request
/// for the whole lane.
#[test]
fn a_narrowing_flag_without_a_filterset_is_refused() {
    for args in [&["--narrow"][..], &["--narrow="], &["--narrow", " "]] {
        let error = request_of(args).expect_err("a narrowing flag without a filterset");
        assert!(
            format!("{error:#}").contains("--narrow needs a filterset"),
            "{args:?}: {error:#}"
        );
    }
}

fn narrowing_workspace() -> (TempDir, ProjectConfig) {
    let temp = TempDir::new().expect("narrowing workspace");
    let root = temp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['demo-facade', 'demo-net', 'demo-suite', 'demo-support']\nresolver = '3'\n",
    )
    .expect("workspace manifest");

    for dir in [
        "demo-facade/src",
        "demo-net/src/outer/nested",
        "demo-net/tests",
        "demo-suite/tests",
        "demo-suite/custom_dir",
        "demo-support/src",
    ] {
        fs::create_dir_all(root.join(dir)).expect("package directory");
    }

    fs::write(
        root.join("demo-facade/Cargo.toml"),
        "[package]\nname = 'demo-facade'\nversion = '0.1.0'\nedition = '2024'\n\
         [features]\n\
         default = ['net']\n\
         net = ['dep:demo-net']\n\
         native-net = ['demo-net?/client-native']\n\
         virtual-time = ['demo-support/virtual-time']\n\
         [dependencies]\n\
         demo-net = { path = '../demo-net', optional = true }\n\
         demo-support = { path = '../demo-support' }\n",
    )
    .expect("facade manifest");
    fs::write(root.join("demo-facade/src/lib.rs"), "").expect("facade lib");

    fs::write(
        root.join("demo-net/Cargo.toml"),
        "[package]\nname = 'demo-net'\nversion = '0.1.0'\nedition = '2024'\n\
         [features]\n\
         client-native = []\n\
         virtual-time = []\n\
         [dependencies]\n\
         demo-support = { path = '../demo-support' }\n",
    )
    .expect("net manifest");
    fs::write(
        root.join("demo-net/src/lib.rs"),
        "mod outer {\n    mod nested;\n}\n",
    )
    .expect("net lib");
    fs::write(root.join("demo-net/src/outer/nested.rs"), "mod leaf;\n").expect("net nested");
    fs::write(
        root.join("demo-net/src/outer/nested/leaf.rs"),
        "#[kithara::test(platform = android)]\nfn net_platform_contract() {}\n",
    )
    .expect("net leaf");
    fs::write(
        root.join("demo-net/tests/net_extra.rs"),
        "#[test]\nfn portable_only() {}\n",
    )
    .expect("net extra");

    write_narrowing_suite(root);

    fs::write(
        root.join("demo-support/Cargo.toml"),
        "[package]\nname = 'demo-support'\nversion = '0.1.0'\nedition = '2024'\n\
         [features]\nvirtual-time = []\n",
    )
    .expect("support manifest");
    fs::write(
        root.join("demo-support/src/lib.rs"),
        "// platform = android\npub const MARKER: &str = \"platform = android\";\n",
    )
    .expect("support lib");

    let mut project = synthetic_project();
    project.test.features.clear();
    project.test.platforms.insert(
        "ios".to_owned(),
        kithara_devtools_context::common::project::TestPlatformConfig {
            filter: "test(/(^|::)platform_ios_/)".to_owned(),
        },
    );
    project.test.net_backends.insert(
        "native".to_owned(),
        TestNetBackendConfig {
            features: vec!["demo-facade/native-net".to_owned()],
        },
    );
    project.test.lanes.insert(
        "platform-lane".to_owned(),
        TestLaneConfig {
            cargo: TestCargoOptions {
                packages: vec![
                    "demo-facade".to_owned(),
                    "demo-net".to_owned(),
                    "demo-suite".to_owned(),
                    "demo-support".to_owned(),
                ],
                ..TestCargoOptions::default()
            },
            ..TestLaneConfig::default()
        },
    );
    project.test.lanes.insert(
        "filtered-lane".to_owned(),
        TestLaneConfig {
            cargo: TestCargoOptions {
                packages: vec![
                    "demo-facade".to_owned(),
                    "demo-net".to_owned(),
                    "demo-suite".to_owned(),
                    "demo-support".to_owned(),
                ],
                ..TestCargoOptions::default()
            },
            runner: TestRunner::Nextest(TestNextestRunner {
                filter: Some("binary(custom_suite) | package(=demo-net)".to_owned()),
                ..TestNextestRunner::default()
            }),
            ..TestLaneConfig::default()
        },
    );
    project.test.lanes.insert(
        "support-only".to_owned(),
        TestLaneConfig {
            cargo: TestCargoOptions {
                packages: vec!["demo-support".to_owned()],
                ..TestCargoOptions::default()
            },
            ..TestLaneConfig::default()
        },
    );
    (temp, project)
}

fn write_narrowing_suite(root: &Path) {
    fs::write(
        root.join("demo-suite/Cargo.toml"),
        "[package]\nname = 'demo-suite'\nversion = '0.1.0'\nedition = '2024'\n\
         autotests = false\n\
         [features]\n\
         remote = []\n\
         [[test]]\nname = 'suite'\npath = 'tests/suite.rs'\n\
         [[test]]\nname = 'custom_suite'\npath = 'custom_dir/entry.rs'\n\
         [[test]]\nname = 'other'\npath = 'tests/other.rs'\n\
         [[test]]\nname = 'gated'\npath = 'tests/gated.rs'\nrequired-features = ['remote']\n",
    )
    .expect("suite manifest");
    fs::write(
        root.join("demo-suite/tests/suite.rs"),
        "#[path = \"cases.rs\"]\nmod cases;\n",
    )
    .expect("suite entry");
    fs::write(
        root.join("demo-suite/tests/cases.rs"),
        "#[kithara::test]\nfn portable_case() {}\n\
         #[kithara::test]\n\
         #[case::portable(0)]\n\
         #[case::native(platform = android, 1)]\n\
         #[case::sim(platform = ios, 2)]\n\
         fn mixed_contract() {}\n",
    )
    .expect("suite cases");
    fs::write(root.join("demo-suite/custom_dir/entry.rs"), "mod sub;\n").expect("custom entry");
    fs::write(
        root.join("demo-suite/custom_dir/sub.rs"),
        "#[kithara::test(platform = ios)]\nfn sim_custom_contract() {}\n",
    )
    .expect("custom sub");
    fs::write(
        root.join("demo-suite/tests/other.rs"),
        "#[test]\nfn portable_suite() {}\n",
    )
    .expect("other test");
    fs::write(
        root.join("demo-suite/tests/gated.rs"),
        "#[kithara::test(platform = android)]\nfn gated_contract() {}\n",
    )
    .expect("gated test");
}

#[test]
fn narrow_package_restricts_build_to_that_package_and_projects_facade_features() {
    let (temp, project) = narrowing_workspace();
    let request = request_of(&[
        "--net-backend=native",
        "--narrow=package(=demo-net)",
        "--flash=on",
    ])
    .expect("parse request");

    let lane = requested_lane_for_workspace(
        &project.test,
        temp.path(),
        "workspace",
        &request,
        test_targets_for_platform,
    )
    .expect("narrowed workspace lane");
    let args = args_of(
        &lane
            .command(NextestAction::Run, &request.passthrough)
            .expect("command"),
    );

    assert!(!args.contains(&"--workspace".to_owned()), "{args:?}");
    assert_eq!(lane.cargo.packages, ["demo-net"]);
    assert!(!lane.cargo.lib && lane.cargo.tests.is_empty(), "{args:?}");
    assert_eq!(
        lane.features,
        [
            "demo-net/client-native",
            "demo-support/virtual-time",
            "virtual-time",
        ]
    );
}

#[test]
fn platform_restriction_narrows_build_to_declaring_packages_and_targets() {
    let (temp, project) = narrowing_workspace();
    let request = request_of(&["--lane=platform-lane", "--platform=android", "--flash=on"])
        .expect("parse request");

    let lane = requested_lane_for_workspace(
        &project.test,
        temp.path(),
        "platform-lane",
        &request,
        test_targets_for_platform,
    )
    .expect("narrowed platform lane");
    let args = args_of(
        &lane
            .command(NextestAction::Run, &request.passthrough)
            .expect("command"),
    );

    assert_eq!(lane.cargo.packages, ["demo-net", "demo-suite"]);
    assert!(lane.cargo.lib, "{args:?}");
    assert_eq!(lane.cargo.tests, ["suite"]);
    assert_eq!(
        filtersets(&args),
        ["test(/(^|::)platform_android_/)"],
        "mixed binary keeps exact platform filter: {args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["-p", "demo-net"])
            && args.windows(2).any(|pair| pair == ["-p", "demo-suite"])
            && !args.contains(&"demo-facade".to_owned())
            && !args.contains(&"demo-support".to_owned())
            && args.contains(&"--lib".to_owned())
            && args.windows(2).any(|pair| pair == ["--test", "suite"])
            && !args.contains(&"custom_suite".to_owned())
            && !args.contains(&"net_extra".to_owned())
            && !args.contains(&"other".to_owned())
            && !args.contains(&"gated".to_owned()),
        "{args:?}"
    );
}

#[test]
fn platform_restriction_narrows_declared_binary_unit_tests() {
    let (temp, project) = narrowing_workspace();
    let root = temp.path();
    fs::create_dir_all(root.join("demo-suite/src/bin")).unwrap();
    fs::write(
        root.join("demo-suite/src/bin/observer.rs"),
        "fn main() {}\n#[kithara::test(platform = android)]\nfn native_observation() {}\n",
    )
    .unwrap();
    fs::write(root.join("demo-suite/src/bin/helper.rs"), "fn main() {}\n").unwrap();
    let request =
        request_of(&["--lane=platform-lane", "--platform=android", "--flash=off"]).unwrap();
    let lane = requested_lane_for_workspace(
        &project.test,
        root,
        "platform-lane",
        &request,
        test_targets_for_platform,
    )
    .expect("a platform lane can select binary, library and integration tests together");
    let args = args_of(&lane.command(NextestAction::Run, &[]).unwrap());
    assert_eq!(lane.cargo.packages, ["demo-net", "demo-suite"]);
    assert!(args.contains(&"--lib".to_owned()), "{args:?}");
    assert!(
        args.windows(2).any(|pair| pair == ["--test", "suite"]),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["--bin", "observer"]),
        "{args:?}"
    );
    assert!(!args.contains(&"helper".to_owned()), "{args:?}");
    assert_eq!(filtersets(&args), ["test(/(^|::)platform_android_/)"]);
}

#[test]
fn an_inactive_same_named_binary_cannot_expand_a_platform_build() {
    let (temp, project) = narrowing_workspace();
    let root = temp.path();
    fs::create_dir_all(root.join("demo-suite/src/bin")).unwrap();
    fs::write(
        root.join("demo-suite/src/bin/observer.rs"),
        "fn main() {}\n#[kithara::test(platform = android)]\nfn native_observation() {}\n",
    )
    .unwrap();
    let manifest = root.join("demo-net/Cargo.toml");
    let mut source = fs::read_to_string(&manifest).unwrap();
    source.push_str(
        "\n[[bin]]\nname = 'observer'\npath = 'src/observer.rs'\nrequired-features = ['client-native']\n",
    );
    fs::write(manifest, source).unwrap();
    fs::write(root.join("demo-net/src/observer.rs"), "fn main() {}\n").unwrap();
    let request =
        request_of(&["--lane=platform-lane", "--platform=android", "--flash=off"]).unwrap();
    let error = requested_lane_for_workspace(
        &project.test,
        root,
        "platform-lane",
        &request,
        test_targets_for_platform,
    )
    .expect_err("a binary selector cannot also select an inactive binary in a selected package");
    assert!(
        format!("{error:#}").contains("inactive bin target `demo-net::bin/observer`"),
        "{error:#}"
    );
}

#[test]
fn arbitrary_configured_platform_selects_mixed_and_custom_path_targets() {
    let (temp, project) = narrowing_workspace();
    let (lane, passthrough) = resolve_lane_for_workspace(
        &project,
        temp.path(),
        &[
            "--lane=platform-lane",
            "--platform=ios",
            "--flash=off",
            "--target",
            "aarch64-apple-ios-sim",
        ]
        .map(str::to_owned),
        test_targets_for_platform,
    )
    .expect("narrowed ios lane");
    let args = args_of(
        &lane
            .command(NextestAction::Run, &passthrough)
            .expect("command"),
    );

    assert_eq!(lane.cargo.packages, ["demo-suite"]);
    assert!(!lane.cargo.lib, "{args:?}");
    assert_eq!(lane.cargo.tests, ["custom_suite", "suite"]);
    assert_eq!(filtersets(&args), ["test(/(^|::)platform_ios_/)"]);
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--target", "aarch64-apple-ios-sim"]),
        "{args:?}"
    );
}

#[test]
fn lane_filter_platform_and_narrow_intersect_packages_and_targets() {
    let (temp, project) = narrowing_workspace();
    let by_narrow = request_of(&[
        "--lane=platform-lane",
        "--platform=android",
        "--narrow=package(=demo-suite)",
        "--flash=off",
    ])
    .expect("parse narrow request");
    let narrow_lane = requested_lane_for_workspace(
        &project.test,
        temp.path(),
        "platform-lane",
        &by_narrow,
        test_targets_for_platform,
    )
    .expect("intersected lane");
    assert_eq!(narrow_lane.cargo.packages, ["demo-suite"]);
    assert!(!narrow_lane.cargo.lib);
    assert_eq!(narrow_lane.cargo.tests, ["suite"]);

    let by_lane_filter = request_of(&["--lane=filtered-lane", "--platform=ios", "--flash=off"])
        .expect("parse filtered-lane request");
    let filtered_lane = requested_lane_for_workspace(
        &project.test,
        temp.path(),
        "filtered-lane",
        &by_lane_filter,
        test_targets_for_platform,
    )
    .expect("lane filter intersected with platform");
    assert_eq!(filtered_lane.cargo.packages, ["demo-suite"]);
    assert!(!filtered_lane.cargo.lib);
    assert_eq!(filtered_lane.cargo.tests, ["custom_suite"]);
}

#[test]
fn empty_platform_or_narrow_selection_fails_without_building_the_whole_lane() {
    let (temp, project) = narrowing_workspace();

    let empty_platform =
        request_of(&["--lane=support-only", "--platform=android"]).expect("parse platform request");
    let platform_error = requested_lane_for_workspace(
        &project.test,
        temp.path(),
        "support-only",
        &empty_platform,
        test_targets_for_platform,
    )
    .expect_err("no platform tests in demo-support");
    assert!(
        format!("{platform_error:#}").contains("matches no test targets for platform `android`"),
        "{platform_error:#}"
    );

    let disjoint_narrow = request_of(&["--lane=support-only", "--narrow=package(=demo-net)"])
        .expect("parse narrow request");
    let narrow_error = requested_lane_for_workspace(
        &project.test,
        temp.path(),
        "support-only",
        &disjoint_narrow,
        test_targets_for_platform,
    )
    .expect_err("disjoint package selection");
    assert!(
        format!("{narrow_error:#}").contains("matches no test targets"),
        "{narrow_error:#}"
    );
}

#[test]
fn an_inactive_same_named_target_cannot_expand_a_platform_build() {
    let temp = TempDir::new().expect("sibling workspace");
    let root = temp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['pkg-a', 'pkg-b']\nresolver = '3'\n",
    )
    .expect("workspace manifest");
    for dir in ["pkg-a/tests", "pkg-b/src", "pkg-b/tests"] {
        fs::create_dir_all(root.join(dir)).expect("package directory");
    }
    fs::write(
        root.join("pkg-a/Cargo.toml"),
        "[package]\nname = 'pkg-a'\nversion = '0.1.0'\nedition = '2024'\n\
         autotests = false\n\
         [[test]]\nname = 'suite'\npath = 'tests/suite.rs'\n\
         [[test]]\nname = 'unused'\npath = 'tests/unused.rs'\n",
    )
    .expect("pkg-a manifest");
    fs::write(
        root.join("pkg-a/tests/suite.rs"),
        "#[kithara::test(platform = android)]\nfn a_contract() {}\n",
    )
    .expect("pkg-a suite");
    fs::write(root.join("pkg-a/tests/unused.rs"), "").expect("pkg-a unused");

    fs::write(
        root.join("pkg-b/Cargo.toml"),
        "[package]\nname = 'pkg-b'\nversion = '0.1.0'\nedition = '2024'\n\
         autotests = false\n\
         [features]\nremote = []\n\
         [[test]]\nname = 'suite'\npath = 'tests/suite.rs'\nrequired-features = ['remote']\n",
    )
    .expect("pkg-b manifest");
    fs::write(
        root.join("pkg-b/src/lib.rs"),
        "#[kithara::test(platform = android)]\nfn b_contract() {}\n",
    )
    .expect("pkg-b lib");
    fs::write(root.join("pkg-b/tests/suite.rs"), "").expect("pkg-b suite");

    let mut project = synthetic_project();
    project.test.features.clear();
    let request = request_of(&["--platform=android", "--flash=off"]).expect("parse request");
    let error = requested_lane_for_workspace(
        &project.test,
        root,
        "workspace",
        &request,
        test_targets_for_platform,
    )
    .expect_err("Cargo cannot select the active suite without selecting the inactive one");

    assert!(
        format!("{error:#}").contains("inactive test target `pkg-b::suite`"),
        "{error:#}"
    );
}

#[test]
fn doc_lane_applies_and_validates_package_doc_test_metadata() {
    let temp = TempDir::new().expect("workspace");
    let root = temp.path();
    let write_pkg = |name: &str, feat_toml: &str, doc_feat: &str| {
        fs::create_dir_all(root.join(name).join("src")).expect("dir");
        let toml = format!(
            "[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n\
             [package.metadata.kithara.doc-tests]\nfeatures=['{doc_feat}']\n{feat_toml}"
        );
        fs::write(root.join(name).join("Cargo.toml"), toml).expect("toml");
        fs::write(root.join(name).join("src/lib.rs"), "").expect("lib");
    };
    let ws = "[workspace]\nmembers=['pkg-a','pkg-b','pkg-ui']\nresolver='3'\n";
    fs::write(root.join("Cargo.toml"), ws).expect("ws");
    write_pkg("pkg-a", "[features]\ndsp=[]\n", "dsp");
    write_pkg("pkg-b", "[features]\nqueue=[]\nclient-wreq=[]\n", "queue");
    write_pkg("pkg-ui", "[features]\ngpu=[]\n", "gpu");

    let mut project = synthetic_project();
    let doc_lane = TestLaneConfig {
        default_flash: Some(false),
        cargo: TestCargoOptions {
            profile: Some("test-release".into()),
            exclude: vec!["pkg-ui".into()],
            workspace: true,
            ..TestCargoOptions::default()
        },
        runner: TestRunner::Cargo(TestCargoRunner {
            doc: true,
            ..TestCargoRunner::default()
        }),
        ..TestLaneConfig::default()
    };
    project.test.lanes.insert("doc".into(), doc_lane);
    let run = |args: &[&str]| {
        let req = request_of(args).expect("req");
        requested_lane_for_workspace(&project.test, root, "doc", &req, test_targets_for_platform)
    };

    let full = run(&["--lane=doc"]).expect("full").features;
    assert_eq!(full, ["base-feature", "pkg-a/dsp", "pkg-b/queue"]);
    let s = run(&["--lane=doc", "-p", "pkg-a"]).expect("scoped");
    assert_eq!(s.features, ["pkg-a/dsp"]);
    let excluded = run(&["--lane=doc", "--exclude", "pkg-b"]).expect("excluded");
    assert_eq!(excluded.features, ["pkg-a/dsp"]);

    write_pkg("pkg-a", "", "missing");
    let e = format!(
        "{:#}",
        run(&["--lane=doc", "-p", "pkg-a"]).expect_err("feat")
    );
    assert!(e.contains("unknown feature `missing`"), "{e}");
    let u = format!(
        "{:#}",
        run(&["--lane=doc", "-p", "no-such-pkg"]).expect_err("pkg")
    );
    assert!(u.contains("no-such-pkg"), "{u}");
}

#[test]
fn doc_lane_rejects_a_built_binary_with_a_broken_readme_invocation() {
    let temp = TempDir::new().expect("README workspace");
    let root = temp.path();
    fs::create_dir(root.join("src")).expect("source directory");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='readme-cli'\nversion='0.1.0'\nedition='2024'\n[workspace]\n",
    )
    .expect("manifest");
    fs::write(root.join("src/lib.rs"), "").expect("library");
    fs::write(
        root.join("src/main.rs"),
        "fn main() { std::process::exit(23); }\n",
    )
    .expect("binary rejects the documented invocation");
    fs::write(
        root.join("README.md"),
        "```sh,doctest\ncargo run --quiet --offline --bin readme-cli -- broken\n```\n",
    )
    .expect("documented invocation");
    let project = readme_project(root);
    let request = request_of(&["--lane=doc", "--flash=off"]).expect("doc request");
    let error = command::run_lane(
        &project.test,
        root,
        "doc",
        &request,
        test_targets_for_platform,
    )
    .expect_err("a failed README invocation must fail the doc lane");
    assert!(format!("{error:#}").contains("README.md"), "{error:#}");
    assert_eq!(
        error
            .downcast_ref::<ChildFailure>()
            .expect("native child failure")
            .exit_code(),
        23
    );
}

#[test]
fn doc_lane_executes_binary_only_examples_in_the_selected_packages() {
    let temp = TempDir::new().expect("binary workspace");
    let root = temp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['good','other']\nresolver='3'\n",
    )
    .expect("workspace");
    for (name, readme, main, invocation) in [
        (
            "good",
            "GUIDE.md",
            "fn main() { assert_eq!(std::env::args().nth(1).as_deref(), Some(\"verify\")); std::fs::write(\"executed\", b\"verified\").unwrap(); }",
            "cargo run --quiet --offline -p good -- verify",
        ),
        (
            "other",
            "README.md",
            "fn main() { std::process::exit(29); }",
            "cargo run --quiet --offline -p other | cat",
        ),
    ] {
        let package = root.join(name);
        fs::create_dir_all(package.join("src")).expect("package directory");
        fs::write(
            package.join("Cargo.toml"),
            format!(
                "[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\nreadme='{readme}'\n"
            ),
        )
        .expect("package manifest");
        fs::write(package.join("src/main.rs"), main).expect("binary source");
        fs::write(
            package.join(readme),
            format!("```sh,doctest\n{invocation}\n```\n"),
        )
        .expect("canonical README invocation");
    }
    let project = readme_project(root);
    let run = |package: &str| {
        let request = request_of(&["--lane=doc", "-p", package]).expect("package request");
        command::run_lane(
            &project.test,
            root,
            "doc",
            &request,
            test_targets_for_platform,
        )
    };
    run("good").expect("a binary-only package runs without a library target");
    assert_eq!(
        fs::read(root.join("executed")).expect("README command ran"),
        b"verified"
    );
    let error = run("other").expect_err("selecting the failing package must fail");
    assert_eq!(
        error
            .downcast_ref::<ChildFailure>()
            .expect("native child failure")
            .exit_code(),
        29
    );
    fs::write(
        root.join("good/GUIDE.md"),
        "```sh\ncargo run -p good\n```\n",
    )
    .expect("remove executable binding");
    let error = run("good").expect_err("an unchecked binary README cannot pass an empty doc run");
    assert!(error.to_string().contains("GUIDE.md"), "{error:#}");
}

fn readme_project(root: &Path) -> ProjectConfig {
    let mut project = synthetic_project();
    project.test.features.clear();
    project.test.lanes.insert(
        "doc".to_owned(),
        TestLaneConfig {
            default_flash: Some(false),
            cargo: TestCargoOptions {
                workspace: true,
                ..TestCargoOptions::default()
            },
            runner: TestRunner::Cargo(TestCargoRunner {
                doc: true,
                ..TestCargoRunner::default()
            }),
            env: BTreeMap::from([(
                "CARGO_TARGET_DIR".to_owned(),
                root.join("target").to_string_lossy().into_owned(),
            )]),
            ..TestLaneConfig::default()
        },
    );
    project
}

#[test]
fn doc_lane_excludes_the_same_packages_from_rustdoc_and_native_examples() {
    let temp = TempDir::new().expect("documentation workspace");
    let root = temp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['kept','excluded']\nresolver='3'\n",
    )
    .expect("workspace");
    for name in ["kept", "excluded"] {
        let package = root.join(name);
        fs::create_dir_all(package.join("src")).expect("package directory");
        fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n"),
        )
        .expect("manifest");
        fs::write(
            package.join("src/main.rs"),
            format!("fn main() {{ std::fs::write(\"executed-{name}\", b\"checked\").unwrap(); }}"),
        )
        .expect("binary");
        fs::write(
            package.join("src/lib.rs"),
            format!(
                "//! ```rust\n//! std::fs::write({:?}, b\"checked\").unwrap();\n//! ```\n",
                root.join(format!("rustdoc-{name}"))
            ),
        )
        .expect("library");
        fs::write(
            package.join("README.md"),
            format!("```sh,doctest\ncargo run --quiet --offline -p {name}\n```\n"),
        )
        .expect("README");
    }
    let project = readme_project(root);
    for selection in [
        vec!["--exclude", "excluded"],
        vec!["--exclude=excluded"],
        vec!["--workspace", "--exclude", "excluded"],
        vec!["-pkept"],
        vec!["--package=kept"],
    ] {
        let mut args = vec!["--lane=doc"];
        args.extend(selection);
        let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let (resolved, passthrough) =
            resolve_lane_for_workspace(&project, root, &owned_args, test_targets_for_platform)
                .expect("resolved documentation selection");
        assert!(
            passthrough.is_empty(),
            "doc arguments were not consumed: {passthrough:?}"
        );
        let rendered = args_of(
            &resolved
                .command(NextestAction::Run, &passthrough)
                .expect("render rustdoc command"),
        );
        if args.iter().any(|arg| arg.starts_with("--exclude")) {
            assert!(resolved.cargo.workspace);
            assert_eq!(resolved.cargo.exclude, ["excluded"]);
            assert_eq!(
                rendered,
                ["test", "--doc", "--workspace", "--exclude", "excluded"]
            );
        } else {
            assert!(!resolved.cargo.workspace);
            assert_eq!(resolved.cargo.packages, ["kept"]);
            assert!(resolved.cargo.exclude.is_empty());
            assert_eq!(rendered, ["test", "--doc", "-p", "kept"]);
        }
        let request = request_of(&args).expect("doc request");
        command::run_lane(
            &project.test,
            root,
            "doc",
            &request,
            test_targets_for_platform,
        )
        .expect("only the selected package's documentation runs");
        assert_eq!(
            fs::read(root.join("executed-kept")).expect("kept example ran"),
            b"checked"
        );
        assert_eq!(
            fs::read(root.join("rustdoc-kept")).expect("kept rustdoc ran"),
            b"checked"
        );
        assert!(
            !root.join("executed-excluded").exists(),
            "excluded README ran"
        );
        assert!(
            !root.join("rustdoc-excluded").exists(),
            "excluded rustdoc ran"
        );
        fs::remove_file(root.join("executed-kept")).expect("reset marker");
        fs::remove_file(root.join("rustdoc-kept")).expect("reset rustdoc marker");
    }
}

#[test]
fn doc_lane_rejects_unsupported_arguments_before_binary_examples() {
    let temp = TempDir::new().expect("binary workspace");
    let root = temp.path();
    fs::create_dir(root.join("src")).expect("source directory");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='readme-cli'\nversion='0.1.0'\nedition='2024'\n[workspace]\n",
    )
    .expect("manifest");
    fs::write(
        root.join("src/main.rs"),
        "fn main() { std::fs::write(\"executed\", b\"checked\").unwrap(); }",
    )
    .expect("binary");
    fs::write(
        root.join("README.md"),
        "```sh,doctest\ncargo run --quiet --offline --bin readme-cli\n```\n",
    )
    .expect("README");
    let mut project = readme_project(root);
    let lane = &mut project.test.lanes.get_mut("doc").expect("doc lane").cargo;
    lane.workspace = false;
    lane.packages = vec!["readme-cli".to_owned()];
    let run = |arguments: &[&str]| {
        let mut args = vec!["--lane=doc"];
        args.extend_from_slice(arguments);
        let request = request_of(&args).expect("doc request");
        command::run_lane(
            &project.test,
            root,
            "doc",
            &request,
            test_targets_for_platform,
        )
    };
    run(&[]).expect("the native example is runnable");
    fs::remove_file(root.join("executed")).expect("reset marker");
    for args in [
        vec!["--not-a-cargo-test-option"],
        vec!["--no-run"],
        vec!["--help"],
        vec!["--package"],
        vec!["--package="],
        vec!["--exclude"],
        vec!["--exclude="],
        vec!["--profile="],
        vec!["--exclude", "readme-cli"],
        vec!["--workspace", "-p", "readme-cli"],
        vec!["--narrow=package(=readme-cli)"],
        vec!["--", "--list"],
    ] {
        run(&args).expect_err("unsupported arguments must fail before native execution");
        assert!(!root.join("executed").exists(), "README ran with {args:?}");
    }
}

#[test]
fn doc_lane_does_not_execute_indented_literal_fences() {
    let temp = TempDir::new().expect("literal workspace");
    let root = temp.path();
    fs::create_dir(root.join("src")).expect("source directory");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='readme-cli'\nversion='0.1.0'\nedition='2024'\n[workspace]\n",
    )
    .expect("manifest");
    fs::write(
        root.join("src/main.rs"),
        "fn main() { std::fs::write(\"executed\", b\"checked\").unwrap(); }",
    )
    .expect("binary");
    fs::write(root.join("README.md"), "```sh,doctest\ncargo run --quiet --offline --bin readme-cli\n```\n\n    ```sh,doctest\n    printf literal > indented\n    ```\n\n\t```bash,doctest\n\tprintf literal > tabbed\n\t```\n")
        .expect("README");
    let project = readme_project(root);
    let request = request_of(&["--lane=doc"]).expect("doc request");
    command::run_lane(
        &project.test,
        root,
        "doc",
        &request,
        test_targets_for_platform,
    )
    .expect("the real fence runs");
    assert_eq!(
        fs::read(root.join("executed")).expect("real fence ran"),
        b"checked"
    );
    assert!(
        !root.join("indented").exists(),
        "indented literal fence ran"
    );
    assert!(
        !root.join("tabbed").exists(),
        "tab-indented literal fence ran"
    );
}
