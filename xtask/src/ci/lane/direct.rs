use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use clap::Args;
use kithara_devtools::{Ctx, io::remove_file_if_exists};
use tracing::{info, warn};

use super::{
    declared,
    report::{Capture, announce},
};
use crate::{
    ci::{
        build_dir::{BuildDir, LaneTarget, Target},
        config::CiPins,
        environment::{CacheTrust, ci_in, job_owner, process_var, scratch_root},
        kache::KacheJob,
        process::Process,
        run::PipelineKind,
    },
    config::{CiLaneConfig, KitharaExt},
    consts,
};

/// Runs one declared lane in an executor-prepared environment.
/// Unlike `ci run`, skips host profile and cache-root setup.
#[derive(Debug, Args)]
pub(crate) struct LaneArgs {
    lane: String,
    // Required: callers pass this; a default hides resolution bugs.
    #[arg(long, value_enum)]
    kind: PipelineKind,
    #[arg(long, env = "KITHARA_NARROW")]
    narrow: Option<String>,
}

fn lookup<'a>(lanes: &'a BTreeMap<String, CiLaneConfig>, name: &str) -> Result<&'a CiLaneConfig> {
    match lanes.get(name) {
        Some(lane) => Ok(lane),
        None => bail!(
            "`{name}` is not a declared CI lane; this repository has {}",
            lanes.keys().cloned().collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Layers target dir, pipeline kind, and cache trust over inherited env.
fn executor_vars(
    target_dir: Option<&Path>,
    kind: PipelineKind,
    trust: CacheTrust,
    pins: &CiPins,
) -> BTreeMap<OsString, OsString> {
    let mut vars = BTreeMap::from([
        (
            OsString::from("KITHARA_NIGHTLY_TOOLCHAIN"),
            OsString::from(&pins.nightly_toolchain),
        ),
        (
            OsString::from("KITHARA_PIPELINE_KIND"),
            OsString::from(kind.name()),
        ),
        (
            OsString::from("KITHARA_CACHE_TRUST"),
            OsString::from(trust.as_str()),
        ),
    ]);
    if let Some(target) = target_dir {
        vars.insert(
            OsString::from("CARGO_TARGET_DIR"),
            target.as_os_str().to_owned(),
        );
    }
    vars
}

pub(crate) fn run(args: &LaneArgs, ctx: &Ctx) -> Result<()> {
    run_in(args, ctx, &process_var)
}

fn run_in(args: &LaneArgs, ctx: &Ctx, var: &dyn Fn(&str) -> Option<OsString>) -> Result<()> {
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    let pins = CiPins::load(&ctx.root.join(&ext.ci.pins))?;
    let trust = CacheTrust::read(var)?;
    if args.lane == "verdict" {
        crate::ci::verdict::clear(&ctx.root, &args.lane)?;
        let mut process = Process::new(&ctx.root, executor_vars(None, args.kind, trust, &pins));
        let fallback_root = ctx.root.join("target");
        return crate::ci::run::journalled(&mut process, &args.lane, |_process| {
            crate::ci::verdict::lane_in(
                &ctx.root,
                &fallback_root,
                args.kind,
                &ext.ci,
                &ctx.config.test,
                var,
            )
        });
    }
    let lane = lookup(&ext.ci.lanes, &args.lane)?;
    let narrow = args.narrow.as_deref();
    let pr_tests =
        var(kithara_devtools::test::PR_TESTS_ENV).and_then(|block| block.into_string().ok());
    if !declared::runs_anything(
        lane,
        args.kind,
        narrow,
        &ctx.root,
        &ctx.config,
        pr_tests.as_deref(),
    )? {
        info!(
            lane = %args.lane,
            "skipped: not required; the lane holds none of the draft scope, nothing to build"
        );
        return Ok(());
    }
    let text = |name: &str| var(name).and_then(|value| value.into_string().ok());
    let wrapped = ci_in(var) || var("RUSTC_WRAPPER").is_some_and(|wrapper| !wrapper.is_empty());
    // Inside CI, the container configures kache's remote; this job owns its daemon.
    let kache = if wrapped && ci_in(var) {
        Some(KacheJob::prepare(
            &scratch_root().join("kache").join(job_owner()?),
            None,
        )?)
    } else {
        None
    };
    let mut target = Target::enter_admitted(
        &ctx.root,
        LaneTarget {
            name: &args.lane,
            window: ext.ci.lane_unit_window(),
        },
        var,
    )?;
    let mut report = None;
    let mut vars = executor_vars(target.cargo_dir(), args.kind, trust, &pins);
    if let Some(kache) = &kache {
        vars.extend(
            kache
                .environment(&ctx.config.tools)
                .map(|(name, value)| (OsString::from(name), value)),
        );
    }
    let mut process = Process::new(&ctx.root, vars).with_toolchain(&pins.stable_toolchain);
    let result = crate::ci::run::journalled(&mut process, &args.lane, |process| {
        let result = (|| {
            let restored = target.claim_after(&ctx.root, || {
                declared::target_snapshot_key(&args.lane, process, lane)?
                    .map(|key| declared::restore_target_layer(process, &ctx.config.tools, key))
                    .transpose()
                    .map(Option::flatten)
            });
            if let Some(produced) = crate::ci::verdict::produced_report(&args.lane) {
                let raw = target.report_root(&ctx.root, ci_in(var))?.join(produced);
                remove_file_if_exists(&raw)?;
            }
            let layer = restored?;
            if cfg!(target_os = "linux")
                && let Target::Alias { alias, build } = &target
            {
                let mut native = BTreeMap::new();
                crate::ci::native_build::configure(&mut native, build.path(), alias, var)?;
                process.envs(native);
            }
            report = Capture::for_lane(lane, &target, &ctx.root, var)?;
            if let Some(report) = &report {
                process.envs(report.env());
            }
            if let Some(kache) = &kache {
                kache.verify_remote(process, &ctx.config.tools)?;
            }
            declared::run(
                &args.lane,
                process,
                lane,
                &pins,
                &ctx.config.tools,
                args.kind,
                narrow,
            )?;
            if let Some(fingerprint) = layer.as_deref() {
                declared::publish_target_layer(process, &ctx.config.tools, fingerprint)?;
            }
            Ok(())
        })();
        if wrapped {
            let on_github = crate::job::github_in(&text);
            crate::ci::run::note_compiler_cache(process, &ctx.config.tools, on_github, &args.lane);
        }
        if let Some(kache) = &kache {
            kache.stop(process, &ctx.config.tools);
        }
        result
    });
    if let Some(report) = report {
        report.finish(result.is_err());
    }
    if let Target::Alias { build, .. } = &target {
        publish_timings(build, var);
    }
    result
}

/// Copies timing reports into `RUNNER_TEMP` while the slot lease is held.
fn publish_timings(build: &BuildDir, var: &dyn Fn(&str) -> Option<OsString>) {
    let (Some(env_file), Some(temp)) = (var("GITHUB_ENV"), var("RUNNER_TEMP")) else {
        return;
    };
    let destination = PathBuf::from(temp).join(consts::CARGO_TIMINGS_DIR);
    match build.copy_timings(&destination) {
        Ok(true) => {
            if let Err(error) =
                announce(Path::new(&env_file), consts::LANE_TIMINGS_ENV, &destination)
            {
                warn!(
                    "later steps cannot upload this job's timing reports in {}: writing {} failed: {error}",
                    destination.display(),
                    Path::new(&env_file).display()
                );
            }
        }
        Ok(false) => {}
        Err(error) => warn!(
            "cannot copy this job's timing reports from {} to {}: {error:#}; their upload is skipped",
            build.path().display(),
            destination.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::{env, ffi::OsStr, fs, path::Path};

    use kithara_devtools::common::project::TestCommandConfig;

    use super::*;
    #[cfg(unix)]
    use crate::ci::lane::report::chromium::consts::{
        CHROMIUM_DRIVER_LOG, CHROMIUM_NETLOG_DIR, CHROMIUM_NETLOG_ENV,
    };
    use crate::{
        ci::{build_dir::fixture::git, config::fixture},
        testing::workspace::root as workspace_root,
    };

    #[test]
    fn a_lane_builds_where_the_executor_said() {
        let root = Path::new("/runner/_work/kithara/kithara");

        let handed = Process::new(
            root,
            executor_vars(
                Some(Path::new("/cache/target")),
                PipelineKind::Branch,
                CacheTrust::Quarantine,
                &fixture().pins,
            ),
        );
        let bare = Process::new(
            root,
            executor_vars(
                None,
                PipelineKind::Branch,
                CacheTrust::Quarantine,
                &fixture().pins,
            ),
        );

        assert_eq!(handed.target_dir(), Path::new("/cache/target"));
        assert_eq!(bare.target_dir(), root.join("target"));
    }

    #[test]
    fn a_lane_tells_its_steps_the_kind_it_runs_in() {
        let process = Process::new(
            Path::new("/runner/_work/kithara/kithara"),
            executor_vars(
                None,
                PipelineKind::Weekly,
                CacheTrust::Review,
                &fixture().pins,
            ),
        );

        let command = process.command("just");
        let pins = fixture().pins;
        assert!(command.get_envs().any(|(key, value)| {
            key == "KITHARA_NIGHTLY_TOOLCHAIN" && value == Some(OsStr::new(&pins.nightly_toolchain))
        }));

        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "KITHARA_PIPELINE_KIND"
                    && value == Some(OsStr::new("weekly"))),
            "{command:?}"
        );
    }

    #[test]
    fn an_unknown_lane_answers_with_the_lanes_this_repository_has() {
        let lanes = BTreeMap::from([("linux-lint".to_owned(), CiLaneConfig::default())]);
        let error = lookup(&lanes, "linux-lnt").expect_err("a misspelled lane is refused");
        assert!(
            error.to_string().contains("linux-lint"),
            "the error must list the lanes: {error}"
        );
    }

    #[test]
    fn a_known_lane_is_returned() {
        let lanes = BTreeMap::from([
            (
                "linux-lint".to_owned(),
                CiLaneConfig {
                    label: "linux-lint".to_owned(),
                    ..CiLaneConfig::default()
                },
            ),
            (
                "apple-test".to_owned(),
                CiLaneConfig {
                    label: "apple-test".to_owned(),
                    ..CiLaneConfig::default()
                },
            ),
        ]);
        let found = lookup(&lanes, "apple-test").expect("a declared lane is found");
        assert_eq!(
            found.label, "apple-test",
            "lookup must return the lane that was asked for, not merely any lane"
        );
    }

    fn environment<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(*value))
        }
    }

    #[cfg(unix)]
    #[test]
    fn direct_lane_exports_resolved_trust_to_its_child() {
        const ROOT: &str = "KITHARA_DIRECT_TRUST_ROOT";
        const INPUT: &str = "KITHARA_DIRECT_TRUST_INPUT";
        if let Some(root) = env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let received = root.join("received-trust");
            let arguments = toml::Value::try_from([
                "-c",
                "printf '%s' \"$KITHARA_CACHE_TRUST\" > \"$1\"",
                "record-trust",
                received.to_str().unwrap(),
            ])
            .unwrap();
            let (mut ctx, args) = lane_running(&root, "sh", &format!("args = {arguments}"));
            let pins = fixture().pins;
            let version = pins.cargo_tool_version("cargo-nextest").unwrap();
            let double = crate::testing::install_double(&root.join("tool-double"), "cargo-nextest");
            for scope in CacheTrust::ALL {
                let process = Process::new(
                    &root,
                    BTreeMap::from([(
                        OsString::from("KITHARA_CACHE_TRUST"),
                        OsString::from(scope.as_str()),
                    )]),
                );
                let cache = super::super::tools::cache_directory(&process, "nextest").unwrap();
                let bin = cache.join(version).join("bin");
                fs::create_dir_all(&bin).unwrap();
                crate::testing::install_copy(&double, &bin.join("cargo-nextest"));
            }
            ctx.config.tools = toml::from_str(&format!(
                "[cargo]\nprogram = {}\n[rc]\nprogram = {}\n",
                toml::Value::String(root.join("missing-cargo").to_str().unwrap().to_owned()),
                toml::Value::String(root.join("missing-rc").to_str().unwrap().to_owned()),
            ))
            .unwrap();
            let trust = env::var(INPUT).ok();
            let pairs: Vec<_> = trust
                .as_deref()
                .map(|trust| ("KITHARA_CACHE_TRUST", trust))
                .into_iter()
                .collect();
            run_in(&args, &ctx, &environment(&pairs)).unwrap();
            return;
        }

        let pins = fixture().pins;
        let version = pins.cargo_tool_version("cargo-nextest").unwrap();
        for trust in [None, Some("quarantine"), Some("review"), Some("trusted")] {
            let directory = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "ci::lane::direct::tests::direct_lane_exports_resolved_trust_to_its_child",
                    "--nocapture",
                ])
                .env(ROOT, directory.path())
                .env("CARGO_HOME", directory.path().join("cargo"))
                .env("KITHARA_TEST_STDOUT", format!("cargo-nextest {version}\n"))
                .env_remove("KITHARA_TEST_RULES")
                .env_remove("KITHARA_TEST_STDERR")
                .env_remove("KITHARA_TEST_TRACE")
                .env_remove("CI")
                .env_remove("GITHUB_ACTIONS")
                .env_remove("GITHUB_RUN_ID")
                .env_remove("GITLAB_CI")
                .env_remove("CI_JOB_ID")
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE");
            if let Some(trust) = trust {
                command
                    .env(INPUT, trust)
                    .env("KITHARA_CACHE_TRUST", "ambient-untrusted");
            } else {
                command.env_remove(INPUT).env_remove("KITHARA_CACHE_TRUST");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(directory.path().join("received-trust")).unwrap(),
                trust.unwrap_or("quarantine")
            );
        }
    }

    #[cfg(unix)]
    fn announced(github_env: &Path, name: &str) -> PathBuf {
        let contents = fs::read_to_string(github_env).expect("read GITHUB_ENV");
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 1, "the job announces exactly one directory");
        let dir = lines[0]
            .strip_prefix(&format!("{name}="))
            .expect("the job announces its directory under the name the upload reads");
        assert!(!dir.is_empty(), "the announced directory is not empty");
        PathBuf::from(dir)
    }

    #[cfg(unix)]
    fn reports(dir: &Path) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        for entry in fs::read_dir(dir).expect("list the upload directory") {
            let entry = entry.expect("read an upload entry");
            let path = entry.path();
            let name = entry
                .file_name()
                .into_string()
                .expect("a UTF-8 upload path");
            let metadata = fs::metadata(&path).expect("read upload entry metadata");
            if metadata.is_dir() {
                for (relative, content) in reports(&path) {
                    found.insert(format!("{name}/{relative}"), content);
                }
            } else if metadata.is_file() {
                found.insert(
                    name,
                    fs::read_to_string(&path).expect("read an uploaded file"),
                );
            }
        }
        found
    }

    fn trivial_lane(root: &Path) -> (Ctx, LaneArgs) {
        if cfg!(windows) {
            lane_running(root, "cmd", r#"args = ["/C", "exit", "0"]"#)
        } else {
            lane_running(root, "sh", r#"args = ["-c", "exit 0"]"#)
        }
    }

    fn lane_running(root: &Path, program: &str, step: &str) -> (Ctx, LaneArgs) {
        let root = root.to_path_buf();
        git(&root, &["init", "-q"]);
        fixture()
            .pins
            .stage(&root.join("ci-pins.toml"))
            .and_then(crate::ci::config::StagedToml::persist)
            .expect("write fixture pins into the temporary workspace");

        let os = env::consts::OS;
        let config_text = format!(
            r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.trivial]
cache_group = "host"
label = "fixture"
os = "{os}"
program = "{program}"
role = "gate"
timeout_minutes = 1

[[ext.ci.lanes.trivial.steps]]
label = "run"
{step}
"#
        );
        let mut ctx = Ctx::new(
            root.clone(),
            toml::from_str(&config_text).expect("parse fixture lane config"),
        );
        #[cfg(unix)]
        {
            ctx.config.tools = cache_doubles(&root)
                .0
                .try_into()
                .expect("parse cache fixture tools");
        }
        let args = LaneArgs {
            lane: "trivial".to_owned(),
            kind: PipelineKind::Branch,
            narrow: None,
        };
        (ctx, args)
    }

    #[test]
    fn a_lane_reaches_its_own_work_with_no_host_profile_resolved() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let (ctx, args) = trivial_lane(temp.path());

        let result = run_in(&args, &ctx, &environment(&[]));

        assert!(
            result.is_ok(),
            "a lane that needs no host profile must not fail resolving one: {result:?}"
        );
    }

    #[test]
    fn lane_commands_preserve_runner_cargo_build_jobs() {
        const ROOT: &str = "KITHARA_TEST_BUILD_JOBS_ROOT";
        const TEST: &str =
            "ci::lane::direct::tests::lane_commands_preserve_runner_cargo_build_jobs";
        if let Some(root) = env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let (program, script) = if cfg!(windows) {
                (
                    "cmd",
                    r#"args = ["/C", "if defined CARGO_BUILD_JOBS (> received echo %CARGO_BUILD_JOBS%) else (> received echo unset)"]"#,
                )
            } else {
                (
                    "sh",
                    r#"args = ["-c", "printenv CARGO_BUILD_JOBS > received || printf unset > received"]"#,
                )
            };
            let step = format!("{script}\n[ext.ci.lanes.trivial.steps.env]\nFOO = \"bar\"\n");
            let (ctx, args) = lane_running(&root, program, &step);
            run_in(&args, &ctx, &environment(&[])).unwrap();
            return;
        }
        for jobs in [Some("7"), None] {
            let directory = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture"])
                .env(ROOT, directory.path())
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("RUSTC_WRAPPER");
            if let Some(jobs) = jobs {
                command.env("CARGO_BUILD_JOBS", jobs);
            } else {
                command.env_remove("CARGO_BUILD_JOBS");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(directory.path().join("received"))
                    .unwrap()
                    .trim(),
                jobs.unwrap_or("unset")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_lane_in_a_ci_job_builds_in_its_own_directory_behind_the_alias() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let seen = temp.path().join("seen");
        let record = format!(
            r#"args = ["-c", "printf '%s' \"$CARGO_TARGET_DIR\" > '{}'"]"#,
            seen.display()
        );
        let (ctx, args) = lane_running(temp.path(), "sh", &record);
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let alias = builds.path().join(consts::BUILD_ALIAS);

        run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.path().to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
            ]),
        )
        .expect("lane runs");

        assert_eq!(
            fs::read_to_string(&seen).expect("the step recorded its build path"),
            alias.display().to_string(),
            "Cargo is told the alias every lane shares"
        );
        let own = fs::read_link(&alias).unwrap();
        assert_eq!(own.parent(), Some(builds.path()));
        assert!(
            own.join(xtask::lease::FILE).is_file(),
            "the lane leased its own build"
        );
        assert_eq!(
            fs::canonicalize(temp.path().join("target")).unwrap(),
            fs::canonicalize(&own).unwrap(),
            "artifact paths under the checkout's target reach the lane's build"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_lane_stabilizes_native_inputs_before_running_its_steps() {
        let temp = tempfile::tempdir().unwrap();
        let builds = tempfile::tempdir().unwrap();
        let seen = temp.path().join("native-env");
        let record = format!(
            r#"args = ["-c", "printf '%s\\n' \"$CFLAGS\" \"$CXXFLAGS\" \"$SOURCE_DATE_EPOCH\" > '{}'"]"#,
            seen.display()
        );
        let (ctx, args) = lane_running(temp.path(), "sh", &record);
        run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                ("CARGO_TARGET_DIR", builds.path().to_str().unwrap()),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                ("CFLAGS", "-g"),
                ("CXXFLAGS", "-O2"),
                ("SOURCE_DATE_EPOCH", "1735689600"),
            ]),
        )
        .unwrap();
        let alias = builds.path().join(consts::BUILD_ALIAS);
        let slot = fs::read_link(&alias).unwrap();
        let mapping = format!("-ffile-prefix-map={}={}", slot.display(), alias.display());
        assert_eq!(
            fs::read_to_string(seen).unwrap(),
            format!("-g {mapping}\n-O2 {mapping}\n0\n")
        );
    }

    /// A build that wrote no report announces nothing, so it cannot upload an
    /// earlier job's report from a warm slot.
    #[cfg(unix)]
    #[test]
    fn a_lane_whose_build_wrote_no_timing_report_tells_the_job_nothing() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let (ctx, args) = trivial_lane(temp.path());
        let earlier = builds
            .path()
            .join("trivial-0/cargo-timings/cargo-timing.html");
        fs::create_dir_all(earlier.parent().unwrap()).expect("create the earlier timing directory");
        fs::write(&earlier, "earlier report").expect("write the earlier job's timing report");
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");

        run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.path().to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
            ]),
        )
        .expect("lane runs");

        assert_eq!(
            fs::read_to_string(&github_env).expect("read GITHUB_ENV"),
            "",
            "a job whose build wrote no report must not upload another job's"
        );
        assert!(
            !earlier.exists(),
            "the earlier job's timing report must not survive slot entry"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_lane_tells_the_job_the_timing_report_its_build_wrote() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let (ctx, args) = lane_running(
            temp.path(),
            "sh",
            r#"args = ["-c", "mkdir -p \"$CARGO_TARGET_DIR/cargo-timings\" && echo report > \"$CARGO_TARGET_DIR/cargo-timings/cargo-timing.html\""]"#,
        );
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");

        run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.path().to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
                (
                    "RUNNER_TEMP",
                    runner_temp.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
                ),
            ]),
        )
        .expect("lane runs");

        let upload = announced(&github_env, consts::LANE_TIMINGS_ENV);
        assert_eq!(
            reports(&upload),
            BTreeMap::from([(
                "cargo-timings/cargo-timing.html".to_owned(),
                "report\n".to_owned(),
            )])
        );
        assert!(
            !upload.starts_with(builds.path()),
            "the job owns the upload outside the reusable build root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_lane_still_tells_the_job_the_timing_report_its_build_wrote() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let (ctx, args) = lane_running(
            temp.path(),
            "sh",
            r#"args = ["-c", "mkdir -p \"$CARGO_TARGET_DIR/cargo-timings\" && echo report > \"$CARGO_TARGET_DIR/cargo-timings/cargo-timing.html\"; exit 1"]"#,
        );
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");

        let result = run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.path().to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
                (
                    "RUNNER_TEMP",
                    runner_temp.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
                ),
            ]),
        );

        assert!(result.is_err(), "the failed step must fail its lane");
        let upload = announced(&github_env, consts::LANE_TIMINGS_ENV);
        assert_eq!(
            reports(&upload),
            BTreeMap::from([(
                "cargo-timings/cargo-timing.html".to_owned(),
                "report\n".to_owned(),
            )])
        );
        assert!(
            !upload.starts_with(builds.path()),
            "the job owns the upload outside the reusable build root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_report_a_job_announced_survives_the_next_job_taking_its_slot() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = temp.path().join("builds");
        let checkout_a = tempfile::tempdir_in(temp.path()).expect("create job A's checkout");
        let runner_temp_a = tempfile::tempdir_in(temp.path()).expect("create job A's RUNNER_TEMP");
        let github_env_a = temp.path().join("github-env-a");
        fs::write(&github_env_a, "").expect("create job A's GITHUB_ENV");
        let (ctx_a, args_a) = lane_running(
            checkout_a.path(),
            "sh",
            r#"args = ["-c", "mkdir -p \"$CARGO_TARGET_DIR/cargo-timings\" && echo report > \"$CARGO_TARGET_DIR/cargo-timings/cargo-timing.html\""]"#,
        );

        run_in(
            &args_a,
            &ctx_a,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env_a.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
                (
                    "RUNNER_TEMP",
                    runner_temp_a.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
                ),
            ]),
        )
        .expect("job A's lane runs");
        let upload = announced(&github_env_a, consts::LANE_TIMINGS_ENV);
        let slot = builds.join("trivial-0");
        assert_eq!(
            fs::read_link(builds.join(consts::BUILD_ALIAS)).unwrap(),
            slot
        );

        let checkout_b = tempfile::tempdir_in(temp.path()).expect("create job B's checkout");
        let runner_temp_b = tempfile::tempdir_in(temp.path()).expect("create job B's RUNNER_TEMP");
        let github_env_b = temp.path().join("github-env-b");
        fs::write(&github_env_b, "").expect("create job B's GITHUB_ENV");
        let (ctx_b, args_b) = trivial_lane(checkout_b.path());

        run_in(
            &args_b,
            &ctx_b,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env_b.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
                (
                    "RUNNER_TEMP",
                    runner_temp_b.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
                ),
            ]),
        )
        .expect("job B's lane runs");

        assert_eq!(
            fs::read_link(builds.join(consts::BUILD_ALIAS)).unwrap(),
            slot
        );
        assert_eq!(
            reports(&upload),
            BTreeMap::from([(
                "cargo-timings/cargo-timing.html".to_owned(),
                "report\n".to_owned(),
            )]),
            "job A's report survives job B taking and clearing the same slot"
        );
        assert_eq!(
            fs::read_to_string(&github_env_b).expect("read job B's GITHUB_ENV"),
            "",
            "job B wrote no report and announces nothing"
        );
    }

    #[cfg(unix)]
    const DRIVER_LOG: &str =
        "\"$(eval \"set -- $CHROMEDRIVER_ARGS\"; echo \"$2\" | cut -d= -f2-)\"";

    #[cfg(unix)]
    fn chromium_lane(root: &Path, script: &str) -> (Ctx, LaneArgs) {
        lane_running(
            root,
            "sh",
            &format!(
                "args = ['-c', '{script}']\n\n[ext.ci.lanes.trivial.artifact]\nname = \"web-chromium-driver\"\nreport = \"chromium\"\nwhen = \"failure\"\n"
            ),
        )
    }

    #[cfg(unix)]
    fn github_job<'a>(
        builds: &'a str,
        github_env: &'a str,
        runner_temp: &'a str,
    ) -> [(&'a str, &'a str); 7] {
        [
            ("CI", "true"),
            ("GITHUB_ACTIONS", "true"),
            ("CARGO_TARGET_DIR", builds),
            (consts::JOB_ROOM_BYTES_ENV, "0"),
            (consts::JOB_ROOM_WAIT_ENV, "0"),
            ("GITHUB_ENV", github_env),
            ("RUNNER_TEMP", runner_temp),
        ]
    }

    #[cfg(unix)]
    fn reports_in(dir: &Path, keep: fn(&str) -> bool) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("list the directory")
            .map(|entry| entry.expect("read a directory entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(OsStr::to_str)
                    .and_then(|name| name.strip_prefix("web-chromium-report-"))
                    .is_some_and(keep)
            })
            .collect()
    }

    #[cfg(unix)]
    fn captures_in(dir: &Path) -> Vec<PathBuf> {
        reports_in(dir, |name| !name.ends_with(".chromium"))
    }

    #[cfg(unix)]
    fn copies_in(runner_temp: &Path) -> Vec<PathBuf> {
        reports_in(runner_temp, |name| name.ends_with(".chromium"))
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_lane_hands_its_job_only_its_own_chromium_report() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = temp.path().join("builds");
        let builds_text = builds.to_str().expect("a UTF-8 build root");
        let stale = temp.path().join("stale.jsonl");
        fs::write(&stale, "stale\n").expect("write another run's NetLog");
        let checkout_a = tempfile::tempdir_in(temp.path()).expect("create job A's checkout");
        let runner_temp_a = tempfile::tempdir_in(temp.path()).expect("create job A's RUNNER_TEMP");
        let github_env_a = temp.path().join("github-env-a");
        fs::write(&github_env_a, "").expect("create job A's GITHUB_ENV");
        let (ctx_a, args_a) = chromium_lane(
            checkout_a.path(),
            &format!(
                "echo driver A > {DRIVER_LOG}; echo net A > \"${CHROMIUM_NETLOG_ENV}/web_observer-a.jsonl\"; ln -s {stale} \"${CHROMIUM_NETLOG_ENV}/foreign.jsonl\"; ln {stale} \"${CHROMIUM_NETLOG_ENV}/linked.jsonl\"; exit 1",
                stale = stale.display()
            ),
        );

        run_in(
            &args_a,
            &ctx_a,
            &environment(&github_job(
                builds_text,
                github_env_a.to_str().expect("a UTF-8 GITHUB_ENV"),
                runner_temp_a.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
            )),
        )
        .expect_err("job A's lane fails");
        let upload = announced(&github_env_a, consts::LANE_REPORT_ENV);
        assert!(
            upload.starts_with(fs::canonicalize(runner_temp_a.path()).unwrap()),
            "the job owns its upload outside the builds: {}",
            upload.display()
        );
        assert!(
            upload
                .to_str()
                .is_some_and(|upload| upload.ends_with(".chromium")),
            "{}",
            upload.display()
        );
        let slot = builds.join("trivial-0");
        assert_eq!(
            captures_in(&slot),
            Vec::<PathBuf>::new(),
            "nothing in the build"
        );
        assert_eq!(
            captures_in(runner_temp_a.path()).len(),
            1,
            "job A's capture stays in its own RUNNER_TEMP"
        );

        let checkout_b = tempfile::tempdir_in(temp.path()).expect("create job B's checkout");
        let runner_temp_b = tempfile::tempdir_in(temp.path()).expect("create job B's RUNNER_TEMP");
        let github_env_b = temp.path().join("github-env-b");
        fs::write(&github_env_b, "").expect("create job B's GITHUB_ENV");
        let (ctx_b, args_b) = chromium_lane(
            checkout_b.path(),
            &format!("echo net B > \"${CHROMIUM_NETLOG_ENV}/web_observer-a.jsonl\"; exit 1"),
        );

        run_in(
            &args_b,
            &ctx_b,
            &environment(&github_job(
                builds_text,
                github_env_b.to_str().expect("a UTF-8 GITHUB_ENV"),
                runner_temp_b.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
            )),
        )
        .expect_err("job B's lane fails");

        assert_eq!(
            fs::read_link(builds.join(consts::BUILD_ALIAS)).unwrap(),
            slot,
            "job B reused job A's build"
        );
        assert_eq!(
            reports(&upload),
            BTreeMap::from([
                (CHROMIUM_DRIVER_LOG.to_owned(), "driver A\n".to_owned()),
                (
                    format!("{CHROMIUM_NETLOG_DIR}/web_observer-a.jsonl"),
                    "net A\n".to_owned(),
                ),
            ]),
            "job A uploads its own files, unchanged by job B, and no link"
        );
        assert_eq!(
            fs::read_to_string(&github_env_b).expect("read job B's GITHUB_ENV"),
            "",
            "job B's driver wrote no log, so its report is not told"
        );
        assert_eq!(
            copies_in(runner_temp_b.path()),
            Vec::<PathBuf>::new(),
            "job B keeps no part of a report"
        );
        assert_eq!(fs::read_to_string(&stale).unwrap(), "stale\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_gitlab_lane_stages_its_chromium_report_in_checkout_artifacts() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = temp.path().join("builds");
        let builds_text = builds.to_str().expect("a UTF-8 build root");

        let passing_checkout =
            tempfile::tempdir_in(temp.path()).expect("create passing job checkout");
        let (ctx_pass, args_pass) = chromium_lane(
            passing_checkout.path(),
            &format!(
                "echo driver pass > {DRIVER_LOG}; echo net pass > \"${CHROMIUM_NETLOG_ENV}/web_observer-a.jsonl\"; exit 0"
            ),
        );
        run_in(
            &args_pass,
            &ctx_pass,
            &environment(&[
                ("CI", "true"),
                ("GITLAB_CI", "true"),
                ("CARGO_TARGET_DIR", builds_text),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
            ]),
        )
        .expect("passing Chromium lane succeeds");
        assert!(
            !passing_checkout
                .path()
                .join(".ci-artifacts/web-chromium")
                .exists(),
            "passing lane must not stage failure diagnostics"
        );

        let failing_checkout =
            tempfile::tempdir_in(temp.path()).expect("create failing job checkout");
        let (ctx_fail, args_fail) = chromium_lane(
            failing_checkout.path(),
            &format!(
                "echo driver fail > {DRIVER_LOG}; echo net fail > \"${CHROMIUM_NETLOG_ENV}/web_observer-a.jsonl\"; exit 1"
            ),
        );
        run_in(
            &args_fail,
            &ctx_fail,
            &environment(&[
                ("CI", "true"),
                ("GITLAB_CI", "true"),
                ("CARGO_TARGET_DIR", builds_text),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
            ]),
        )
        .expect_err("failing Chromium lane returns failure");

        let staged_root = failing_checkout.path().join(".ci-artifacts/web-chromium");
        let staged = copies_in(&staged_root);
        assert_eq!(
            staged.len(),
            1,
            "expected one staged Chromium report: {staged:?}"
        );
        assert_eq!(
            reports(&staged[0]),
            BTreeMap::from([
                (CHROMIUM_DRIVER_LOG.to_owned(), "driver fail\n".to_owned()),
                (
                    format!("{CHROMIUM_NETLOG_DIR}/web_observer-a.jsonl"),
                    "net fail\n".to_owned(),
                ),
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_github_job_writes_its_chromium_report_outside_the_build_slot() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let told = temp.path().join("told");
        let slot = temp.path().join("builds/trivial-0");

        run_github_job(
            temp.path(),
            &format!(
                "printf \"%s\\n%s\\n\" \"${CHROMIUM_NETLOG_ENV}\" {DRIVER_LOG} > {told}; for netlog in {slot}/web-chromium-report-*/{CHROMIUM_NETLOG_DIR}; do [ -d \"$netlog\" ] && echo foreign > \"$netlog/foreign.jsonl\"; done; echo driver > {DRIVER_LOG}; echo own > \"${CHROMIUM_NETLOG_ENV}/web_observer-a.jsonl\"; exit 1",
                told = told.display(),
                slot = slot.display()
            ),
            &github_env,
            runner_temp.path(),
        )
        .expect_err("the lane fails");

        assert_eq!(
            reports(&announced(&github_env, consts::LANE_REPORT_ENV)),
            BTreeMap::from([
                (CHROMIUM_DRIVER_LOG.to_owned(), "driver\n".to_owned()),
                (
                    format!("{CHROMIUM_NETLOG_DIR}/web_observer-a.jsonl"),
                    "own\n".to_owned(),
                ),
            ]),
            "nothing written into the build slot is uploaded"
        );
        let job = fs::canonicalize(runner_temp.path()).unwrap();
        let told = fs::read_to_string(&told).expect("read what the step was told");
        let paths: Vec<_> = told.lines().map(Path::new).collect();
        assert_eq!(paths.len(), 2, "{told}");
        for path in paths {
            assert!(
                path.starts_with(&job),
                "{} is not in {}",
                path.display(),
                job.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_github_job_with_a_spaced_runner_temp_hands_over_its_chromium_report() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let runner_temp = temp.path().join("job temp");
        fs::create_dir(&runner_temp).expect("create the job's RUNNER_TEMP");
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");

        run_github_job(
            temp.path(),
            &format!(
                "echo driver > {DRIVER_LOG}; echo own > \"${CHROMIUM_NETLOG_ENV}/web_observer-a.jsonl\"; exit 1"
            ),
            &github_env,
            &runner_temp,
        )
        .expect_err("the lane fails");

        let upload = announced(&github_env, consts::LANE_REPORT_ENV);
        assert!(
            upload.starts_with(fs::canonicalize(&runner_temp).unwrap()),
            "{}",
            upload.display()
        );
        assert_eq!(
            reports(&upload),
            BTreeMap::from([
                (CHROMIUM_DRIVER_LOG.to_owned(), "driver\n".to_owned()),
                (
                    format!("{CHROMIUM_NETLOG_DIR}/web_observer-a.jsonl"),
                    "own\n".to_owned(),
                ),
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_lane_with_an_empty_chromium_report_announces_nothing() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = temp.path().join("builds");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let ran = temp.path().join("ran");
        let (ctx, args) = chromium_lane(temp.path(), &format!("touch {}; exit 1", ran.display()));

        run_in(
            &args,
            &ctx,
            &environment(&github_job(
                builds.to_str().expect("a UTF-8 build root"),
                github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                runner_temp.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
            )),
        )
        .expect_err("the lane fails");

        assert!(ran.exists(), "the lane's step ran");
        assert_eq!(fs::read_to_string(&github_env).unwrap(), "");
        assert_eq!(copies_in(runner_temp.path()), Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    fn run_github_job(
        checkout: &Path,
        script: &str,
        github_env: &Path,
        runner_temp: &Path,
    ) -> Result<()> {
        let builds = checkout.join("builds");
        let (ctx, args) = chromium_lane(checkout, script);
        run_in(
            &args,
            &ctx,
            &environment(&github_job(
                builds.to_str().expect("a UTF-8 build root"),
                github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                runner_temp.to_str().expect("a UTF-8 RUNNER_TEMP"),
            )),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_chromium_report_whose_directories_were_replaced_is_neither_told_nor_removed() {
        let netlog = format!("\"${CHROMIUM_NETLOG_ENV}\"");
        for (replace, netlog_moved, root_moved) in [
            (
                format!("rm -rf {netlog}; ln -s FOREIGN {netlog}"),
                false,
                false,
            ),
            (format!("rm -rf {netlog}; mv FOREIGN {netlog}"), true, false),
            (
                format!(
                    "capture=$(dirname {netlog}); rm -rf \"$capture\"; ln -s FOREIGN_ROOT \"$capture\""
                ),
                false,
                false,
            ),
            (
                format!(
                    "capture=$(dirname {netlog}); rm -rf \"$capture\"; mv FOREIGN_ROOT \"$capture\""
                ),
                false,
                true,
            ),
        ] {
            let temp = tempfile::tempdir().expect("create fixture workspace");
            let foreign_root = temp.path().join("foreign-root");
            let foreign = foreign_root.join(CHROMIUM_NETLOG_DIR);
            fs::create_dir_all(&foreign).expect("create a foreign network log directory");
            fs::write(foreign_root.join(CHROMIUM_DRIVER_LOG), "foreign\n")
                .expect("write a foreign driver log");
            fs::write(foreign.join("web_observer-a.jsonl"), "foreign\n")
                .expect("write a foreign network log");
            let ran = temp.path().join("ran");
            let runner_temp =
                tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");
            let github_env = temp.path().join("github-env");
            fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
            let replace = replace
                .replace("FOREIGN_ROOT", &foreign_root.display().to_string())
                .replace("FOREIGN", &foreign.display().to_string());

            run_github_job(
                temp.path(),
                &format!(
                    "echo driver > {DRIVER_LOG}; echo own > \"${CHROMIUM_NETLOG_ENV}/web_observer-a.jsonl\"; {replace}; touch {}; exit 1",
                    ran.display()
                ),
                &github_env,
                runner_temp.path(),
            )
            .expect_err("the lane fails");

            assert!(ran.exists(), "the step ran past `{replace}`");
            assert_eq!(fs::read_to_string(&github_env).unwrap(), "", "{replace}");
            assert_eq!(
                copies_in(runner_temp.path()),
                Vec::<PathBuf>::new(),
                "{replace}"
            );
            let capture = || {
                let captures = captures_in(runner_temp.path());
                assert_eq!(captures.len(), 1, "{replace}: {captures:?}");
                captures[0].clone()
            };
            let (left_root, left_netlog) = match (root_moved, netlog_moved) {
                (true, _) => (capture(), capture().join(CHROMIUM_NETLOG_DIR)),
                (false, true) => (foreign_root.clone(), capture().join(CHROMIUM_NETLOG_DIR)),
                (false, false) => (foreign_root.clone(), foreign.clone()),
            };
            assert_eq!(
                fs::read_to_string(left_netlog.join("web_observer-a.jsonl")).unwrap(),
                "foreign\n",
                "{replace}: what took the report's place stays"
            );
            assert_eq!(
                fs::read_to_string(left_root.join(CHROMIUM_DRIVER_LOG)).unwrap(),
                "foreign\n",
                "{replace}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_chromium_report_copied_only_in_part_is_neither_told_nor_kept() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let blocked = temp.path().join("blocked");

        run_github_job(
            temp.path(),
            &format!(
                "echo driver > {DRIVER_LOG}; for copy in {}/web-chromium-report-*.chromium; do touch \"$copy/{CHROMIUM_NETLOG_DIR}\" && touch {}; done; exit 1",
                runner_temp.path().display(),
                blocked.display()
            ),
            &github_env,
            runner_temp.path(),
        )
        .expect_err("the lane fails");

        assert!(blocked.exists(), "the step blocked the job's copy");
        assert_eq!(fs::read_to_string(&github_env).unwrap(), "");
        assert_eq!(copies_in(runner_temp.path()), Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_chromium_report_the_job_cannot_be_told_of_is_not_kept() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");
        let github_env = temp.path().join("missing/github-env");

        run_github_job(
            temp.path(),
            &format!("echo driver > {DRIVER_LOG}; exit 1"),
            &github_env,
            runner_temp.path(),
        )
        .expect_err("the lane fails");

        assert!(!github_env.exists());
        assert_eq!(copies_in(runner_temp.path()), Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_ci_job_holding_no_build_fails_before_the_browser_runs() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let github_env = github_env.to_str().expect("a UTF-8 GITHUB_ENV");
        let runner_temp = runner_temp.path().to_str().expect("a UTF-8 RUNNER_TEMP");
        let room = [
            ("CI", "true"),
            (consts::JOB_ROOM_BYTES_ENV, "0"),
            (consts::JOB_ROOM_WAIT_ENV, "0"),
        ];
        let github = [
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_ENV", github_env),
            ("RUNNER_TEMP", runner_temp),
        ];
        for job in [[room.as_slice(), &github].concat(), room.to_vec()] {
            let checkout = tempfile::tempdir_in(temp.path()).expect("create the job's checkout");
            let marker = temp.path().join("ran");
            let (ctx, args) =
                chromium_lane(checkout.path(), &format!("touch {}", marker.display()));

            let error = run_in(&args, &ctx, &environment(&job))
                .expect_err("the job holds no build to capture a report in");

            assert!(
                format!("{error:#}").contains("acquired target"),
                "{job:?}: {error:#}"
            );
            assert!(!marker.exists(), "{job:?}: the lane's step did not run");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_github_job_without_its_storage_fails_before_the_browser_runs() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = temp.path().join("builds");
        let marker = temp.path().join("ran");
        let (ctx, args) = chromium_lane(temp.path(), &format!("touch {}", marker.display()));

        let error = run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                ("GITHUB_ACTIONS", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
            ]),
        )
        .expect_err("the job cannot keep a report");

        assert!(
            format!("{error:#}").contains("GITHUB_ENV and RUNNER_TEMP"),
            "{error:#}"
        );
        assert!(!marker.exists(), "the lane's step did not run");
    }

    #[cfg(unix)]
    #[test]
    fn a_passing_lane_neither_copies_nor_tells_its_chromium_report() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = temp.path().join("builds");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let (ctx, args) = chromium_lane(temp.path(), &format!("echo driver > {DRIVER_LOG}"));

        run_in(
            &args,
            &ctx,
            &environment(&github_job(
                builds.to_str().expect("a UTF-8 build root"),
                github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                runner_temp.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
            )),
        )
        .expect("the lane passes");

        assert_eq!(fs::read_to_string(&github_env).unwrap(), "");
        assert_eq!(copies_in(runner_temp.path()), Vec::<PathBuf>::new());
        assert_eq!(captures_in(runner_temp.path()).len(), 1);
        assert_eq!(
            captures_in(&builds.join("trivial-0")),
            Vec::<PathBuf>::new()
        );
    }

    #[cfg(unix)]
    #[test]
    fn outside_a_job_a_failed_lane_keeps_its_chromium_report_in_its_build() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let target = temp.path().join("target");
        let (ctx, args) =
            chromium_lane(temp.path(), &format!("echo driver > {DRIVER_LOG}; exit 1"));

        run_in(
            &args,
            &ctx,
            &environment(&[("CARGO_TARGET_DIR", target.to_str().expect("a UTF-8 target"))]),
        )
        .expect_err("the lane fails");

        let captures = captures_in(&target);
        assert_eq!(captures.len(), 1, "{captures:?}");
        assert_eq!(
            fs::read_to_string(captures[0].join(CHROMIUM_DRIVER_LOG)).unwrap(),
            "driver\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_lane_tells_the_job_only_the_reports_its_build_directory_holds() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = temp.path().join("builds");
        let slot = builds.join("trivial-0");
        let elsewhere = temp.path().join("elsewhere");
        let linked_report = elsewhere.join("cargo-timings/cargo-timing.html");
        fs::create_dir_all(linked_report.parent().unwrap())
            .expect("create the linked timing directory");
        fs::write(&linked_report, "elsewhere").expect("write another build's report");
        fs::create_dir_all(&slot).expect("create the build slot");
        std::os::unix::fs::symlink(&elsewhere, slot.join("linked")).expect("link another build");
        let (ctx, args) = lane_running(
            temp.path(),
            "sh",
            r#"args = ["-c", "mkdir -p \"$CARGO_TARGET_DIR/cargo-timings\" \"$CARGO_TARGET_DIR/nested/cargo-timings\" && echo report > \"$CARGO_TARGET_DIR/cargo-timings/cargo-timing.html\" && echo report > \"$CARGO_TARGET_DIR/nested/cargo-timings/cargo-timing.html\""]"#,
        );
        let github_env = temp.path().join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");

        run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
                (
                    "RUNNER_TEMP",
                    runner_temp.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
                ),
            ]),
        )
        .expect("lane runs");

        assert_eq!(
            reports(&announced(&github_env, consts::LANE_TIMINGS_ENV)),
            BTreeMap::from([
                (
                    "cargo-timings/cargo-timing.html".to_owned(),
                    "report\n".to_owned(),
                ),
                (
                    "nested/cargo-timings/cargo-timing.html".to_owned(),
                    "report\n".to_owned(),
                ),
            ]),
            "the upload excludes reports reached through directory links"
        );
        assert!(
            linked_report.is_file(),
            "clearing must not delete another build's report through a directory link"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rebuild_check_fails_a_suite_the_next_job_would_build_again() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let status = temp.path().join("status");
        let just = crate::testing::install_scripted_double(
            temp.path(),
            "just",
            &format!(
                "case \"$*\" in *--no-run*) cat '{}' >&2 ;; esac\n",
                status.display()
            ),
        );
        let (mut ctx, args) = lane_running(
            temp.path(),
            "just",
            "args = [\"test\", \"run\", \"--timings\"]\nrebuild_check = true",
        );
        ctx.config.tools = toml::from_str(&format!("[just]\nprogram = \"{}\"\n", just.display()))
            .expect("parse the tools table");
        ctx.config.test = test_lanes();
        draft_workspace(temp.path());
        let anywhere = environment(&[]);

        fs::write(&status, "   Compiling probe v0.0.0 (/w)\n").expect("write cargo's answer");
        let error = run_in(&args, &ctx, &anywhere)
            .expect_err("a unit the next job would build fails the lane");
        assert!(
            format!("{error:#}").contains("Compiling probe v0.0.0"),
            "{error:#}"
        );

        fs::write(&status, "       Fresh probe v0.0.0 (/w)\n").expect("write cargo's answer");
        run_in(&args, &ctx, &anywhere).expect("a suite the next job reuses whole passes");
    }

    #[cfg(unix)]
    fn draft_lane(root: &Path, step: &str) -> (Ctx, LaneArgs, PathBuf) {
        let (mut ctx, args) = lane_running(root, "just", step);
        draft_workspace(root);
        let called = root.join("called");
        let just = crate::testing::install_scripted_double(
            root,
            "just",
            &format!("printf ran > '{}'\n", called.display()),
        );
        let mut tools = cache_doubles(root).0;
        tools.extend(
            toml::from_str::<toml::Table>(&format!("[just]\nprogram = \"{}\"\n", just.display()))
                .expect("parse the just double"),
        );
        ctx.config.tools = tools.try_into().expect("parse the tools table");
        ctx.config.test = test_lanes();
        (ctx, args, called)
    }

    fn draft_workspace(root: &Path) {
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"probe\", \"tools\"]\nresolver = \"2\"\n",
        )
        .expect("write the workspace manifest");
        for member in ["probe", "tools"] {
            fs::create_dir_all(root.join(member).join("src")).expect("create a member");
            fs::write(
                root.join(member).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{member}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n"
                ),
            )
            .expect("write a member manifest");
            fs::write(root.join(member).join("src/lib.rs"), "").expect("write a member");
        }
    }

    fn test_lanes() -> TestCommandConfig {
        toml::from_str(
            r#"
default_lane = "workspace"
default_backend = "http"
nextest_config = ".config/nextest.toml"
[required]
packages = ["probe"]
[net_backends.http]
[lanes.workspace.cargo]
workspace = true
exclude = ["tools"]
[lanes.tooling]
cargo.packages = ["tools"]
"#,
        )
        .expect("parse the test lanes")
    }

    #[cfg(unix)]
    fn run_draft(root: &Path, step: &str, builds: &Path) -> (Result<()>, String, PathBuf) {
        let (ctx, args, called) = draft_lane(root, step);
        let github_env = root.join("github-env");
        fs::write(&github_env, "").expect("create the job's GITHUB_ENV");
        let result = run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
            ]),
        );
        (result, fs::read_to_string(github_env).unwrap(), called)
    }

    #[cfg(unix)]
    #[test]
    fn a_draft_lane_that_holds_nothing_required_claims_no_build() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");

        let (result, told, called) = run_draft(
            temp.path(),
            r#"args = ["test", "run", "--lane=tooling"]"#,
            builds.path(),
        );

        result.expect("a lane with nothing required succeeds");
        assert!(
            fs::read_dir(builds.path()).unwrap().next().is_none(),
            "a lane with nothing required claimed a build directory"
        );
        assert_eq!(told, "", "a lane with nothing required announced a build");
        assert!(
            !called.exists(),
            "a lane with nothing required ran its suite"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_draft_lane_that_holds_a_required_package_builds_it() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");

        let (result, _told, called) = run_draft(
            temp.path(),
            r#"args = ["test", "run", "--timings"]"#,
            builds.path(),
        );

        result.expect("the required lane runs");
        assert!(called.exists(), "the required suite must run");
        let own = fs::read_link(builds.path().join(consts::BUILD_ALIAS)).unwrap();
        assert!(
            own.join(xtask::lease::FILE).is_file(),
            "the required lane leased its own build"
        );
    }

    #[cfg(unix)]
    fn cache_doubles(root: &Path) -> (toml::Table, PathBuf) {
        let socket_tool = root.join("cache-double").join("fake-tool");
        if !socket_tool.exists() {
            crate::testing::install_double(&root.join("cache-double"), "fake-tool");
        }
        let asked = root.join("asked");
        let mut tools = toml::Table::new();
        for (name, answer) in [
            (
                "sccache",
                "Cache hits 3\\nCache misses 1\\nCache write errors 0\\n",
            ),
            (
                "kache",
                r#"{"remote":"s3://test/kache","daemon_connected":true,"daemon_remote_readonly":false,"local_hits":3,"prefetch_hits":0,"remote_hits":0,"misses":1}"#,
            ),
        ] {
            let program = root.join(name);
            if !program.exists() {
                let start = if name == "kache" {
                    format!(
                        "if [ \"$1 $2\" = \"daemon start\" ] && [ -n \"$KACHE_RUNTIME_DIR\" ]; then\nKITHARA_TEST_STDOUT='{answer}' exec '{}' --kache-start\nfi\n",
                        socket_tool.display()
                    )
                } else {
                    String::new()
                };
                crate::testing::install_scripted_double(
                    root,
                    name,
                    &format!(
                        "echo \"{name} $@\" >> '{}'\n{start}printf '{answer}'\n",
                        asked.display()
                    ),
                );
            }
            tools.insert(
                name.to_owned(),
                toml::Table::from_iter([(
                    "program".to_owned(),
                    toml::Value::from(program.to_str().expect("a UTF-8 path")),
                )])
                .into(),
            );
        }
        (tools, asked)
    }

    #[cfg(unix)]
    #[test]
    fn a_ci_lane_that_compiled_through_the_cache_reads_its_counts() {
        let _tracing =
            tracing::subscriber::set_default(tracing_subscriber::fmt().with_test_writer().finish());
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let (tools, asked) = cache_doubles(temp.path());
        let (mut ctx, args) = trivial_lane(temp.path());
        ctx.config.tools = tools.try_into().expect("parse the tools table");

        run_in(&args, &ctx, &environment(&[])).expect("lane runs without a wrapper");
        assert!(
            !asked.exists(),
            "a lane with no wrapper has no cache to ask"
        );

        run_in(
            &args,
            &ctx,
            &environment(&[("CI", "true"), ("RUSTC_WRAPPER", "kache")]),
        )
        .expect("lane runs through the wrapper");
        assert_eq!(
            fs::read_to_string(&asked).expect("the cache was asked"),
            "kache daemon start\nkache daemon start\nsccache --show-stats\nkache stats --full --json\nkache explain --json\nkache daemon stop\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_ci_lane_compiles_through_a_kache_of_its_own() {
        let _tracing =
            tracing::subscriber::set_default(tracing_subscriber::fmt().with_test_writer().finish());
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let (tools, asked) = cache_doubles(temp.path());
        let told = temp.path().join("told");
        let (mut ctx, args) = lane_running(
            temp.path(),
            "sh",
            &format!(
                r#"args = ["-c", "cat \"$KACHE_CONFIG\" > '{told}' && echo \"wrapper=$RUSTC_WRAPPER\" >> '{told}' && echo \"config=$KACHE_CONFIG\" >> '{told}'"]"#,
                told = told.display()
            ),
        );
        ctx.config.tools = tools.try_into().expect("parse the tools table");

        run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                ("RUSTC_WRAPPER", "kache"),
                ("SCCACHE_BUCKET", "kithara-review"),
                ("SCCACHE_ENDPOINT", "http://kithara-ci-cache:9000"),
            ]),
        )
        .expect("lane runs through its kache");

        let told = fs::read_to_string(&told).expect("the lane step ran");
        let (config, said) = told
            .split_once("wrapper=")
            .expect("the step said its wrapper");
        let config: toml::Table = toml::from_str(config).expect("kache's configuration parses");
        assert!(
            config["cache"].get("remote").is_none(),
            "the remote is the runner's, named in kache's host layer"
        );
        let (wrapper, path) = said
            .split_once("\nconfig=")
            .expect("the step said its config");
        assert_eq!(wrapper, ctx.config.tools.program("kache"));
        assert!(
            !Path::new(path.trim_end()).exists(),
            "the job's kache directory outlives the job"
        );
        assert_eq!(
            fs::read_to_string(&asked).expect("the cache was asked"),
            "kache daemon start\nkache daemon start\nsccache --show-stats\nkache stats --full --json\nkache explain --json\nkache daemon stop\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_ci_lane_without_room_for_a_job_refuses_before_its_first_step() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let seen = temp.path().join("seen");
        let step = format!(r#"args = ["-c", "touch '{}'"]"#, seen.display());
        let (ctx, args) = lane_running(temp.path(), "sh", &step);
        let required = u64::MAX.to_string();

        let error = run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.path().to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, &required),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
            ]),
        )
        .expect_err("no volume has u64::MAX bytes free");

        assert!(
            format!("{error:#}").contains(&builds.path().display().to_string()),
            "the refusal names the volume the lane builds on: {error:#}"
        );
        assert!(!seen.exists(), "a refused lane runs none of its steps");
        assert!(
            fs::read_dir(builds.path()).unwrap().next().is_none(),
            "a refused lane takes no slot lock and creates no alias"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_ci_lane_told_no_room_refuses_before_its_first_step() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let seen = temp.path().join("seen");
        let step = format!(r#"args = ["-c", "touch '{}'"]"#, seen.display());
        let (ctx, args) = lane_running(temp.path(), "sh", &step);

        let error = run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.path().to_str().expect("a UTF-8 build root"),
                ),
            ]),
        )
        .expect_err("a job told no room has none to ask for");

        assert!(
            format!("{error:#}").contains(consts::JOB_ROOM_BYTES_ENV),
            "the refusal names the room the executor did not tell: {error:#}"
        );
        assert!(!seen.exists(), "a refused lane runs none of its steps");
    }

    #[cfg(unix)]
    mod admission {
        use super::*;

        #[test]
        fn a_skipped_lane_never_requests_room_or_takes_a_slot() {
            let temp = tempfile::tempdir().unwrap();
            let builds = tempfile::tempdir().unwrap();
            let (ctx, args, called) =
                draft_lane(temp.path(), r#"args = ["test", "run", "--lane=tooling"]"#);
            let required = u64::MAX.to_string();

            run_in(
                &args,
                &ctx,
                &environment(&[
                    ("CI", "true"),
                    ("CARGO_TARGET_DIR", builds.path().to_str().unwrap()),
                    (consts::JOB_ROOM_BYTES_ENV, &required),
                    (consts::JOB_ROOM_WAIT_ENV, "0"),
                ]),
            )
            .expect("an unselected lane skips before admission can refuse it");

            assert!(fs::read_dir(builds.path()).unwrap().next().is_none());
            assert!(!called.exists());
        }
    }

    #[test]
    fn admission_without_cleanup_proof_keeps_unknown_build_trees() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let (ctx, args) = trivial_lane(temp.path());
        let sentinels: Vec<_> = [
            "trivial-0",
            "other-0",
            "build",
            ".evicting-old",
            "checkout/src",
        ]
        .into_iter()
        .map(|name| {
            let file = builds.path().join(name).join("sentinel");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "keep").unwrap();
            file
        })
        .collect();
        let required = u64::MAX.to_string();

        let error = run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                ("CARGO_TARGET_DIR", builds.path().to_str().unwrap()),
                (consts::JOB_ROOM_BYTES_ENV, &required),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
            ]),
        )
        .expect_err("no volume has u64::MAX bytes free");

        let refusal = format!("{error:#}");
        assert!(
            refusal.contains(&builds.path().display().to_string()),
            "the refusal names the admission volume: {error:#}"
        );
        assert!(
            refusal.contains(&required),
            "the refusal names the exact requested byte count: {error:#}"
        );
        assert!(
            refusal.contains("direct-lane cache reclamation is disabled"),
            "{error:#}"
        );
        assert!(
            refusal.contains("no cache search or deletion was attempted"),
            "{error:#}"
        );

        for file in sentinels {
            assert_eq!(fs::read_to_string(file).unwrap(), "keep");
        }
        assert!(!builds.path().join("trivial-0.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_lane_outside_a_ci_job_enters_no_build_directory() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create a build root");
        let (ctx, args) = trivial_lane(temp.path());
        let own = temp.path().join("target/debug/own-build");
        fs::create_dir_all(own.parent().expect("a build file has a directory"))
            .expect("create the developer's build");
        fs::write(&own, "built by hand").expect("write the developer's build");
        let named = builds.path().join(consts::BUILD_ALIAS);

        run_in(
            &args,
            &ctx,
            &environment(&[("CARGO_TARGET_DIR", named.to_str().expect("a UTF-8 path"))]),
        )
        .expect("lane runs");

        assert!(own.exists(), "the developer's build must survive the lane");
        assert!(
            fs::read_dir(builds.path()).unwrap().next().is_none(),
            "a lane outside a CI job entered a build directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_lane_that_cannot_tell_the_job_where_it_built_still_runs() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let builds = tempfile::tempdir().expect("create the runner's build root");
        let (ctx, args) = lane_running(
            temp.path(),
            "sh",
            r#"args = ["-c", "mkdir -p \"$CARGO_TARGET_DIR/cargo-timings\" && echo report > \"$CARGO_TARGET_DIR/cargo-timings/cargo-timing.html\""]"#,
        );
        let github_env = temp.path().join("missing/github-env");
        let runner_temp = tempfile::tempdir_in(temp.path()).expect("create the job's RUNNER_TEMP");

        let result = run_in(
            &args,
            &ctx,
            &environment(&[
                ("CI", "true"),
                (
                    "CARGO_TARGET_DIR",
                    builds.path().to_str().expect("a UTF-8 build root"),
                ),
                (consts::JOB_ROOM_BYTES_ENV, "0"),
                (consts::JOB_ROOM_WAIT_ENV, "0"),
                (
                    "GITHUB_ENV",
                    github_env.to_str().expect("a UTF-8 GITHUB_ENV"),
                ),
                (
                    "RUNNER_TEMP",
                    runner_temp.path().to_str().expect("a UTF-8 RUNNER_TEMP"),
                ),
            ]),
        );

        assert!(
            result.is_ok(),
            "a lane failed for the path only the timings upload reads: {result:?}"
        );
        let own = fs::read_link(builds.path().join(consts::BUILD_ALIAS)).unwrap();
        assert!(
            own.join(xtask::lease::FILE).is_file(),
            "the lane must still build in its own directory"
        );
    }

    /// Scans only lines before `#[cfg(test)]` so test assertions do not trip it.
    #[test]
    fn ci_lane_never_names_host_profile_machinery() {
        let source = fs::read_to_string(workspace_root().join("xtask/src/ci/lane/direct.rs"))
            .expect("direct.rs is readable");
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("direct.rs has a production half before its test module");
        assert!(
            production.contains("fn run(args: &LaneArgs"),
            "the production half must still hold the entrypoint being censused"
        );
        for forbidden in ["CiConfig::load", "CiEnvironment", "KITHARA_CI_HOST_CONFIG"] {
            assert!(
                !production.contains(forbidden),
                "a GitHub container has no host profile, so `ci lane` must never resolve \
                 one; found `{forbidden}` in direct.rs's production code"
            );
        }
    }

    #[test]
    fn declared_lanes_own_target_snapshot_lifecycle_for_both_executors() {
        let root = workspace_root();
        let direct = fs::read_to_string(root.join("xtask/src/ci/lane/direct.rs"))
            .expect("direct lane source is readable");
        let declared = fs::read_to_string(root.join("xtask/src/ci/lane/declared.rs"))
            .expect("declared lane source is readable");
        let production = |source: String| {
            source
                .split("#[cfg(test)]")
                .next()
                .expect("lane source has a production half")
                .to_owned()
        };

        assert!(!production(direct).contains("snapshot::"));
        let declared = production(declared);
        assert!(declared.contains("snapshot::restore_for_lane"));
        assert!(declared.contains("snapshot::publish_for_lane"));
        assert!(declared.contains("could not publish optional target snapshot"));
    }

    #[test]
    fn verdict_runs_through_ci_lane_using_journal_env_without_host_profile() {
        let temp = tempfile::tempdir().expect("create fixture workspace");
        let (ctx, _) = trivial_lane(temp.path());
        let reports = temp.path().join(consts::REPORT_DIR);
        fs::create_dir_all(&reports).expect("create junit directory");
        fs::write(
            reports.join("apple-test.xml"),
            r#"<testsuites><testsuite name="suite"><testcase classname="suite" name="pass" time="0.1"/></testsuite></testsuites>"#,
        )
        .expect("write junit fixture");
        let journal = temp.path().join("persistent/verdict/journal.json");
        let journal_str = journal.to_str().expect("UTF-8 journal path");

        run_in(
            &LaneArgs {
                lane: "verdict".to_owned(),
                kind: PipelineKind::Main,
                narrow: None,
            },
            &ctx,
            &environment(&[
                ("KITHARA_VERDICT_JOURNAL", journal_str),
                ("CI_COMMIT_SHA", "deadbeef"),
            ]),
        )
        .expect("main verdict records into the executor journal without a host profile");
        assert!(journal.is_file(), "main verdict wrote the journal file");

        run_in(
            &LaneArgs {
                lane: "verdict".to_owned(),
                kind: PipelineKind::Quarantine,
                narrow: None,
            },
            &ctx,
            &environment(&[
                ("KITHARA_VERDICT_JOURNAL", journal_str),
                ("CI_MERGE_REQUEST_DIFF_BASE_SHA", "deadbeef"),
            ]),
        )
        .expect("quarantine verdict checks against the recorded journal");
    }
}
