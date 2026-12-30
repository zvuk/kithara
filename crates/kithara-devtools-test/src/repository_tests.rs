use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use cargo_metadata::{Metadata, MetadataCommand};
use kithara_devtools_context::common::project::{ProjectConfig, TestCargoOptions, TestRunner};
use kithara_test_args::discovery::test_targets_for_platform;
use tempfile::TempDir;

use super::{
    NextestAction, command::requested_lane_for_workspace, request::TestRequest, resolve,
    selection::requested,
};

pub(crate) fn root() -> PathBuf {
    crate::testing::package().join("../..")
}

#[test]
fn repository_readers_follow_the_running_checkout() {
    let checkout = tempfile::tempdir().expect("relocated checkout");
    let package = checkout.path().join("crates/kithara-devtools");
    fs::create_dir_all(&package).expect("relocated package");
    fs::create_dir(checkout.path().join(".config")).expect("relocated configuration");
    fs::write(
        checkout.path().join(".config/xtask.toml"),
        "[project]\nname = 'relocated'\n",
    )
    .expect("relocated project policy");
    let output = Command::new(std::env::current_exe().expect("current test binary"))
        .args(kithara_devtools_context::common::child_test_args(
            module_path!(),
            "read_relocated_project",
        ))
        .env("CARGO_MANIFEST_DIR", package)
        .output()
        .expect("run configuration reader in relocated package");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("running 1 test"),
        "configuration reader did not execute: {stdout} {stderr}"
    );
    assert!(
        output.status.success(),
        "configuration reader used another checkout: {stdout} {stderr}"
    );
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-test) & test(=repository_tests::repository_readers_follow_the_running_checkout)'"]
fn read_relocated_project() {
    let config = ProjectConfig::load(&root()).expect("executing checkout configuration");
    assert_eq!(config.project.name, "relocated");
}

pub(crate) fn this_workspace() -> Metadata {
    MetadataCommand::new()
        .manifest_path(root().join("Cargo.toml"))
        .no_deps()
        .exec()
        .expect("cargo metadata for this workspace")
}

#[test]
fn integration_regressions_keep_flash_with_native_io_backstop() {
    let project = ProjectConfig::load(&root()).unwrap();
    let lane = resolve(
        &project.test,
        &requested(&project.test, "integration-regressions", None).unwrap(),
    )
    .unwrap();
    assert!(lane.features.iter().any(|feature| feature == "flash"));
    assert_eq!(
        lane.env.get("NEXTEST_PROFILE").map(String::as_str),
        Some("fast")
    );
    assert_eq!(lane.cargo.tests, ["suite_integration_regressions"]);
}

#[test]
fn fixture_lane_uses_real_clock_backstop_without_disabling_flash() {
    let project = ProjectConfig::load(&root()).unwrap();
    for flash in [None, Some(true), Some(false)] {
        let lane = resolve(
            &project.test,
            &crate::toggled(&project.test, "fixtures", flash, None, None).unwrap(),
        )
        .unwrap();
        assert_eq!(
            lane.env.get("NEXTEST_PROFILE").map(String::as_str),
            Some("fast")
        );
        assert_eq!(
            lane.features.iter().any(|feature| feature == "flash"),
            flash.unwrap_or(true)
        );
        assert!(lane.features.iter().any(|feature| feature == "harness"));
        assert_eq!(
            lane.cargo.packages,
            ["kithara-integration-tests", "kithara-harness-tests"]
        );
        assert_eq!(lane.cargo.tests, ["suite_harness"]);
    }
    let workspace = resolve(
        &project.test,
        &requested(&project.test, "workspace", None).unwrap(),
    )
    .unwrap();
    assert_eq!(
        workspace.env.get("NEXTEST_PROFILE").map(String::as_str),
        Some("flash")
    );
}

#[test]
fn nextest_process_deadlines_follow_the_resolved_mode() {
    let shipped: toml::Value =
        toml::from_str(&fs::read_to_string(root().join(".config/nextest.toml")).unwrap()).unwrap();
    for (profile, period, count) in [
        ("flash", "1s", 1),
        ("fast", "120s", 1),
        ("stress", "60s", 11),
    ] {
        let timeout = &shipped["profile"][profile]["slow-timeout"];
        assert_eq!(timeout["period"].as_str(), Some(period));
        assert_eq!(timeout["terminate-after"].as_integer(), Some(count));
    }
    let temp = deadline_fixture();
    for (flash, profile, explicit) in [
        (false, "fast", None),
        (true, "flash", None),
        (true, "stress", Some("stress")),
    ] {
        let output = deadline_command(
            temp.path(),
            flash,
            explicit,
            &root().join(".config/nextest.toml"),
            "test(=exceeds_flash_deadline)",
        )
        .env("EXPECTED_PROFILE", profile)
        .output()
        .expect("execute real Nextest deadline");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.success(),
            profile != "flash",
            "{profile}: {stderr}"
        );
        assert_eq!(
            stderr.contains("TIMEOUT"),
            profile == "flash",
            "{profile}: {stderr}"
        );
    }
}

#[test]
fn radio_endurance_deadlines_keep_ci_short_and_bound_manual_runs() {
    let shipped: toml::Value =
        toml::from_str(&fs::read_to_string(root().join(".config/nextest.toml")).unwrap()).unwrap();
    let filter = "package(=kithara-ffi) and test(live_radio_endurance)";
    for (profile, period, count) in [
        ("default", "60s", 1),
        ("flash", "60s", 1),
        ("radio-soak", "30s", 63),
    ] {
        let rule = shipped["profile"][profile]["overrides"]
            .as_array()
            .and_then(|rules| {
                rules
                    .iter()
                    .find(|rule| rule["filter"].as_str() == Some(filter))
            })
            .unwrap_or_else(|| panic!("{profile} must bound the radio matrix"));
        let timeout = &rule["slow-timeout"];
        assert_eq!(timeout["period"].as_str(), Some(period), "{profile}");
        assert_eq!(
            timeout["terminate-after"].as_integer(),
            Some(count),
            "{profile}"
        );
    }
    assert_eq!(
        shipped["profile"]["radio-soak"]["retries"].as_integer(),
        Some(0)
    );
}

#[test]
fn shipped_flash_deadline_exceptions_are_explicit() {
    let shipped: toml::Value =
        toml::from_str(&fs::read_to_string(root().join(".config/nextest.toml")).unwrap()).unwrap();
    let profiles = &shipped["profile"];
    let flash = profiles["flash"]["overrides"].as_array().unwrap();
    for inherited in profiles["default"]["overrides"].as_array().unwrap() {
        if inherited.get("slow-timeout").is_some() {
            assert!(
                flash.iter().any(|rule| {
                    rule.get("filter") == inherited.get("filter")
                        && rule.get("slow-timeout").is_some()
                }),
                "Flash must explicitly account for inherited deadline: {inherited}"
            );
        }
    }
    let queue_filter =
        "binary_id(=kithara-sync-tests::sync) and test(/^sync_product_matrix::queue::/)";
    let queue = flash
        .iter()
        .find(|rule| rule["filter"].as_str() == Some(queue_filter))
        .unwrap();
    assert_eq!(queue["slow-timeout"]["period"].as_str(), Some("30s"));
    assert_eq!(
        queue["slow-timeout"]["terminate-after"].as_integer(),
        Some(1)
    );
    let fixture = deadline_fixture();
    let inherited_path = fixture.path().join("inherited.toml");
    let mut inherited = shipped.clone();
    // Removing only the explicit exception recreates the inherited deadline gap.
    inherited["profile"]["flash"]["overrides"]
        .as_array_mut()
        .unwrap()
        .retain(|rule| rule["filter"].as_str() != Some(queue_filter));
    fs::write(&inherited_path, toml::to_string(&inherited).unwrap()).unwrap();
    for config in [root().join(".config/nextest.toml"), inherited_path] {
        let output = deadline_command(
            fixture.path(),
            true,
            None,
            &config,
            "test(=sync_product_matrix::queue::shipped_queue_deadline)",
        )
        .env("EXPECTED_PROFILE", "flash")
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "{}: {}",
            config.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn windows_real_clock_terminal_cases_keep_their_heavy_deadline() {
    let shipped: toml::Value =
        toml::from_str(&fs::read_to_string(root().join(".config/nextest.toml")).unwrap()).unwrap();
    let rules = shipped["profile"]["flash"]["overrides"].as_array().unwrap();
    let index = rules
        .iter()
        .position(|rule| {
            rule["filter"].as_str()
                == Some("binary_id(=kithara-queue-tests::queue) and test(/^terminal_cause::finite_streams_publish_their_terminal_cause_/)")
        })
        .expect("real-clock terminal cases need an explicit deadline");
    let rule = &rules[index];
    assert_eq!(rule["platform"].as_str(), Some("cfg(windows)"));
    assert_eq!(rule["slow-timeout"]["period"].as_str(), Some("90s"));
    assert_eq!(
        rule["slow-timeout"]["terminate-after"].as_integer(),
        Some(1)
    );
    let blanket = rules
        .iter()
        .position(|rule| {
            rule.get("platform").and_then(toml::Value::as_str) == Some("cfg(windows)")
                && rule["filter"].as_str() == Some("all()")
        })
        .expect("Windows process-start allowance remains bounded");
    assert!(index < blanket, "the explicit deadline must match first");
}

/// The coverage lane runs the whole suite through llvm-cov instrumentation, so
/// the queue matrix outgrows the deadline the uninstrumented lanes keep.
#[test]
fn the_instrumented_coverage_lane_keeps_its_own_queue_deadline() {
    let shipped: toml::Value =
        toml::from_str(&fs::read_to_string(root().join(".config/nextest.toml")).unwrap()).unwrap();
    let queue_filter =
        "binary_id(=kithara-sync-tests::sync) and test(/^sync_product_matrix::queue::/)";
    let rule = shipped["profile"]
        .get("coverage")
        .and_then(|coverage| coverage.get("overrides"))
        .and_then(toml::Value::as_array)
        .and_then(|rules| {
            rules
                .iter()
                .find(|rule| rule["filter"].as_str() == Some(queue_filter))
        })
        .unwrap_or_else(|| panic!("the instrumented lane must bound the queue matrix"));
    assert_eq!(rule["slow-timeout"]["period"].as_str(), Some("120s"));
    assert_eq!(
        rule["slow-timeout"]["terminate-after"].as_integer(),
        Some(1)
    );
    for profile in ["default", "ci", "flash", "fast", "stress"] {
        let uninstrumented = shipped["profile"][profile]["overrides"]
            .as_array()
            .and_then(|rules| {
                rules
                    .iter()
                    .find(|rule| rule["filter"].as_str() == Some(queue_filter))
            })
            .unwrap_or_else(|| panic!("{profile} must bound the queue matrix"));
        assert_eq!(
            uninstrumented["slow-timeout"]["period"].as_str(),
            Some("30s"),
            "{profile}"
        );
    }
    // `cargo llvm-cov nextest` owns `--profile` as its Cargo profile, so the
    // recipe selects the nextest profile through the environment.
    let recipe = fs::read_to_string(root().join(".config/just/test.just")).unwrap();
    let selected = recipe
        .lines()
        .filter(|line| {
            line.contains("NEXTEST_PROFILE=coverage") && line.contains("cargo llvm-cov nextest")
        })
        .count();
    assert_eq!(
        selected, 3,
        "every instrumented nextest run must select the coverage profile"
    );
}

/// The Draft admission qualification starts real Cargo and Nextest processes.
/// On the instrumented lane they outgrow the backstop the other lanes keep.
#[test]
fn the_instrumented_coverage_lane_bounds_the_draft_admission_case() {
    let shipped: toml::Value =
        toml::from_str(&fs::read_to_string(root().join(".config/nextest.toml")).unwrap()).unwrap();
    let admission_filter = "package(=kithara-devtools-test) and test(=package_build_workspace_tests::an_admitted_lane_compares_only_its_draft_selection)";
    let rule = shipped["profile"]
        .get("coverage")
        .and_then(|coverage| coverage.get("overrides"))
        .and_then(toml::Value::as_array)
        .and_then(|rules| {
            rules
                .iter()
                .find(|rule| rule["filter"].as_str() == Some(admission_filter))
        })
        .unwrap_or_else(|| panic!("the instrumented lane must bound the Draft admission case"));
    assert_eq!(rule["slow-timeout"]["period"].as_str(), Some("300s"));
    assert_eq!(
        rule["slow-timeout"]["terminate-after"].as_integer(),
        Some(1)
    );
    for profile in ["default", "ci", "fast"] {
        let relaxed = shipped["profile"][profile]["overrides"]
            .as_array()
            .and_then(|rules| {
                rules
                    .iter()
                    .find(|rule| rule["filter"].as_str() == Some(admission_filter))
            });
        assert!(relaxed.is_none(), "{profile} keeps the 120 s backstop");
    }
}

fn deadline_fixture() -> TempDir {
    let temp = TempDir::new().expect("isolated timeout fixture");
    fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = 'kithara-sync-tests'\nversion = '0.1.0'\nedition = '2024'\n\
         [workspace]\n[[test]]\nname = 'sync'\npath = 'deadline.rs'\n",
    )
    .expect("timeout fixture manifest");
    fs::write(
        temp.path().join("deadline.rs"),
        r#"
        fn wait_past_flash_deadline() {
            assert_eq!(
                std::env::var("NEXTEST_PROFILE").unwrap(),
                std::env::var("EXPECTED_PROFILE").unwrap(),
            );
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        #[test]
        fn exceeds_flash_deadline() { wait_past_flash_deadline(); }
        mod sync_product_matrix {
            mod queue {
                #[test]
                fn shipped_queue_deadline() { super::super::wait_past_flash_deadline(); }
            }
        }
        "#,
    )
    .expect("identical timeout fixture body");
    let output = Command::new("cargo-nextest")
        .args([
            "nextest",
            "list",
            "--profile=default",
            "--user-config-file=none",
            "--offline",
            "--list-type=binaries-only",
            "--message-format=json",
        ])
        .current_dir(temp.path())
        .env("CARGO_TARGET_DIR", temp.path().join("build"))
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .output()
        .expect("compile deadline fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata = this_workspace();
    let sync = metadata
        .workspace_packages()
        .into_iter()
        .find(|package| package.name.as_str() == "kithara-sync-tests")
        .expect("shipped queue package");
    let mut binaries: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    // Use the real package identity so shipped selectors remain unchanged.
    binaries["rust-binaries"]["kithara-sync-tests::sync"]["package-id"] =
        serde_json::Value::String(sync.id.to_string());
    fs::write(
        temp.path().join("binaries.json"),
        serde_json::to_vec(&binaries).unwrap(),
    )
    .unwrap();
    fs::write(
        temp.path().join("workspace.json"),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    let store = toml::Value::String(temp.path().join("nextest-store").display().to_string());
    fs::write(
        temp.path().join("store.toml"),
        format!("[store]\ndir = {store}\n"),
    )
    .unwrap();
    temp
}

fn deadline_command(
    fixture: &Path,
    flash: bool,
    explicit: Option<&str>,
    config: &Path,
    filter: &str,
) -> Command {
    let mut project = crate::tests::synthetic_project();
    project.test.features.clear();
    project.test.flash.items.clear();
    let mut lane = resolve(
        &project.test,
        &crate::toggled(&project.test, "workspace", Some(flash), None, None).unwrap(),
    )
    .expect("resolved fixture mode");
    lane.cargo = TestCargoOptions::default();
    let mut caller = ["--user-config-file=none", "--color=never", "--retries=0"]
        .map(str::to_owned)
        .to_vec();
    caller.extend([
        format!(
            "--cargo-metadata={}",
            fixture.join("workspace.json").display()
        ),
        format!(
            "--binaries-metadata={}",
            fixture.join("binaries.json").display()
        ),
        format!("--config-file={}", config.display()),
        format!(
            "--tool-config-file=deadline-fixture:{}",
            fixture.join("store.toml").display()
        ),
        format!("--filterset={filter}"),
    ]);
    if let Some(profile) = explicit {
        caller.push(format!("--profile={profile}"));
    }
    let mut command = lane
        .command(NextestAction::Run, &caller)
        .expect("resolved Nextest command");
    command.current_dir(root());
    command
}

#[test]
fn engine_trace_consumers_do_not_build_devtools_commands() {
    let output = Command::new("cargo")
        .current_dir(root())
        .env("CARGO_TERM_COLOR", "always")
        .args([
            "tree",
            "--color",
            "never",
            "--locked",
            "--offline",
            "-p",
            "kithara-integration-tests",
            "-p",
            "kithara-queue-tests",
            "--features",
            "kithara-integration-tests/all",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .output()
        .expect("resolve engine dependency features");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).expect("Cargo dependency tree is UTF-8");
    let packages = tree
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect::<BTreeSet<_>>();

    assert!(
        !packages
            .iter()
            .any(|pkg| pkg.starts_with("kithara-devtools")
                && *pkg != "kithara-devtools-trace-format"),
        "engine trace consumers must not compile devtools command crates"
    );
    assert!(packages.contains("kithara-devtools-trace-format"));
}

/// The members a lane's cargo options select.
pub(crate) fn selected_by<'a>(
    cargo: &TestCargoOptions,
    metadata: &'a Metadata,
) -> BTreeSet<&'a str> {
    metadata
        .workspace_packages()
        .into_iter()
        .map(|package| package.name.as_str())
        .filter(|name| {
            if cargo.workspace {
                !cargo.exclude.iter().any(|excluded| excluded == name)
            } else {
                cargo.packages.iter().any(|package| package == name)
            }
        })
        .collect()
}

/// `selected` and every member it reaches through path dependencies, which
/// is what cargo builds for the selection.
fn build_closure<'a>(selected: &BTreeSet<&'a str>, metadata: &'a Metadata) -> BTreeSet<&'a str> {
    let members = metadata
        .workspace_packages()
        .into_iter()
        .map(|package| (package.name.as_str(), package))
        .collect::<BTreeMap<_, _>>();
    let mut built = selected.clone();
    let mut pending = selected.iter().copied().collect::<Vec<_>>();
    while let Some(name) = pending.pop() {
        for dependency in &members[name].dependencies {
            if dependency.path.is_some()
                && let Some((member, _)) = members.get_key_value(dependency.name.as_str())
                && built.insert(member)
            {
                pending.push(member);
            }
        }
    }
    built
}

/// Every feature a lane resolves to, by default or with each toggle on, must
/// be declared by its build. A member the lane builds declares `pkg/feature`.
/// A selected member declares a bare feature, because cargo applies bare
/// features to selected packages only.
#[test]
fn every_feature_a_lane_resolves_to_is_declared_by_its_build() {
    let metadata = this_workspace();
    let project = ProjectConfig::load(&root()).expect("load repository config");
    let test = &project.test;
    let declared = metadata
        .workspace_packages()
        .into_iter()
        .map(|package| (package.name.as_str(), &package.features))
        .collect::<BTreeMap<_, _>>();
    let toggled = TestRequest::parse(&[
        "--flash=on".to_owned(),
        "--no-block=on".to_owned(),
        "--load=on".to_owned(),
    ])
    .expect("parse request");
    let declares = |member: &str, name: &str| {
        declared
            .get(member)
            .is_some_and(|features| features.contains_key(name))
    };
    let mut failures = BTreeSet::new();
    for (lane_name, lane) in &test.lanes {
        let selected = selected_by(&lane.cargo, &metadata);
        let built = build_closure(&selected, &metadata);
        for request in [None, Some(&toggled)] {
            let choice = requested(test, lane_name, request).expect("lane");
            for feature in resolve(test, &choice).expect("resolve").features {
                let holds = match feature.split_once('/') {
                    Some((package, name)) => built.contains(package) && declares(package, name),
                    None => selected.iter().any(|member| declares(member, &feature)),
                };
                if !holds {
                    failures.insert(format!(
                        "lane `{lane_name}` resolves to `{feature}`, which its build does not declare"
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{}",
        failures.into_iter().collect::<Vec<_>>().join("\n")
    );
}

/// A recorded `cargo test` call's options grouped flag by flag, `-p` spelled
/// as `--package`, in a fixed order.
fn flag_groups<S: AsRef<str>>(args: &[S]) -> Vec<(String, Option<String>)> {
    const VALUED: [&str; 6] = [
        "-p",
        "--package",
        "--exclude",
        "--test",
        "--features",
        "--profile",
    ];
    let mut groups = Vec::new();
    let mut iter = args.iter().map(AsRef::as_ref);
    while let Some(flag) = iter.next() {
        let value = VALUED
            .contains(&flag)
            .then(|| iter.next().map(str::to_owned))
            .flatten();
        let flag = if flag == "-p" { "--package" } else { flag };
        groups.push((flag.to_owned(), value));
    }
    groups.sort();
    groups
}

#[cfg(unix)]
mod native {
    use super::*;

    /// Contract 15: the pinned nextest asks `cargo test` for the exact cargo
    /// arguments a lane derives. Those typed options define the build every
    /// runner gets and the build the planner reads.
    ///
    /// Each nextest lane lists through the pinned nextest with `CARGO` pointed at
    /// a script that captures the first lane's real metadata and records its
    /// calls. Every other lane must request the same graph to reuse that input.
    #[test]
    fn the_pinned_nextest_builds_exactly_the_cargo_arguments_a_lane_derives() {
        use std::os::unix::fs::PermissionsExt;

        let root = root();
        let pins: toml::Table = toml::from_str(
            &fs::read_to_string(root.join(".config/ci-pins.toml")).expect("pins are readable"),
        )
        .expect("pins are TOML");
        let pin = pins["cargo_tools"]["cargo-nextest"]
            .as_str()
            .expect("nextest is pinned");
        let version = Command::new("cargo-nextest")
            .args(["nextest", "--version"])
            .output()
            .expect("cargo-nextest is on PATH");
        assert!(
            String::from_utf8_lossy(&version.stdout).contains(pin),
            "the contract is the pinned nextest's: install it with \
             `cargo install cargo-nextest --version {pin} --locked`"
        );
        let temp = TempDir::new().expect("temp dir");
        let real_cargo = MetadataCommand::new()
            .cargo_command()
            .get_program()
            .to_os_string();
        let graph = temp.path().join("metadata.json");
        let shim = temp.path().join("cargo");
        fs::write(
            &shim,
            "#!/bin/sh\n\
             if [ \"$1\" = metadata ] || [ \"$2\" = metadata ]; then\n\
               printf '%s\\n' \"$@\" > \"$SHIM_METADATA_LOG\"\n\
               if [ \"$SHIM_CAPTURE_METADATA\" = 1 ]; then\n\
                 \"$REAL_CARGO\" \"$@\" > \"$SHIM_METADATA\" || exit \"$?\"\n\
               fi\n\
               exec cat \"$SHIM_METADATA\"\n\
             fi\n\
             printf '%s\\n' \"$@\" > \"$SHIM_LOG\"\n",
        )
        .expect("write the cargo shim");
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755))
            .expect("make the shim runnable");
        let project = ProjectConfig::load(&root).expect("load repository config");
        let test = &project.test;
        let lanes = test
            .lanes
            .iter()
            .filter(|(_, lane)| matches!(lane.runner, TestRunner::Nextest(_)))
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        assert!(!lanes.is_empty(), "the repository configures nextest lanes");

        let mismatch = |lane: &str, capture: bool| {
            let resolved =
                resolve(test, &requested(test, lane, None).expect("lane")).expect("resolve");
            let command = resolved
                .command(NextestAction::List, &[])
                .expect("list command");
            let log = temp.path().join(format!("{lane}.args"));
            let output = Command::new("cargo-nextest")
                .args(command.get_args())
                .envs(
                    command
                        .get_envs()
                        .filter_map(|(key, value)| value.map(|value| (key, value))),
                )
                .env("CARGO", &shim)
                .env("REAL_CARGO", &real_cargo)
                .env("SHIM_METADATA", &graph)
                .env("SHIM_CAPTURE_METADATA", if capture { "1" } else { "0" })
                .env(
                    "SHIM_METADATA_LOG",
                    temp.path().join(format!("{lane}.metadata-args")),
                )
                .env("SHIM_LOG", &log)
                .current_dir(&root)
                .output()
                .expect("run the pinned nextest");
            let Ok(recorded) = fs::read_to_string(&log) else {
                return Some(format!(
                    "{lane}: nextest never called cargo test: {}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            };
            let args = recorded
                .lines()
                .filter(|arg| !arg.starts_with("--color"))
                .collect::<Vec<_>>();
            let build = [
                "test",
                "--no-run",
                "--message-format",
                "json-render-diagnostics",
            ];
            let Some(options) = args.strip_prefix(build.as_slice()) else {
                return Some(format!("{lane}: nextest asked cargo for {args:?}"));
            };
            let derived = resolved.cargo_args("--profile", false);
            (flag_groups(options) != flag_groups(&derived)).then(|| {
                format!(
                    "{lane}: nextest asked cargo test for {options:?}; the lane derives {derived:?}"
                )
            })
        };
        assert_eq!(
            mismatch(lanes[0], true),
            None,
            "the first lane must capture the real metadata and match its build arguments"
        );
        let mismatch = &mismatch;
        let failures = std::thread::scope(|scope| {
            let workers = lanes[1..]
                .chunks(lanes.len().div_ceil(4))
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .copied()
                            .filter_map(|lane| mismatch(lane, false))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().expect("a lane worker finishes"))
                .collect::<Vec<_>>()
        });

        assert!(failures.is_empty(), "{}", failures.join("\n"));
        let metadata_calls = lanes
            .iter()
            .map(|lane| {
                fs::read_to_string(temp.path().join(format!("{lane}.metadata-args")))
                    .expect("every lane called cargo metadata")
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            metadata_calls.len(),
            1,
            "every lane must request the same metadata graph"
        );
        assert!(
            metadata_calls
                .iter()
                .all(|args| args.lines().any(|arg| arg == "--all-features")),
            "the pinned nextest must request the all-feature workspace graph"
        );
    }
}

#[test]
fn the_pinned_nextest_rejects_an_earlier_failed_stress_iteration() {
    let fixture = crate::testing::package().join("tests/fixtures/nextest-stress");
    let temp = TempDir::new().expect("isolated stress fixture");
    for name in ["Cargo.toml", "stress.rs"] {
        fs::copy(fixture.join(name), temp.path().join(name)).expect("copy stress fixture");
    }
    let config = temp.path().join("nextest.toml");
    fs::write(&config, "[profile.default.junit]\npath = \"junit.xml\"\n")
        .expect("write isolated nextest configuration");
    let cargo_home = temp.path().join("cargo-home");
    fs::create_dir_all(cargo_home.join("bin")).expect("isolated Cargo-home tools");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let stale = cargo_home.join("bin/cargo-nextest");
        fs::write(
            &stale,
            "#!/bin/sh\nprintf '%s\\n' 'selected' > \"$CARGO_HOME/stale-selected\"\nprintf '%s\\n' 'stale Cargo-home nextest selected' >&2\nexit 0\n",
        )
        .expect("controlled stale Cargo-home executable");
        fs::set_permissions(stale, fs::Permissions::from_mode(0o755))
            .expect("stale Cargo-home executable permissions");
    }
    let lane = resolve::ResolvedLane {
        env: BTreeMap::from([("CARGO_HOME".to_owned(), cargo_home.display().to_string())]),
        backend: "fixture".to_owned(),
        lane: "fixture".to_owned(),
        cargo: TestCargoOptions::default(),
        runner: TestRunner::default(),
        features: Vec::new(),
    };
    let caller = [
        "--offline",
        "--profile",
        "default",
        "--stress-count",
        "2",
        "--no-fail-fast",
        "--retries",
        "0",
        "--color",
        "never",
        "--user-config-file",
        "none",
        "--config-file",
    ]
    .map(str::to_owned);
    let outcome = lane
        .command(NextestAction::Run, &caller)
        .expect("canonical nextest lane command")
        .arg(&config)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("CARGO_TARGET_DIR", temp.path().join("build"))
        .current_dir(temp.path())
        .output()
        .expect("run the pinned nextest stress fixture");
    #[cfg(unix)]
    assert!(
        !cargo_home.join("stale-selected").exists(),
        "the canonical lane must bypass stale Cargo-home tools; nested exit {:?}, marker {:?}: {}",
        outcome.status.code(),
        fs::read_to_string(cargo_home.join("stale-selected")).ok(),
        String::from_utf8_lossy(&outcome.stderr)
    );
    let xml = fs::read_to_string(temp.path().join("target/nextest/default/junit.xml"))
        .expect("nextest retained both stress iterations");
    let cases = kithara_devtools_context::junit::parse_junit(&xml)
        .expect("parse actual nextest stress results");
    assert!(cases.iter().all(|case| {
        case.name == "an_earlier_iteration_fails" && case.suite == "nextest-stress-contract::stress"
    }));
    let mut iterations = cases
        .iter()
        .map(|case| (case.iteration, case.failed, case.flaky))
        .collect::<Vec<_>>();
    iterations.sort();
    assert_eq!(
        iterations,
        [(Some(0), true, false), (Some(1), false, false)],
        "the first iteration must fail and the last must pass without retries: {xml}"
    );
    assert_eq!(
        outcome.status.code(),
        Some(100),
        "an earlier stress failure must fail the command: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
}

#[test]
fn apple_platform_and_narrow_net_units_narrow_their_builds() {
    let root = root();
    let project = ProjectConfig::load(&root).expect("load repository config");

    let apple_request = TestRequest::parse(
        &[
            "--lane=apple",
            "--platform=apple",
            "--flash=on",
            "--no-block=on",
            "--profile",
            "ci",
        ]
        .map(str::to_owned),
    )
    .expect("parse apple request");
    let apple = requested_lane_for_workspace(
        &project.test,
        &root,
        "apple",
        &apple_request,
        test_targets_for_platform,
    )
    .expect("narrow apple lane");

    assert!(
        apple
            .features
            .iter()
            .any(|feature| feature == "kithara-ffi/apple"),
        "Apple review must compile the native FFI radio regression tests"
    );
    assert!(!apple.cargo.workspace);
    assert!(apple.cargo.lib);
    for excluded in [
        "kithara-app-document",
        "kithara-app-library",
        "kithara-effects-tests",
        "kithara-hls-keys-tests",
        "kithara-queue-network-tests",
        "kithara-queue-zvuk-tests",
        "kithara-ui",
        "kithara-workspace-hack",
    ] {
        assert!(
            !apple.cargo.packages.iter().any(|pkg| pkg == excluded),
            "apple --platform=apple must drop {excluded}: {:?}",
            apple.cargo.packages
        );
    }
    for required in [
        "kithara-app",
        "kithara-apple",
        "kithara-decode",
        "kithara-dsp",
        "kithara-ffi",
        "kithara-hls-tests",
        "kithara-net",
        "kithara-platform",
        "kithara-play-tests",
        "kithara-queue-tests",
        "kithara-resampler",
        "kithara-sync-tests",
        "kithara-test-utils",
        "xtask",
    ] {
        assert!(
            apple.cargo.packages.iter().any(|pkg| pkg == required),
            "apple --platform=apple must include {required}: {:?}",
            apple.cargo.packages
        );
    }
    assert_eq!(apple.cargo.bins, ["xtask"]);
    for dropped_target in ["audio_heavy", "hls_heavy", "network", "network_manual"] {
        assert!(
            !apple.cargo.tests.iter().any(|test| test == dropped_target),
            "apple --platform=apple must drop target {dropped_target}: {:?}",
            apple.cargo.tests
        );
    }

    let ios_request = TestRequest::parse(
        &[
            "--lane=apple",
            "--platform=ios",
            "--net-backend=apple",
            "--profile",
            "ios",
        ]
        .map(str::to_owned),
    )
    .expect("parse ios request");
    let ios = requested_lane_for_workspace(
        &project.test,
        &root,
        "apple",
        &ios_request,
        test_targets_for_platform,
    )
    .expect("narrow ios lane");
    assert!(!ios.cargo.workspace);
    assert!(
        !ios.cargo.packages.iter().any(|pkg| pkg == "kithara-app"),
        "apple --platform=ios must drop kithara-app: {:?}",
        ios.cargo.packages
    );

    let net_request = TestRequest::parse(
        &[
            "--net-backend=apple",
            "--narrow=package(=kithara-net)",
            "--flash=on",
            "--no-block=on",
            "--profile",
            "ci",
        ]
        .map(str::to_owned),
    )
    .expect("parse net-units request");
    let net = requested_lane_for_workspace(
        &project.test,
        &root,
        "workspace",
        &net_request,
        test_targets_for_platform,
    )
    .expect("narrow net-units lane");

    assert!(!net.cargo.workspace);
    assert_eq!(net.cargo.packages, ["kithara-net"]);
    assert!(!net.cargo.lib && net.cargo.tests.is_empty());
    assert!(
        net.features
            .iter()
            .any(|feat| feat == "kithara-net/client-apple")
            && net.features.iter().any(|feat| feat == "flash")
            && net.features.iter().any(|feat| feat == "no-block")
            && net
                .features
                .iter()
                .any(|feat| feat == "kithara-test-utils/flash")
            && net
                .features
                .iter()
                .any(|feat| feat == "kithara-test-utils/no-block")
            && !net.features.iter().any(|feat| feat == "kithara/apple-net"),
        "{:?}",
        net.features
    );
}
