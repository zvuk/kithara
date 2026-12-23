use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, bail};
use kithara_devtools::{
    common::{project::ProjectConfig, tools::ToolsConfig},
    test::selects_any_lane,
};
use toml::Value;
use tracing::warn;

use super::{bench, nextest, tools::Tool};
use crate::{
    ci::{
        cache::snapshot, config::CiPins, environment::CacheTrust, partial, process::Process,
        run::PipelineKind,
    },
    config::{AfterDraft, CiLaneConfig, CiLaneStep},
    consts,
};

/// Run a lane declared in `.config/xtask.toml`. Checks skipped pipeline
/// kinds, platform, tools, and readiness before running commands. Steps that
/// check rebuilds repeat as build-only.
///
/// Parameterized lanes need no Rust function. Functions remain only for logic
/// parameters cannot express.
pub(crate) fn run(
    process: &Process,
    lane: &CiLaneConfig,
    pins: &CiPins,
    tools: &ToolsConfig,
    kind: PipelineKind,
    narrow: Option<&str>,
) -> Result<()> {
    let share = share_flag(lane, kind);
    let kind = kind_name(kind);
    admit(lane, &kind, narrow)?;
    if !lane.os.is_empty() {
        process.require_os(&lane.os, &lane.label)?;
    }
    let required: Vec<&str> = lane
        .tools
        .iter()
        .filter(|role| ![Tool::Nextest.name(), Tool::Samply.name()].contains(&role.as_str()))
        .map(|role| tools.program(role))
        .collect();
    if !required.is_empty() {
        process.require_tools(&required)?;
    }
    if lane.tools.iter().any(|tool| tool == "cargo") {
        super::ensure_nightly(process, &pins.nightly_toolchain)?;
    }
    if !lane.left_behind.is_empty() {
        process.require_left_behind(&lane.left_behind, &lane.left_behind_by)?;
    }
    for check in &lane.checks {
        let args: Vec<&str> = check.args.iter().map(String::as_str).collect();
        process.run(
            tools.program(&check.tool),
            &args,
            &format!("check {}", check.tool),
        )?;
    }
    let nextest_bin = if lane.tools.iter().any(|role| role == Tool::Nextest.name()) {
        nextest::prepare(process, pins, tools.program("cargo"))?
    } else {
        None
    };
    let samply_bin = if lane.tools.iter().any(|role| role == Tool::Samply.name()) {
        super::tools::prepare(process, pins, tools.program("cargo"), Tool::Samply)?
    } else {
        None
    };
    let reviewed = Value::try_from(pins).context("render the reviewed CI pins")?;
    let target_snapshot_to_publish = if process.is_recording() {
        None
    } else {
        lane.target_snapshot
            .as_deref()
            .map(|key| restore_target_layer(process, tools, key))
            .transpose()?
    };
    if !process.is_recording() {
        restore_source_layer(process, tools);
    }
    // Source publication does not depend on validation succeeding.
    if !process.is_recording() && lane.publishes_sources {
        publish_source_layer(process, tools, &kind)?;
    }
    for step in &lane.steps {
        let role = step.program.as_deref().unwrap_or(&lane.program);
        let program = if role == consts::SELF_PROGRAM {
            env::current_exe()
                .context("locating the running xtask executable")?
                .into_os_string()
        } else {
            OsString::from(tools.program(role))
        };
        let declared = step.args_in(&kind);
        let mut args = declared
            .iter()
            .map(|arg| resolve(arg, process, &reviewed))
            .collect::<Result<Vec<_>>>()?;
        if let Some(request) = step.suite_request(lane, declared) {
            let at = declared.len() - request.len();
            if let Some(filterset) = narrow {
                args.insert(at, format!("--narrow={filterset}"));
            }
            if let Some(flag) = share {
                args.insert(at, flag.to_owned());
            }
        } else if let Some(filterset) = narrow
            && step.miri_request(lane, declared).is_some()
        {
            args.extend(["-E".to_owned(), filterset.to_owned()]);
        }
        let vars = step_vars(step, process, &reviewed)?;
        let mut command = process.command(&program);
        command.args(&args).envs(&vars);
        bench::prepare(
            process,
            pins,
            tools.program("cargo"),
            declared,
            &mut command,
        )?;
        if let Some(bin) = &nextest_bin {
            nextest::prepend(&mut command, bin)?;
        }
        if let Some(bin) = &samply_bin {
            super::tools::prepend(&mut command, bin)?;
        }
        process.run_command(&mut command, &step.label)?;
        if step.rebuild_check {
            rebuild_check(
                process,
                &program,
                &args,
                &vars,
                &step.label,
                nextest_bin.as_deref(),
            )?;
        }
    }
    if let Some(fingerprint) = target_snapshot_to_publish.flatten() {
        publish_target_layer(process, tools, &fingerprint)?;
    }
    Ok(())
}

/// Whether the lane has work to run in `kind`. Skips suites with empty draft
/// scope in `pr_tests` or suites finished during a passed draft. Empty lanes
/// skip building too.
pub(crate) fn runs_anything(
    lane: &CiLaneConfig,
    kind: PipelineKind,
    narrow: Option<&str>,
    root: &Path,
    project: &ProjectConfig,
    pr_tests: Option<&str>,
) -> Result<bool> {
    let share = share_flag(lane, kind);
    let kind = kind_name(kind);
    admit(lane, &kind, narrow)?;
    for step in &lane.steps {
        let Some(request) = step.suite_request(lane, step.args_in(&kind)) else {
            return Ok(true);
        };
        let request: Vec<String> = share
            .map(str::to_owned)
            .into_iter()
            .chain(request.iter().cloned())
            .collect();
        if selects_any_lane(root, project, &request, pr_tests)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Draft scope fraction for the lane's suites. Runs that scope in a draft,
/// or the remainder after a passed draft on the same merge.
fn share_flag(lane: &CiLaneConfig, kind: PipelineKind) -> Option<&'static str> {
    match kind {
        PipelineKind::Branch => Some(consts::DRAFT_FLAG),
        PipelineKind::Quarantine
            if partial::follows_draft() && lane.after_draft() == AfterDraft::Rest =>
        {
            Some(consts::REST_OF_DRAFT_FLAG)
        }
        _ => None,
    }
}

/// Refuses what the lane declines before anything runs: a pipeline kind it
/// declines, or a filterset it has no test suite to narrow.
fn admit(lane: &CiLaneConfig, kind: &str, narrow: Option<&str>) -> Result<()> {
    if let Some(reason) = lane.kinds_refused.get(kind) {
        bail!("{reason}");
    }
    let mut has_suite = false;
    for step in &lane.steps {
        let args = step.args_in(kind);
        has_suite |= step.suite_request(lane, args).is_some();
        if let Some(request) = step.miri_request(lane, args) {
            has_suite = true;
            if narrow.is_some() && !request.is_empty() {
                bail!(
                    "lane `{}` cannot narrow a Miri step with existing arguments",
                    lane.label
                );
            }
        }
    }
    if narrow.is_some() && !has_suite {
        bail!(
            "lane `{}` runs no test suite a filterset could narrow",
            lane.label
        );
    }
    Ok(())
}

/// Repeats the step build-only in the same directory to show why Cargo rebuilds
/// each unit. Omits the timings report so a no-op build does not overwrite it.
fn rebuild_check(
    process: &Process,
    program: &OsStr,
    args: &[String],
    vars: &BTreeMap<String, String>,
    label: &str,
    nextest_bin: Option<&Path>,
) -> Result<()> {
    let repeat = args
        .iter()
        .map(String::as_str)
        .filter(|arg| !arg.starts_with("--timings"))
        .chain(consts::REBUILD_CHECK_ARGS);
    let label = format!("{label} rebuild check");
    let mut command = process.command(program);
    command.args(repeat).envs(vars);
    if let Some(bin) = nextest_bin {
        nextest::prepend(&mut command, bin)?;
    }
    let transcript = process.transcript(&mut command, &label)?;
    let rebuilt = rebuilt(&transcript);
    if !rebuilt.is_empty() {
        bail!(
            "{label}: the next job of this commit would build again:\n{}",
            rebuilt.join("\n")
        );
    }
    Ok(())
}

/// Cargo's status lines for units it would build: `Dirty` says why, and
/// `Compiling` also names a unit it never built.
fn rebuilt(transcript: &str) -> Vec<&str> {
    transcript
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("Dirty ") || line.starts_with("Compiling "))
        .collect()
}

/// Put the lane's compiled artifacts in place, and say what that cost.
///
/// A fingerprint comes back when nothing was restored: that is the lane which
/// has to publish its own artifacts once the steps pass.
pub(super) fn restore_target_layer(
    process: &Process,
    tools: &ToolsConfig,
    key: &str,
) -> Result<Option<String>> {
    let rc = process.resolve_program(tools.program("rc"))?;
    let cargo_home = process
        .cargo_home()
        .context("prepared CI environment has no CARGO_HOME")?;
    let started = Instant::now();
    let outcome =
        snapshot::restore_for_lane(key, &process.target_dir(), process.root(), &cargo_home, &rc);
    let took = format!("{:.1} s", started.elapsed().as_secs_f64());
    match &outcome {
        Ok(None) => {
            process.note_cache(
                "target snapshot",
                "reused",
                format!("{key} ready in {took}"),
            );
        }
        Ok(Some(fingerprint)) => {
            process.note_cache(
                "target snapshot",
                "miss",
                format!(
                    "no object for {fingerprint}; this lane will publish one (asked in {took})"
                ),
            );
        }
        Err(error) => {
            process.note_cache("target snapshot", "unavailable", format!("{error}"));
        }
    }
    outcome
}

/// Publish the outputs of a successful lane in its own credential scope.
pub(super) fn publish_target_layer(
    process: &Process,
    tools: &ToolsConfig,
    fingerprint: &str,
) -> Result<()> {
    let rc = process.resolve_program(tools.program("rc"))?;
    let started = Instant::now();
    let published = snapshot::publish_for_lane(&process.target_dir(), fingerprint, &rc);
    let took = format!("{:.1} s", started.elapsed().as_secs_f64());
    match published {
        Ok(()) => process.note_cache(
            "target snapshot",
            "published",
            format!("{fingerprint} in {took}"),
        ),
        Err(error) => {
            process.note_cache("target snapshot", "publish failed", format!("{error}"));
            warn!(%error, %fingerprint, "could not publish optional target snapshot");
        }
    }
    Ok(())
}

fn kind_name(kind: PipelineKind) -> String {
    kind.name().to_owned()
}

/// Put the dependency sources in place before the lane's first Cargo command.
///
/// A failed restore stays non-fatal because the cache only accelerates fetching.
/// Missing `Cargo.lock` objects are normal and log quietly; only query errors
/// warn.
fn restore_source_layer(process: &Process, tools: &ToolsConfig) {
    let (cargo_home, rc) = match source_layer_access(process, tools) {
        Ok(access) => access,
        Err(error) => {
            process.note_cache("dependency sources", "unavailable", format!("{error:#}"));
            warn!(%error, "could not access the dependency source cache");
            return;
        }
    };
    let started = Instant::now();
    let outcome =
        snapshot::restore_sources(process.root(), &cargo_home, &process.target_dir(), &rc);
    let took = format!("{:.1} s", started.elapsed().as_secs_f64());
    match outcome {
        Ok(snapshot::Restored::AlreadyPresent) => {
            process.note_cache(
                "dependency sources",
                "reused",
                format!("already in place for this lock file, checked in {took}"),
            );
        }
        Ok(snapshot::Restored::Absent) => {
            process.note_cache(
                "dependency sources",
                "miss",
                format!("no layer for this lock file yet; the lane will fetch (asked in {took})"),
            );
        }
        Ok(snapshot::Restored::Layer(object)) => {
            process.note_cache(
                "dependency sources",
                "restored",
                format!("{object} in {took}"),
            );
        }
        Err(error) => {
            process.note_cache("dependency sources", "unavailable", format!("{error}"));
            warn!(%error, "could not restore the dependency sources");
        }
    }
}

/// Publish fetched sources from Review/Trusted main jobs into their own bucket.
/// Missing local prerequisites remain nonfatal; a tried publication must succeed.
fn publish_source_layer(process: &Process, tools: &ToolsConfig, kind: &str) -> Result<()> {
    let trust = CacheTrust::read(&|name| process.environment_var(name))?;
    let context = format!("kind={kind} trust={}", trust.as_str());
    if !is_source_publisher(kind, trust) {
        process.note_cache(
            "dependency sources",
            "skipped",
            format!("{context}; reason=publication requires main with review/trusted trust"),
        );
        return Ok(());
    }
    let (cargo_home, rc) = match source_layer_access(process, tools) {
        Ok(access) => access,
        Err(error) => {
            process.note_cache(
                "dependency sources",
                "unavailable",
                format!("{context}; reason={error:#}"),
            );
            return Ok(());
        }
    };
    let started = Instant::now();
    // The publisher owns signal handling until its private Cargo home is removed.
    let mut command =
        process.command(env::current_exe().context("resolve source publisher executable")?);
    command
        .args(["ci", "cache", "snapshot", "publish-sources", "--cargo-home"])
        .arg(&cargo_home)
        .arg("--build")
        .arg(process.target_dir())
        .arg("--rc")
        .arg(&rc);
    let published = process
        .run_command(&mut command, "publish dependency sources")
        .context("publish the dependency sources");
    let took = format!("{:.1} s", started.elapsed().as_secs_f64());
    match &published {
        Ok(()) => {
            process.note_cache(
                "dependency sources",
                "published",
                format!("{context}; in {took}"),
            );
        }
        Err(error) => {
            process.note_cache(
                "dependency sources",
                "publish failed",
                format!("{context}; {error:#}"),
            );
        }
    }
    published
}

fn is_source_publisher(kind: &str, trust: CacheTrust) -> bool {
    kind == PipelineKind::Main.name() && matches!(trust, CacheTrust::Review | CacheTrust::Trusted)
}

fn source_layer_access(process: &Process, tools: &ToolsConfig) -> Result<(PathBuf, PathBuf)> {
    let cargo_home = process.cargo_home().context("CARGO_HOME is unavailable")?;
    let rc = process.resolve_program(tools.program("rc"))?;
    Ok((cargo_home, rc))
}

/// Fill in the things a lane cannot spell for itself: where the checkout is
/// and what a reviewed pin holds now.
pub(crate) fn resolve(value: &str, process: &Process, pins: &Value) -> Result<String> {
    let mut filled = value.replace(
        consts::ROOT_PLACEHOLDER,
        &process.root().display().to_string(),
    );
    while let Some(start) = filled.find(consts::PIN_PREFIX) {
        let tail = &filled[start + consts::PIN_PREFIX.len()..];
        let end = tail.find('}').with_context(|| {
            format!(
                "{PIN_PREFIX} is unclosed in `{value}`",
                PIN_PREFIX = consts::PIN_PREFIX
            )
        })?;
        let replacement = pin(pins, &tail[..end])?;
        filled.replace_range(start..=start + consts::PIN_PREFIX.len() + end, &replacement);
    }
    Ok(filled)
}

/// The step's own variables, resolved against the checkout and the pins.
pub(crate) fn step_vars(
    step: &CiLaneStep,
    process: &Process,
    pins: &Value,
) -> Result<BTreeMap<String, String>> {
    step.env
        .iter()
        .map(|(key, value)| Ok((key.clone(), resolve(value, process, pins)?)))
        .collect()
}

/// Pins are reviewed data, so lanes name them instead of referencing fields.
/// Adding a pin takes one line in `.config/ci-pins.toml`.
fn pin(pins: &Value, key: &str) -> Result<String> {
    match pins.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(other) => bail!(
            "pin {key} is {} rather than a version string",
            other.type_str()
        ),
        None => bail!("{key} is not a pin in .config/ci-pins.toml"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::{
        config::fixture,
        environment::CacheTrust,
        process::{Recording, Step},
    };

    /// A lane whose one step runs the suite and leaves its hang dumps under
    /// the checkout.
    fn suite_lane() -> CiLaneConfig {
        CiLaneConfig {
            label: "fixture".to_owned(),
            program: "just".to_owned(),
            steps: vec![CiLaneStep {
                args: vec!["test".to_owned(), "run".to_owned()],
                label: "suite".to_owned(),
                env: BTreeMap::from([(
                    "KITHARA_HANG_DUMP_DIR".to_owned(),
                    "{root}/target/hang".to_owned(),
                )]),
                ..CiLaneStep::default()
            }],
            ..CiLaneConfig::default()
        }
    }

    /// The steps a lane asks for, recorded against a checkout at `/checkout`.
    fn recorded(lane: &CiLaneConfig) -> Vec<Step> {
        recorded_narrowed(lane, None).unwrap()
    }

    /// The steps a lane asks for when its suite is narrowed to `narrow`.
    fn recorded_narrowed(lane: &CiLaneConfig, narrow: Option<&str>) -> Result<Vec<Step>> {
        recorded_in(lane, PipelineKind::Main, narrow)
    }

    /// The steps a lane asks for in a `kind` pipeline.
    fn recorded_in(
        lane: &CiLaneConfig,
        kind: PipelineKind,
        narrow: Option<&str>,
    ) -> Result<Vec<Step>> {
        let process = Process::recording(Path::new("/checkout"), Recording::default());
        run(
            &process,
            lane,
            &fixture().pins,
            &ToolsConfig::default(),
            kind,
            narrow,
        )?;
        Ok(process.recorded().unwrap().steps().to_vec())
    }

    /// A step that is not the suite, run beside it.
    fn formatting_step() -> CiLaneStep {
        CiLaneStep {
            args: vec!["fmt".to_owned()],
            label: "fmt".to_owned(),
            program: Some("cargo".to_owned()),
            ..CiLaneStep::default()
        }
    }

    #[test]
    fn a_miri_lane_with_a_legacy_selection_refuses_an_extra_filter() {
        let mut lane = suite_lane();
        lane.steps[0].args = ["test", "miri", "-E", "test(existing)"]
            .map(str::to_owned)
            .into();
        lane.steps.extend(suite_lane().steps);

        let error = recorded_narrowed(&lane, Some("test(other)")).unwrap_err();

        assert!(error.to_string().contains("existing arguments"));
    }

    /// A lane with no suite to narrow refuses the filterset before it runs
    /// anything, rather than run whole what was asked to run narrowed.
    #[test]
    fn a_lane_without_a_suite_refuses_a_filterset() {
        let lane = CiLaneConfig {
            label: "fixture".to_owned(),
            program: "just".to_owned(),
            steps: vec![formatting_step()],
            ..CiLaneConfig::default()
        };

        let error = recorded_narrowed(&lane, Some("test(seek)")).expect_err("nothing to narrow");

        assert!(
            error.to_string().contains("runs no test suite"),
            "{error:#}"
        );
    }

    /// A lane build follows one checkout, so Cargo checks mtimes on the step
    /// toolchain. The step builds using only its own variables.
    #[test]
    fn a_step_builds_with_its_own_variables_alone() {
        let steps = recorded(&suite_lane());

        assert_eq!(
            steps[0].env,
            BTreeMap::from([(
                "KITHARA_HANG_DUMP_DIR".to_owned(),
                "/checkout/target/hang".to_owned()
            )])
        );
    }

    #[test]
    fn a_rebuild_is_read_from_cargos_status_lines() {
        let transcript = "       Fresh serde v1.0.0\n       Dirty probe v0.0.0 (/w): the file `src/lib.rs` has changed\n   Compiling probe v0.0.0 (/w)\n     Running `rustc --crate-name probe`\nwarning: Compiling is mentioned, not reported\n";

        assert_eq!(
            rebuilt(transcript),
            [
                "Dirty probe v0.0.0 (/w): the file `src/lib.rs` has changed",
                "Compiling probe v0.0.0 (/w)",
            ]
        );
    }

    #[cfg(unix)]
    fn nextest_fixture() -> (tempfile::TempDir, Process, CiPins, PathBuf) {
        use crate::testing::{install_copy, install_script};

        let directory = tempfile::tempdir().expect("isolated nextest lane");
        let root = directory.path();
        let pins = fixture().pins;
        let version = pins
            .cargo_tool_version("cargo-nextest")
            .expect("nextest pin");
        let cargo_home = root.join("cargo-home");
        let executable = cargo_home
            .join("kithara-nextest")
            .join(CacheTrust::from_environment().expect("CI trust").as_str())
            .join(format!("{}-{}", env::consts::OS, env::consts::ARCH))
            .join(version)
            .join("bin/cargo-nextest");
        std::fs::create_dir_all(executable.parent().expect("binary directory"))
            .expect("create pinned tool cache");
        let inherited = Process::new(root, BTreeMap::new());
        let installed = inherited
            .resolve_program("cargo-nextest")
            .expect("installed nextest");
        install_copy(&installed, &executable);
        let obsolete = root.join("obsolete/bin");
        std::fs::create_dir_all(&obsolete).expect("obsolete PATH directory");
        let shadow = obsolete.join("cargo-nextest");
        install_script(
            &shadow,
            "#!/bin/sh\nprintf '%s\\n' 'cargo-nextest 0.9.140'\n",
        );
        let stale = cargo_home.join("bin/cargo-nextest");
        std::fs::create_dir_all(stale.parent().expect("Cargo-home binary directory"))
            .expect("create stale Cargo-home tools");
        install_copy(&shadow, &stale);
        let path = env::join_paths(
            std::iter::once(obsolete).chain(env::split_paths(&env::var_os("PATH").expect("PATH"))),
        )
        .expect("obsolete inherited PATH");
        let process = Process::new(
            root,
            BTreeMap::from([
                (OsString::from("CARGO_HOME"), cargo_home.into_os_string()),
                (OsString::from("PATH"), path),
            ]),
        );
        (directory, process, pins, executable)
    }

    #[cfg(unix)]
    #[test]
    fn a_lane_without_nextest_never_installs_it() {
        use std::{fs, os::unix::fs::symlink, thread};

        let directory = tempfile::tempdir().expect("isolated shell lane");
        let root = directory.path();
        fs::create_dir(root.join("checkout")).unwrap();
        symlink(root.join("checkout"), root.join("alias")).unwrap();
        let cargo_home = root.join("Cargo cache");
        let process = Process::new(
            &root.join("alias/../alias"),
            BTreeMap::from([("CARGO_HOME".into(), cargo_home.clone().into_os_string())]),
        );
        let tools: ToolsConfig = toml::from_str(&format!(
            "[cargo]\nprogram = {}\n[rc]\nprogram = {}\n",
            Value::String(root.join("missing-cargo").display().to_string()),
            Value::String(root.join("missing-rc").display().to_string()),
        ))
        .unwrap();
        let lane = CiLaneConfig {
            label: "shell fixture".into(),
            program: "sh".into(),
            steps: vec![CiLaneStep {
                args: vec!["-c".into(), "exit 0".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let pins = fixture().pins;
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..2 {
                        run(&process, &lane, &pins, &tools, PipelineKind::Branch, None)
                            .expect("a shell lane needs no Rust test runner");
                    }
                });
            }
        });
        assert!(
            !cargo_home.exists(),
            "shell runs never touch the tool cache"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_lane_rejects_a_corrupt_pinned_cache_before_running_steps() {
        let (directory, process, pins, executable) = nextest_fixture();
        let corrupt = "#!/bin/sh\nprintf '%s\\n' 'cargo-nextest 0.9.140'\n";
        crate::testing::install_script(&executable, corrupt);
        let marker = directory.path().join("step-ran");
        let lane = CiLaneConfig {
            label: "corrupt cache fixture".to_owned(),
            tools: vec!["cargo-nextest".to_owned()],
            program: "touch".to_owned(),
            steps: vec![CiLaneStep {
                args: vec![marker.display().to_string()],
                label: "must not execute".to_owned(),
                ..CiLaneStep::default()
            }],
            ..CiLaneConfig::default()
        };
        let error = run(
            &process,
            &lane,
            &pins,
            &ToolsConfig::default(),
            PipelineKind::Branch,
            None,
        )
        .expect_err("a mismatched cached version fails explicitly");
        assert!(error.to_string().contains("version mismatch"), "{error:#}");
        assert!(!marker.exists(), "no lane step runs with a corrupt cache");
        assert_eq!(
            std::fs::read(executable).expect("unchanged corrupt artifact"),
            corrupt.as_bytes()
        );
    }

    #[test]
    fn only_review_and_trusted_main_publish_the_source_layer() {
        for (trust, publishes) in [
            (CacheTrust::Quarantine, false),
            (CacheTrust::Review, true),
            (CacheTrust::Trusted, true),
        ] {
            assert_eq!(
                is_source_publisher(PipelineKind::Main.name(), trust),
                publishes
            );
            for kind in [
                PipelineKind::Branch,
                PipelineKind::MergeRequest,
                PipelineKind::Quarantine,
            ] {
                assert!(!is_source_publisher(kind.name(), trust));
            }
        }
    }
}
