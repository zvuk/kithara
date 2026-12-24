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

use super::{NarrowOrigin, bench, nextest, tools::Tool};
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
    narrow: Option<(&str, NarrowOrigin)>,
) -> Result<()> {
    let share = share_flag(lane, kind)?;
    let execution_only = lane.affected_tests
        && matches!(kind, PipelineKind::MergeRequest | PipelineKind::Quarantine);
    let kind = kind_name(kind);
    admit(lane, &kind, narrow.map(|(filter, _)| filter))?;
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
    let nextest_bin = if lane.tools.iter().any(|tool| tool == Tool::Nextest.name()) {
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
    if !process.is_recording() {
        restore_source_layer(process, tools);
    }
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
        select_tests(
            &mut args,
            lane,
            step,
            declared,
            narrow,
            share,
            execution_only,
        );
        let vars = step_vars(step, process, &reviewed)?;
        let mut command = process.command(&program);
        command.args(&args);
        command.envs(&vars);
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
    Ok(())
}

/// Select the lane snapshot outside command recordings.
pub(crate) fn target_snapshot_key<'a>(
    process: &Process,
    lane: &'a CiLaneConfig,
) -> Option<&'a str> {
    (!process.is_recording())
        .then_some(lane.target_snapshot.as_deref())
        .flatten()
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
    let share = share_flag(lane, kind)?;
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

fn select_tests(
    args: &mut Vec<String>,
    lane: &CiLaneConfig,
    step: &CiLaneStep,
    declared: &[String],
    narrow: Option<(&str, NarrowOrigin)>,
    share: Option<&str>,
    execution_only: bool,
) {
    let share = share.filter(|flag| {
        *flag != consts::REST_OF_DRAFT_FLAG || !matches!(narrow, Some((_, NarrowOrigin::Explicit)))
    });
    if let Some(request) = step.suite_request(lane, declared) {
        let at = declared.len() - request.len();
        if let Some((filterset, origin)) = narrow
            && step.suite_execution_request(lane, declared).is_some()
        {
            if execution_only {
                args.insert(at, format!("--execution-filter={filterset}"));
                match origin {
                    NarrowOrigin::Automatic => {
                        args.insert(at, "--filter-origin=automatic".to_owned());
                    }
                    NarrowOrigin::Explicit => {
                        args.insert(at, "--no-tests=fail".to_owned());
                    }
                }
            } else {
                args.insert(at, format!("--narrow={filterset}"));
            }
        }
        if let Some(flag) = share {
            args.insert(at, flag.to_owned());
        }
    } else if let Some((filterset, _)) = narrow
        && step.miri_request(lane, declared).is_some()
    {
        args.extend(["-E".to_owned(), filterset.to_owned()]);
    }
}

/// Draft scope fraction for the lane's suites. Runs that scope in a draft,
/// or the remainder after a passed draft on the same merge.
fn share_flag(lane: &CiLaneConfig, kind: PipelineKind) -> Result<Option<&'static str>> {
    Ok(share_flag_in(
        lane,
        kind,
        partial::current_job_answered()?
            && env::var_os("KITHARA_ONLY").is_none_or(|value| value.is_empty())
            && env::var_os("KITHARA_AFFECTED").is_none_or(|value| value != "all"),
        env::var("KITHARA_CI_PROFILE").as_deref() == Ok("gitlab-only"),
    ))
}

/// Same share as [`share_flag`], from explicit reuse and profile flags.
/// `answered` is true only when this job succeeded in the prior draft.
fn share_flag_in(
    lane: &CiLaneConfig,
    kind: PipelineKind,
    answered: bool,
    gitlab_only: bool,
) -> Option<&'static str> {
    match kind {
        PipelineKind::Branch => Some(consts::DRAFT_FLAG),
        PipelineKind::Quarantine
            if answered && lane.after_draft(gitlab_only) == AfterDraft::Rest =>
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
pub(crate) fn restore_target_layer(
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
pub(crate) fn publish_target_layer(
    process: &Process,
    tools: &ToolsConfig,
    fingerprint: &str,
) -> Result<()> {
    let rc = process.resolve_program(tools.program("rc"))?;
    let started = Instant::now();
    let published =
        snapshot::publish_for_lane(&process.target_dir(), fingerprint, &rc, process.root());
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
        recorded_origin(lane, kind, narrow, NarrowOrigin::Explicit)
    }

    fn recorded_origin(
        lane: &CiLaneConfig,
        kind: PipelineKind,
        narrow: Option<&str>,
        origin: NarrowOrigin,
    ) -> Result<Vec<Step>> {
        let process = Process::recording(Path::new("/checkout"), Recording::default());
        run(
            &process,
            lane,
            &fixture().pins,
            &ToolsConfig::default(),
            kind,
            narrow.map(|filter| (filter, origin)),
        )?;
        Ok(process.recorded().unwrap().steps().to_vec())
    }

    #[test]
    fn cargo_lanes_complete_the_review_pin_before_running_their_steps() {
        let mut lane = suite_lane();
        lane.tools.push("cargo".to_owned());
        let steps = recorded(&lane);
        let install = steps
            .iter()
            .position(|step| {
                step.program == "rustup"
                    && step
                        .args
                        .starts_with(&["toolchain".into(), "install".into()])
            })
            .expect("complete the nightly pin");
        let suite = steps
            .iter()
            .position(|step| step.program == "just")
            .unwrap();
        assert!(install < suite);
        let pin = fixture().pins.nightly_toolchain;
        assert_eq!(steps[install].args[2], pin);
        for part in ["rustfmt", "clippy", "rust-src", "wasm32-unknown-unknown"] {
            assert!(steps[install].args.iter().any(|arg| arg == part));
        }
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

    /// Suite and rebuild share one filter. Compile-only and non-suite steps
    /// stay unfiltered. Rebuild stays compile-only.
    fn assert_narrowed_steps(
        lane: &CiLaneConfig,
        steps: &[Step],
        filter: &str,
        execution_only: bool,
        origin: NarrowOrigin,
    ) {
        for label in lane
            .steps
            .iter()
            .map(|step| step.label.as_str())
            .chain(["suite rebuild check"])
        {
            assert!(
                steps.iter().any(|step| step.label == label),
                "missing {label}"
            );
        }
        for recorded in steps {
            let step = CiLaneStep {
                program: Some(recorded.program.clone()),
                ..CiLaneStep::default()
            };
            let Some(request) = step.suite_request(lane, &recorded.args) else {
                let declared = lane
                    .steps
                    .iter()
                    .find(|step| step.label == recorded.label)
                    .expect("declared non-suite step");
                assert_eq!(
                    recorded.args, declared.args,
                    "non-suite steps stay unchanged"
                );
                continue;
            };
            let compile_only = step.suite_execution_request(lane, &recorded.args).is_none();
            if recorded.label == "build" {
                assert!(compile_only, "compile-only steps stay unfiltered");
                assert_eq!(
                    request.iter().find_map(|arg| arg.strip_prefix("--narrow=")),
                    None
                );
                assert_eq!(
                    request
                        .iter()
                        .find_map(|arg| arg.strip_prefix("--execution-filter=")),
                    None
                );
                assert!(!request.iter().any(|arg| arg == "--filter-origin=automatic"));
                assert!(!request.iter().any(|arg| arg == "--no-tests=fail"));
                continue;
            }
            assert_eq!(compile_only, recorded.label == "suite rebuild check");
            assert_eq!(
                request.iter().find_map(|arg| arg.strip_prefix("--narrow=")),
                (!execution_only).then_some(filter)
            );
            assert_eq!(
                request
                    .iter()
                    .find_map(|arg| arg.strip_prefix("--execution-filter=")),
                execution_only.then_some(filter)
            );
            assert_eq!(
                request.iter().any(|arg| arg == "--filter-origin=automatic"),
                execution_only && origin == NarrowOrigin::Automatic
            );
            assert_eq!(
                request.iter().any(|arg| arg == "--no-tests=fail"),
                execution_only && origin == NarrowOrigin::Explicit
            );
        }
    }

    #[test]
    fn a_narrowed_lane_hands_the_filterset_to_its_suite() {
        let mut lane = suite_lane();
        lane.steps[0].args.push("--timings".to_owned());
        lane.steps[0].rebuild_check = true;
        lane.steps.push(formatting_step());
        let filter = "test(seek)";

        for origin in [NarrowOrigin::Explicit, NarrowOrigin::Automatic] {
            let steps = recorded_origin(&lane, PipelineKind::Main, Some(filter), origin).unwrap();
            assert_narrowed_steps(&lane, &steps, filter, false, origin);
        }

        lane.affected_tests = true;
        lane.steps.push(CiLaneStep {
            args: ["test", "run", "--no-run"].map(str::to_owned).into(),
            label: "build".to_owned(),
            ..CiLaneStep::default()
        });
        for kind in [
            PipelineKind::Main,
            PipelineKind::MergeRequest,
            PipelineKind::Quarantine,
        ] {
            let execution_only =
                matches!(kind, PipelineKind::MergeRequest | PipelineKind::Quarantine);
            for origin in [NarrowOrigin::Explicit, NarrowOrigin::Automatic] {
                let steps = recorded_origin(&lane, kind, Some(filter), origin).unwrap();
                assert_narrowed_steps(&lane, &steps, filter, execution_only, origin);
            }
        }
    }

    #[test]
    fn gitlab_only_ready_reuses_draft_scope_only_with_job_evidence() {
        let mut lane = suite_lane();
        lane.kinds_gitlab = vec!["merge-request".to_owned()];
        lane.kinds_github = vec!["branch".to_owned(), "merge-request".to_owned()];

        assert_eq!(
            share_flag_in(&lane, PipelineKind::Quarantine, true, true),
            Some(consts::REST_OF_DRAFT_FLAG)
        );
        assert_eq!(
            share_flag_in(&lane, PipelineKind::Quarantine, true, false),
            None
        );
        assert_eq!(
            share_flag_in(&lane, PipelineKind::Quarantine, false, true),
            None,
            "a split draft that never ran this GitHub job leaves the full suite"
        );
        assert_eq!(
            share_flag_in(&lane, PipelineKind::MergeRequest, true, true),
            None
        );

        lane.gitlab.skip_draft = true;
        assert_eq!(
            share_flag_in(&lane, PipelineKind::Quarantine, true, true),
            None
        );
    }

    #[test]
    fn explicit_ready_filters_run_without_draft_subtraction() {
        let lane = suite_lane();
        let step = &lane.steps[0];
        for origin in [NarrowOrigin::Explicit, NarrowOrigin::Automatic] {
            let mut args = step.args.clone();
            select_tests(
                &mut args,
                &lane,
                step,
                &step.args,
                Some(("test(absent)", origin)),
                Some(consts::REST_OF_DRAFT_FLAG),
                true,
            );
            assert_eq!(
                args.iter().any(|arg| arg == consts::REST_OF_DRAFT_FLAG),
                origin == NarrowOrigin::Automatic
            );
            assert_eq!(
                args.iter().any(|arg| arg == "--no-tests=fail"),
                origin == NarrowOrigin::Explicit
            );
            assert_eq!(
                args.iter().any(|arg| arg == "--filter-origin=automatic"),
                origin == NarrowOrigin::Automatic
            );
        }
    }

    #[test]
    fn same_profile_ready_reuses_draft_scope_when_the_job_succeeded() {
        let mut lane = suite_lane();
        lane.kinds_gitlab = vec!["branch".to_owned(), "quarantine".to_owned()];

        assert_eq!(
            share_flag_in(&lane, PipelineKind::Quarantine, true, false),
            Some(consts::REST_OF_DRAFT_FLAG)
        );
        assert_eq!(
            share_flag_in(&lane, PipelineKind::Quarantine, false, false),
            None
        );
    }

    /// A branch pipeline is a draft: its suite runs the default branch's
    /// command asking for the draft scope, and nothing else changes.
    #[test]
    fn a_branch_lane_runs_the_main_command_as_a_draft() {
        let mut lane = suite_lane();
        lane.steps[0].args.push("--timings".to_owned());
        lane.steps.push(formatting_step());

        let main = recorded_in(&lane, PipelineKind::Main, None).unwrap();
        let branch = recorded_in(&lane, PipelineKind::Branch, Some("test(seek)")).unwrap();

        let args = |steps: &[Step]| -> Vec<String> {
            steps.iter().map(|step| step.args.join(" ")).collect()
        };
        assert_eq!(args(&main), ["test run --timings", "fmt"]);
        assert_eq!(
            args(&branch),
            ["test run --draft --narrow=test(seek) --timings", "fmt"]
        );
    }

    #[test]
    fn a_miri_lane_hands_one_filter_argument_to_nextest() {
        let mut lane = suite_lane();
        lane.steps[0].args = vec!["test".to_owned(), "miri".to_owned()];
        let filter = "package(kithara-queue) & test(selected)";

        let steps = recorded_narrowed(&lane, Some(filter)).unwrap();

        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].args, ["test", "miri", "-E", filter]);
        assert_eq!(recorded(&lane)[0].args, ["test", "miri"]);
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
        assert_eq!(
            recorded(&lane)[0].args,
            ["test", "miri", "-E", "test(existing)"]
        );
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

    /// Repeats the step build-only with the same variables and Cargo rebuild
    /// reasons in plain text. Omits the timings report so a no-op build cannot
    /// overwrite it.
    #[test]
    fn a_rebuild_check_repeats_its_step_building_only() {
        let mut lane = suite_lane();
        lane.steps[0].args.push("--timings".to_owned());
        lane.steps[0].rebuild_check = true;

        let steps = recorded(&lane);

        let [suite, check] = steps.as_slice() else {
            panic!("the suite and its check: {steps:?}")
        };
        assert_eq!(check.label, "suite rebuild check");
        assert_eq!(
            check.args,
            [
                "test",
                "run",
                "--no-run",
                "--cargo-verbose",
                "--color",
                "never"
            ]
        );
        assert_eq!(check.env, suite.env);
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
    fn a_lane_selects_real_pinned_nextest_over_an_obsolete_step_path() {
        use kithara_devtools::verdict::NotClean;

        let (directory, process, pins, _) = nextest_fixture();
        let root = directory.path();
        let fixture = crate::testing::workspace::root()
            .join("crates/kithara-devtools-test/tests/fixtures/nextest-stress");
        for file in ["Cargo.toml", "stress.rs"] {
            std::fs::copy(fixture.join(file), root.join(file)).expect("copy stress contract");
        }
        std::fs::write(
            root.join("nextest.toml"),
            "[profile.default.junit]\npath = \"junit.xml\"\n",
        )
        .expect("isolated nextest configuration");
        let lane = CiLaneConfig {
            label: "pinned nextest fixture".to_owned(),
            tools: vec!["cargo-nextest".to_owned()],
            program: "cargo-nextest".to_owned(),
            steps: vec![CiLaneStep {
                args: [
                    "nextest",
                    "run",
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
                    "nextest.toml",
                ]
                .map(str::to_owned)
                .to_vec(),
                label: "stress verdict".to_owned(),
                env: BTreeMap::from([
                    (
                        "PATH".to_owned(),
                        process
                            .environment_path("PATH")
                            .expect("PATH")
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    (
                        "CARGO_TARGET_DIR".to_owned(),
                        root.join("build").display().to_string(),
                    ),
                    ("RUSTFLAGS".to_owned(), String::new()),
                    ("CARGO_ENCODED_RUSTFLAGS".to_owned(), String::new()),
                ]),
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
        .expect_err("an earlier stress failure fails the lane");
        assert_eq!(NotClean::report(&error), 100, "{error:#}");
        let xml = std::fs::read_to_string(root.join("target/nextest/default/junit.xml"))
            .expect("real nextest wrote both iterations");
        let cases = kithara_devtools::junit::parse_junit(&xml).expect("actual nextest JUnit");
        let mut iterations = cases
            .iter()
            .map(|case| (case.iteration, case.failed, case.flaky))
            .collect::<Vec<_>>();
        iterations.sort();
        assert_eq!(
            iterations,
            [(Some(0), true, false), (Some(1), false, false)],
            "{xml}"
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

    #[cfg(unix)]
    #[test]
    fn nextest_install_uses_process_scratch_and_releases_build_and_lock() {
        use std::fs;

        use kithara_devtools::lock::FileLock;

        use crate::testing::install_script;

        let (directory, inherited, pins, source) = nextest_fixture();
        let root = directory.path();
        let scratch = root.join("scratch");
        let engine_target = root.join("engine-target");
        fs::create_dir_all(&scratch).expect("process-only scratch");
        fs::create_dir_all(&engine_target).expect("isolated engine target");
        let current_trust = CacheTrust::from_environment().expect("inherited trust");
        let trust = if current_trust.as_str() == "trusted" {
            "quarantine"
        } else {
            "trusted"
        };
        let observed = root.join("install-build.txt");
        let observed_cwd = root.join("install-cwd.txt");
        let installer = root.join("cargo-installer");
        install_script(
            &installer,
            r#"#!/bin/sh
set -eu
test "$1" = install
    while [ "$#" -gt 0 ]; do
        if [ "$1" = --root ]; then
            shift
            install_root=$1
        fi
        shift
    done
    printf '%s\n' "$(cd "$CARGO_TARGET_DIR" && pwd -P)" > "$OBSERVED_BUILD"
    printf '%s\n' "$(pwd -P)" > "$OBSERVED_CWD"
    test -d "$CARGO_TARGET_DIR"
    test "$(pwd -P)" = "$(cd "$CARGO_TARGET_DIR" && pwd -P)"
    test "${RUSTFLAGS+set}" != set
    test "${CARGO_ENCODED_RUSTFLAGS+set}" != set
    test "${RUSTDOCFLAGS+set}" != set
    test "${CARGO_BUILD_TARGET+set}" != set
    touch "$CARGO_TARGET_DIR/temporary-build"
    mkdir -p "$install_root/bin"
    cp "$INSTALL_SOURCE" "$install_root/bin/cargo-nextest"
    exit 0
"#,
        );
        let cargo_home = root.join("cargo-home");
        let process = Process::new(
            root,
            BTreeMap::from([
                (
                    OsString::from("CARGO_HOME"),
                    cargo_home.clone().into_os_string(),
                ),
                (OsString::from("TMPDIR"), scratch.clone().into_os_string()),
                (
                    OsString::from("CARGO_TARGET_DIR"),
                    engine_target.clone().into_os_string(),
                ),
                (OsString::from("KITHARA_CACHE_TRUST"), OsString::from(trust)),
                (
                    OsString::from("PATH"),
                    inherited.environment_var("PATH").expect("inherited PATH"),
                ),
                (
                    OsString::from("OBSERVED_BUILD"),
                    observed.clone().into_os_string(),
                ),
                (
                    OsString::from("OBSERVED_CWD"),
                    observed_cwd.clone().into_os_string(),
                ),
                (OsString::from("INSTALL_SOURCE"), source.into_os_string()),
                (
                    OsString::from("RUSTFLAGS"),
                    OsString::from("--cfg engine_only"),
                ),
                (
                    OsString::from("CARGO_ENCODED_RUSTFLAGS"),
                    OsString::from("--cfg\u{1f}engine_only"),
                ),
                (
                    OsString::from("RUSTDOCFLAGS"),
                    OsString::from("--cfg engine_docs"),
                ),
                (
                    OsString::from("CARGO_BUILD_TARGET"),
                    OsString::from("wasm32-unknown-unknown"),
                ),
            ]),
        );
        let selected =
            nextest::prepare(&process, &pins, installer.to_str().expect("installer path"))
                .expect("install and validate real pinned nextest")
                .expect("a running lane selects its tool");
        let version = pins
            .cargo_tool_version("cargo-nextest")
            .expect("nextest pin");
        let cache = cargo_home.join("kithara-nextest").join(trust).join(format!(
            "{}-{}",
            env::consts::OS,
            env::consts::ARCH
        ));
        assert_eq!(selected, cache.join(version).join("bin"));
        let build = PathBuf::from(fs::read_to_string(observed).expect("observed build").trim());
        let cwd = PathBuf::from(
            fs::read_to_string(observed_cwd)
                .expect("observed install cwd")
                .trim(),
        );
        let physical_scratch = scratch.canonicalize().expect("physical scratch");
        assert_eq!(build.parent(), Some(physical_scratch.as_path()));
        assert_eq!(
            cwd, build,
            "installation runs outside the repository configuration"
        );
        assert!(
            !build.exists(),
            "installation build is removed before the lane runs"
        );
        assert_eq!(
            fs::read_dir(engine_target).expect("engine target").count(),
            0
        );
        assert!(!cache.join(version).join("target").exists());
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(cache.join(format!("{version}.lock")))
            .expect("installer lock");
        FileLock::try_exclusive(lock).expect("per-pin lock released before lane steps");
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
