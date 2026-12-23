use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use kithara_devtools::{
    common::project::TestCommandConfig,
    io::remove_file_if_exists,
    junit::{CaseTiming, parse_junit},
    test::selection_receipt,
};
use tracing::{info, warn};

use super::{environment::process_var, partial, run::PipelineKind};
use crate::{
    config::{AfterDraft, CiProjectConfig},
    consts,
};

struct Common {
    reports: PathBuf,
}

/// The raw report relative to the producer's target. Lanes without a
/// report still leave a failure marker.
pub(crate) fn produced_report(lane: &str) -> Option<&'static str> {
    match lane {
        "apple-test"
        | "apple-net-units"
        | "apple-test-flash-off"
        | "linux-test-simulated-clock"
        | "windows-arm64"
        | "windows-x64" => Some("nextest/ci/junit.xml"),
        "android-test" => Some("android-test/junit.xml"),
        "apple-ios-test" => Some("xcresult/ios-test.junit.xml"),
        "apple-swift-test" => Some("xcresult/swift-test.junit.xml"),
        _ => None,
    }
}

/// Clear job-local staging. The verdict keeps the reports downloaded as needs.
pub(crate) fn clear(root: &Path, lane: &str) -> Result<()> {
    let directory = root.join(consts::REPORT_DIR);
    if lane == "verdict" {
        remove_file_if_exists(&directory.join("verdict.xml"))?;
        remove_file_if_exists(&directory.join("verdict.failed"))?;
    } else if directory.exists() {
        fs::remove_dir_all(&directory)
            .with_context(|| format!("removing {}", directory.display()))?;
    }
    Ok(())
}

pub(crate) fn mark_failed(root: &Path, lane: &str) -> Result<()> {
    let directory = root.join(consts::REPORT_DIR);
    fs::create_dir_all(&directory).with_context(|| format!("creating {}", directory.display()))?;
    let marker = directory.join(format!("{lane}.failed"));
    fs::write(&marker, "").with_context(|| format!("writing {}", marker.display()))
}

/// The caller holds the producer's target through both raw report operations.
pub(crate) fn with_report(
    root: &Path,
    lane: &str,
    raw: &Path,
    dispatch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    remove_file_if_exists(raw)?;
    let outcome = dispatch();
    let staged = stage_report(root, lane, raw);
    if outcome.is_err() {
        if let Err(error) = staged {
            warn!(%error, %lane, "could not collect the failing lane's test report");
        }
        return outcome;
    }
    staged
}

fn stage_report(root: &Path, lane: &str, raw: &Path) -> Result<()> {
    if !raw
        .try_exists()
        .with_context(|| format!("reading {}", raw.display()))?
    {
        return Ok(());
    }
    let directory = root.join(consts::REPORT_DIR);
    fs::create_dir_all(&directory).with_context(|| format!("creating {}", directory.display()))?;
    let to = directory.join(format!("{lane}.xml"));
    fs::copy(raw, &to).with_context(|| format!("copying {} to {}", raw.display(), to.display()))?;
    Ok(())
}
pub(crate) fn lane(
    root: &Path,
    kind: PipelineKind,
    ci: &CiProjectConfig,
    test: &TestCommandConfig,
) -> Result<()> {
    lane_in(root, kind, ci, test, &process_var)
}

pub(crate) fn lane_in(
    root: &Path,
    kind: PipelineKind,
    ci: &CiProjectConfig,
    test: &TestCommandConfig,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<()> {
    let common = Common {
        reports: root.join(consts::REPORT_DIR),
    };
    let jobs = partial::repeated_jobs_in(var)?;
    let required_checks = required_checks(kind, ci, jobs.as_ref(), var)?;
    let part = Part {
        follows_draft: partial::follows_draft_in(var),
        jobs,
        required_checks,
    };
    judge(&common, (kind, &part), ci, test)
}

/// What part of the merge's checks the run repeats.
#[derive(Default)]
struct Part {
    /// It follows its draft's passed run of the same merge.
    follows_draft: bool,
    /// It repeats only these jobs.
    jobs: Option<BTreeSet<String>>,
    /// Checks whose declared `JUnit` reports must be present and non-empty.
    required_checks: BTreeSet<String>,
}

fn env_utf8(name: &str, var: &dyn Fn(&str) -> Option<OsString>) -> Result<Option<String>> {
    var(name)
        .map(|value| {
            value
                .into_string()
                .map_err(|_| anyhow!("{name} is not valid UTF-8"))
        })
        .transpose()
}

fn repeated_checks<'a>(
    ci: &'a CiProjectConfig,
    part_jobs: Option<&BTreeSet<String>>,
) -> Option<BTreeSet<&'a str>> {
    part_jobs.map(|jobs| {
        ci.planning
            .bindings
            .iter()
            .filter(|(entrypoint, _)| {
                entrypoint
                    .split_once("::")
                    .is_some_and(|(_, job)| jobs.contains(job))
            })
            .flat_map(|(_, lanes)| lanes.iter().map(String::as_str))
            .collect()
    })
}

fn required_checks(
    kind: PipelineKind,
    ci: &CiProjectConfig,
    part_jobs: Option<&BTreeSet<String>>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<BTreeSet<String>> {
    let mut checks = BTreeSet::new();
    if let Some(raw) = env_utf8("KITHARA_REQUIRED_CHECKS", var)? {
        for entry in raw
            .split([',', ' ', '\t', '\n', '\r'])
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            checks.insert(entry.to_owned());
        }
    }
    let platforms = env_utf8("KITHARA_PLATFORMS", var)?;
    if matches!(
        kind,
        PipelineKind::Platforms | PipelineKind::Main | PipelineKind::Nightly
    ) && platforms.is_some_and(|platforms| {
        platforms
            .split(',')
            .any(|platform| platform.trim() == "android")
    }) {
        checks.insert("android-test".to_owned());
    }
    if let Some(repeated) = repeated_checks(ci, part_jobs) {
        checks.retain(|check| repeated.contains(check.as_str()));
    }
    Ok(checks)
}

fn declared_reports<'a>(ci: &'a CiProjectConfig, check_id: &str) -> Result<&'a BTreeSet<String>> {
    if let Some(lane) = ci.lanes.get(check_id) {
        let semantics = lane
            .semantics
            .as_ref()
            .with_context(|| format!("required check `{check_id}` is missing CI semantics"))?;
        return Ok(&semantics.reports);
    }
    if let Some(reports) = ci.planning.reports.get(check_id) {
        return Ok(reports);
    }
    bail!("required check `{check_id}` is not declared in ext.ci")
}

fn report_artifact_file(check_id: &str, report_id: &str) -> Result<String> {
    crate::config::validate_report_id(&format!("check `{check_id}` declared report"), report_id)?;
    let Some(stem) = report_id
        .strip_suffix("-junit")
        .filter(|stem| !stem.is_empty())
    else {
        bail!("required check `{check_id}` declares non-JUnit report `{report_id}`");
    };
    let file = format!("{stem}.xml");
    let mut components = Path::new(&file).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(file),
        _ => {
            bail!("required check `{check_id}` resolved report path is not a single file: `{file}`")
        }
    }
}

fn verify_required_reports(
    reports_dir: &Path,
    required: &BTreeSet<String>,
    ci: &CiProjectConfig,
) -> Result<()> {
    for check_id in required {
        let files: Vec<String> = declared_reports(ci, check_id)?
            .iter()
            .map(|report_id| report_artifact_file(check_id, report_id))
            .collect::<Result<_>>()?;
        if files.is_empty() {
            bail!("required check `{check_id}` declares no JUnit report artifacts");
        }
        for file in files {
            let path = reports_dir.join(&file);
            let cases = read_report(&path).with_context(|| {
                format!("missing or unreadable JUnit report for required check `{check_id}`")
            })?;
            if cases.is_empty() {
                bail!("required check `{check_id}` report `{file}` has no test cases");
            }
        }
    }
    Ok(())
}

fn judge(
    common: &Common,
    (kind, part): (PipelineKind, &Part),
    ci: &CiProjectConfig,
    test: &TestCommandConfig,
) -> Result<()> {
    let expected = expected_producers(ci, test, kind, part)?;
    // A repeat of jobs none of which names a test can leave nothing behind
    // when they pass, and that is its verdict.
    if part.jobs.is_some()
        && part.required_checks.is_empty()
        && expected.is_empty()
        && collect(&common.reports)?.is_empty()
        && failed_markers(&common.reports)?.is_empty()
    {
        info!("the repeated jobs passed and reported nothing for the verdict to weigh");
        return Ok(());
    }
    verify_required_reports(&common.reports, &part.required_checks, ci)?;
    check(common, &expected)
}

fn check(common: &Common, expected: &[ExpectedProducer<'_>]) -> Result<()> {
    let jobs = failed_markers(&common.reports)?;
    if !jobs.is_empty() {
        bail!("failed producers: {jobs:?}");
    }
    let empty = no_applicable_suites(&common.reports, expected)?;
    let cases = collect(&common.reports)?;
    if cases.is_empty() && !empty {
        bail!("no JUnit reports for selected jobs");
    }
    for case in cases {
        if case.failing() {
            bail!("failed test in {}: {}", case.suite, case.name);
        }
    }
    Ok(())
}

struct ExpectedProducer<'a> {
    lane: &'a str,
    test_lane: &'a str,
    prefix: Option<&'a str>,
    share: Share,
}

/// How much of a producer's suite the run selects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Share {
    Whole,
    /// A draft's share, which can be nothing.
    Draft,
    /// What a passed draft of the same merge left, which can be nothing and
    /// need not hold the required cases the draft already ran.
    Rest,
}

fn expected_producers<'a>(
    ci: &'a CiProjectConfig,
    test: &'a TestCommandConfig,
    kind: PipelineKind,
    part: &Part,
) -> Result<Vec<ExpectedProducer<'a>>> {
    let repeated = repeated_checks(ci, part.jobs.as_ref());
    let mut producers = Vec::new();
    for (name, lane) in &ci.lanes {
        if !lane
            .kinds_gitlab
            .iter()
            .any(|candidate| candidate == kind.name())
            || repeated
                .as_ref()
                .is_some_and(|lanes| !lanes.contains(name.as_str()))
        {
            continue;
        }
        let share = match kind {
            PipelineKind::Branch => Share::Draft,
            PipelineKind::Quarantine
                if part.follows_draft && lane.after_draft() == AfterDraft::Rest =>
            {
                Share::Rest
            }
            _ => Share::Whole,
        };
        for step in &lane.steps {
            let Some(args) = step.suite_request(lane, step.args_in(kind.name())) else {
                continue;
            };
            let Some((receipt, test_lane)) = selection_receipt(test, args)? else {
                continue;
            };
            let path = format!("{}/{name}.selection.json", consts::REPORT_DIR);
            if receipt != Path::new(&path) || produced_report(name).is_none() {
                bail!(
                    "invalid selection receipt for producer `{name}`: {}",
                    receipt.display()
                );
            }
            producers.push(ExpectedProducer {
                lane: name,
                test_lane,
                prefix: test.required_case_prefixes.get(&path).map(String::as_str),
                share,
            });
        }
    }
    Ok(producers)
}

fn no_applicable_suites(reports: &Path, expected: &[ExpectedProducer<'_>]) -> Result<bool> {
    let mut empty = !expected.is_empty();
    for producer in expected {
        let lane = producer.lane;
        let strict = producer.prefix.is_some();
        let path = reports.join(format!("{lane}.selection.json"));
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let selected: Vec<String> =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let report = reports.join(format!("{lane}.xml"));
        if selected.is_empty() {
            if producer.share == Share::Whole || (strict && report.try_exists()?) {
                bail!("invalid empty selection for producer `{lane}`");
            }
            continue;
        }
        let cases = if strict {
            if selected != [producer.test_lane] {
                bail!("invalid selection for producer `{lane}`: {selected:?}");
            }
            read_report(&report)?
        } else {
            collect(&report)?
        };
        let rest = producer.share == Share::Rest;
        if cases.is_empty() {
            if rest {
                continue;
            }
            bail!("selected producer `{lane}` has no test cases in its JUnit report");
        }
        if let Some(prefix) = producer.prefix {
            if !rest && !cases.iter().any(|case| case.name.starts_with(prefix)) {
                bail!("producer `{lane}` executed no cases starting with `{prefix}`");
            }
            if cases.iter().any(CaseTiming::failing) {
                bail!("producer `{lane}` has a failed test attempt");
            }
        }
        empty = false;
    }
    Ok(empty)
}

/// A lane that failed leaves its name behind, whether it could name a
/// test. `GitLab` hands a job no status for the jobs it needed, so the marker is
/// what carries that across.
fn failed_markers(root: &Path) -> Result<BTreeSet<String>> {
    if !root.exists() {
        return Ok(BTreeSet::new());
    }
    let mut jobs = BTreeSet::new();
    let entries = fs::read_dir(root).with_context(|| format!("reading {}", root.display()))?;
    for entry in entries {
        let path = entry.context("reading a report directory entry")?.path();
        if path.extension().is_some_and(|kind| kind == "failed")
            && let Some(lane) = path.file_stem().and_then(|stem| stem.to_str())
        {
            jobs.insert(lane.to_owned());
        }
    }
    Ok(jobs)
}

fn collect(root: &Path) -> Result<Vec<CaseTiming>> {
    let root_meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("inspecting {}", root.display())),
    };
    if root_meta.file_type().is_symlink() {
        bail!("refusing symlink in reports tree: {}", root.display());
    }
    if root_meta.is_file() {
        return if root.extension().is_some_and(|kind| kind == "xml") {
            read_report(root)
        } else {
            Ok(Vec::new())
        };
    }
    if !root_meta.is_dir() {
        bail!("unsupported non-directory reports path: {}", root.display());
    }
    let mut cases = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let entries = fs::read_dir(&path).with_context(|| format!("reading {}", path.display()))?;
        for entry in entries {
            let entry = entry.context("reading a report directory entry")?;
            let entry_path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("inspecting {}", entry_path.display()))?;
            if file_type.is_symlink() {
                bail!("refusing symlink in reports tree: {}", entry_path.display());
            }
            if file_type.is_dir() {
                stack.push(entry_path);
            } else if file_type.is_file()
                && entry_path.extension().is_some_and(|kind| kind == "xml")
            {
                cases.extend(read_report(&entry_path)?);
            }
        }
    }
    Ok(cases)
}

fn read_report(path: &Path) -> Result<Vec<CaseTiming>> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!(
            "report path {} must be a regular non-symlink file",
            path.display()
        );
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_junit(&text).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(test)]
mod tests {

    use super::*;

    const LEGACY_BRANCH: &[ExpectedProducer<'static>] = &[ExpectedProducer {
        lane: "apple-test",
        test_lane: "workspace",
        prefix: None,
        share: Share::Draft,
    }];
    const APPLE_NET_UNITS: &str = "apple-net-units";

    #[test]
    fn a_lane_that_produced_nothing_publishes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let reports = directory.path().join(consts::REPORT_DIR);
        fs::create_dir_all(&reports).unwrap();
        fs::write(reports.join("apple-test.xml"), "<testsuites/>").unwrap();
        clear(directory.path(), "apple-lint").unwrap();
        assert_eq!(produced_report("apple-lint"), None);
        assert!(!reports.exists());
    }

    #[test]
    fn a_failing_lane_leaves_its_name_even_without_a_report() {
        let directory = tempfile::tempdir().unwrap();
        mark_failed(directory.path(), "web-chromium").unwrap();
        assert_eq!(
            failed_markers(&directory.path().join(consts::REPORT_DIR)).unwrap(),
            BTreeSet::from(["web-chromium".to_owned()])
        );
    }

    /// A draft lane outside the draft scope reports "skipped: not required"
    /// with an empty selection. The verdict counts that as a pass only for the
    /// producer a branch expects.
    #[test]
    fn a_draft_lane_skipped_as_not_required_passes_without_junit() {
        let directory = tempfile::tempdir().unwrap();
        let common = Common {
            reports: directory.path().join(consts::REPORT_DIR),
        };
        fs::create_dir_all(&common.reports).unwrap();
        fs::write(common.reports.join("apple-test.selection.json"), "[]").unwrap();
        check(&common, LEGACY_BRANCH).unwrap();
        assert!(check(&common, &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_producer_never_collects_stale_reports_from_either_slot() {
        use crate::ci::build_dir::{LaneTarget, Target, fixture::git_checkout};

        let checkout = git_checkout(&[]);
        let builds = tempfile::tempdir().unwrap();
        let other = builds.path().join("apple-test-0");
        let own = builds.path().join("apple-net-units-0");
        let report = produced_report(APPLE_NET_UNITS).unwrap();
        for slot in [&other, &own] {
            let path = slot.join(report);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "<testsuites/>").unwrap();
        }
        let root = checkout.path();
        std::os::unix::fs::symlink(&other, root.join("target")).unwrap();

        clear(root, APPLE_NET_UNITS).unwrap();
        mark_failed(root, APPLE_NET_UNITS).unwrap();
        let staged = root.join(consts::REPORT_DIR);
        let marker = staged.join("apple-net-units.failed");
        assert!(marker.is_file());
        assert!(!staged.join("apple-net-units.xml").exists());
        assert!(other.join(report).is_file());
        assert!(own.join(report).is_file());

        clear(root, APPLE_NET_UNITS).unwrap();
        assert!(!marker.exists());
        let target = Target::enter(
            root,
            LaneTarget {
                name: APPLE_NET_UNITS,
                window: consts::DAY,
            },
            &|var| match var {
                "CI" => Some("true".into()),
                "CARGO_TARGET_DIR" => Some(builds.path().as_os_str().to_owned()),
                _ => None,
            },
        )
        .unwrap();
        let Target::Alias { build, .. } = &target else {
            panic!("the CI producer must hold its own slot");
        };
        assert_eq!(build.path(), &own);
        let raw = build.path().join(report);
        let outcome = with_report(root, APPLE_NET_UNITS, &raw, || {
            assert!(!raw.exists());
            bail!("tool preflight failed");
        });
        assert!(outcome.is_err());
        mark_failed(root, APPLE_NET_UNITS).unwrap();

        assert!(marker.is_file());
        assert!(!staged.join("apple-net-units.xml").exists());
        assert!(other.join(report).is_file());
        assert!(!raw.exists());

        clear(root, APPLE_NET_UNITS).unwrap();
        with_report(root, APPLE_NET_UNITS, &raw, || {
            fs::write(
                root.join("target").join(report),
                "<testsuites tests=\"1\"/>",
            )?;
            Ok(())
        })
        .unwrap();
        assert!(!marker.exists());
        assert_eq!(
            fs::read(staged.join("apple-net-units.xml")).unwrap(),
            fs::read(&raw).unwrap()
        );
    }

    #[test]
    fn a_retried_lane_publishes_only_its_current_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let reports = directory.path().join(consts::REPORT_DIR);
        fs::create_dir_all(&reports).unwrap();
        fs::write(reports.join("apple-ios-test.failed"), "").unwrap();
        fs::write(reports.join("apple-lint.failed"), "").unwrap();
        fs::write(reports.join("apple-test.selection.json"), "[]").unwrap();
        fs::write(reports.join("apple-test.xml"), "<testsuites/>").unwrap();

        clear(directory.path(), "apple-ios-test").unwrap();
        let fresh = directory.path().join("target/xcresult/ios-test.junit.xml");
        fs::create_dir_all(fresh.parent().unwrap()).unwrap();
        fs::write(&fresh, "<testsuites tests=\"1\"/>").unwrap();
        stage_report(directory.path(), "apple-ios-test", &fresh).unwrap();

        let mut entries = fs::read_dir(&reports)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(entries, ["apple-ios-test.xml"]);
    }

    #[test]
    fn a_retried_verdict_keeps_downloaded_evidence_but_drops_its_own_marker() {
        let directory = tempfile::tempdir().unwrap();
        let reports = directory.path().join(consts::REPORT_DIR);
        fs::create_dir_all(&reports).unwrap();
        fs::write(reports.join("apple-test.xml"), "<testsuites/>").unwrap();
        fs::write(reports.join("apple-ios-test.failed"), "").unwrap();
        fs::write(reports.join("verdict.failed"), "").unwrap();

        clear(directory.path(), "verdict").unwrap();

        let mut entries = fs::read_dir(&reports)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(entries, ["apple-ios-test.failed", "apple-test.xml"]);
    }

    #[test]
    fn checkout_cleanup_removes_stale_evidence_before_needs_are_downloaded() {
        let directory = tempfile::tempdir().unwrap();
        let reports = directory.path().join(consts::REPORT_DIR);
        fs::create_dir_all(&reports).unwrap();
        fs::write(reports.join("apple-ios-test.failed"), "").unwrap();

        fs::remove_dir_all(directory.path().join(".ci-artifacts")).unwrap();
        fs::create_dir_all(&reports).unwrap();
        fs::write(reports.join("apple-ios-test.xml"), "<testsuites/>").unwrap();
        clear(directory.path(), "verdict").unwrap();

        let entries = fs::read_dir(&reports)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, ["apple-ios-test.xml"]);
    }

    mod selection {
        use std::collections::BTreeMap;

        use tempfile::TempDir;

        use super::*;

        const PASSING: &str = r#"<testsuites><testsuite name="suite"><testcase classname="suite" name="pass" time="0.1"/></testsuite></testsuites>"#;

        fn fixture() -> (TempDir, Common) {
            let directory = tempfile::tempdir().unwrap();
            let common = Common {
                reports: directory.path().join(consts::REPORT_DIR),
            };
            fs::create_dir_all(&common.reports).unwrap();
            (directory, common)
        }

        fn snapshot(common: &Common, selected: bool) {
            fs::write(
                common.reports.join("apple-test.selection.json"),
                serde_json::to_vec(&if selected {
                    vec!["workspace"]
                } else {
                    Vec::new()
                })
                .unwrap(),
            )
            .unwrap();
        }

        #[test]
        fn the_apple_net_producer_requires_a_complete_report() {
            let ci = crate::config::KitharaExt::load(&crate::testing::workspace::root())
                .unwrap()
                .ci;
            ci.validate().unwrap();
            let project = kithara_devtools::common::project::ProjectConfig::load(
                &crate::testing::workspace::root(),
            )
            .unwrap();
            let apple = PASSING.replace("name=\"pass\"", "name=\"backend::apple::tests::pass\"");
            let wrong = format!(
                "<testsuites><testsuite name=\"kithara-net\">{}</testsuite></testsuites>",
                (0..90)
                    .map(|n| format!(
                        "<testcase classname=\"kithara-net\" name=\"generic::{n}\" time=\"0.1\"/>"
                    ))
                    .collect::<String>()
            );
            let skipped = apple.replace("/>", "><skipped/></testcase>");
            let retried = apple.replace("/>", "><flakyFailure/></testcase>");
            let failing = apple.replace("/>", "><failure/></testcase>");
            for kind in [
                PipelineKind::MergeRequest,
                PipelineKind::Quarantine,
                PipelineKind::Platforms,
                PipelineKind::Main,
                PipelineKind::Nightly,
                PipelineKind::Release,
            ] {
                let (directory, common) = fixture();
                snapshot(&common, true);
                fs::write(common.reports.join("apple-test.xml"), PASSING).unwrap();
                let selection = common.reports.join("apple-net-units.selection.json");
                let report = common.reports.join("apple-net-units.xml");
                let marker = common.reports.join("apple-net-units.failed");
                for (selected, xml, failed, passes) in [
                    (None, Some(PASSING), false, false),
                    (Some("{"), Some(PASSING), false, false),
                    (Some(r#"["other"]"#), Some(PASSING), false, false),
                    (Some(r#"["workspace"]"#), None, false, false),
                    (Some(r#"["workspace"]"#), Some("<"), false, false),
                    (
                        Some(r#"["workspace"]"#),
                        Some("<testsuites/>"),
                        false,
                        false,
                    ),
                    (
                        Some(r#"["workspace"]"#),
                        Some(skipped.as_str()),
                        false,
                        false,
                    ),
                    (
                        Some(r#"["workspace"]"#),
                        Some(retried.as_str()),
                        false,
                        false,
                    ),
                    (
                        Some(r#"["workspace"]"#),
                        Some(failing.as_str()),
                        false,
                        false,
                    ),
                    (Some(r#"["workspace"]"#), Some(PASSING), true, false),
                    (Some("[]"), Some(PASSING), false, false),
                    (Some("[]"), None, true, false),
                    (Some("[]"), None, false, false),
                    (Some(r#"["workspace"]"#), Some(wrong.as_str()), false, false),
                    (Some(r#"["workspace"]"#), Some(apple.as_str()), false, true),
                ] {
                    for path in [&selection, &report, &marker] {
                        remove_file_if_exists(path).unwrap();
                    }
                    if let Some(selected) = selected {
                        fs::write(&selection, selected).unwrap();
                    }
                    if let Some(xml) = xml {
                        fs::write(&report, xml).unwrap();
                    }
                    if failed {
                        mark_failed(directory.path(), APPLE_NET_UNITS).unwrap();
                    }
                    let result = judge(&common, (kind, &Part::default()), &ci, &project.test);
                    assert_eq!(
                        result.is_ok(),
                        passes,
                        "{kind:?} {selected:?} {xml:?} {failed}: {result:?}"
                    );
                }
            }
        }

        fn repository() -> (CiProjectConfig, TestCommandConfig) {
            let root = crate::testing::workspace::root();
            let ci = crate::config::KitharaExt::load(&root).unwrap().ci;
            ci.validate().unwrap();
            let project = kithara_devtools::common::project::ProjectConfig::load(&root).unwrap();
            (ci, project.test)
        }

        /// Drafts run no Apple producers; promotion must prove their full scope.
        #[test]
        fn a_ready_run_after_its_draft_still_requires_full_apple_evidence() {
            let (ci, test) = repository();
            let apple = PASSING.replace("name=\"pass\"", "name=\"backend::apple::tests::pass\"");
            let failing = apple.replace("/>", "><failure/></testcase>");
            let after_draft = Part {
                follows_draft: true,
                jobs: None,
                ..Part::default()
            };
            for (part, xml, passes) in [
                (&after_draft, "<testsuites/>", false),
                (&after_draft, PASSING, false),
                (&after_draft, failing.as_str(), false),
                (&after_draft, apple.as_str(), true),
                (&Part::default(), "<testsuites/>", false),
                (&Part::default(), PASSING, false),
            ] {
                let (_directory, common) = fixture();
                snapshot(&common, true);
                fs::write(common.reports.join("apple-test.xml"), PASSING).unwrap();
                fs::write(
                    common.reports.join("apple-net-units.selection.json"),
                    r#"["workspace"]"#,
                )
                .unwrap();
                fs::write(common.reports.join("apple-net-units.xml"), xml).unwrap();
                let result = judge(&common, (PipelineKind::Quarantine, part), &ci, &test);
                assert_eq!(
                    result.is_ok(),
                    passes,
                    "{}: {xml}: {result:?}",
                    part.follows_draft
                );
            }
        }

        /// A run that repeats some jobs expects reports from those alone, and
        /// a repeat whose jobs name no test passes on nothing.
        #[test]
        fn a_repeat_of_failed_jobs_expects_only_their_reports() {
            let (ci, test) = repository();
            let repeat = |jobs: &[&str]| Part {
                follows_draft: false,
                jobs: Some(jobs.iter().map(|job| (*job).to_owned()).collect()),
                ..Part::default()
            };
            for (part, apple_test, passes) in [
                (repeat(&["apple:test", "verdict"]), true, true),
                (repeat(&["linux:lint"]), false, true),
                (Part::default(), true, false),
                (Part::default(), false, false),
            ] {
                let (_directory, common) = fixture();
                if apple_test {
                    snapshot(&common, true);
                    fs::write(common.reports.join("apple-test.xml"), PASSING).unwrap();
                }
                let result = judge(&common, (PipelineKind::Quarantine, &part), &ci, &test);
                assert_eq!(result.is_ok(), passes, "{:?}: {result:?}", part.jobs);
            }
        }

        #[test]
        fn a_selected_producer_requires_its_own_test_cases() {
            for (name, report, passes) in [
                ("apple-test.xml", "", false),
                ("apple-test.xml", "<testsuites/>", false),
                ("unrelated.xml", PASSING, false),
                ("apple-test.xml", PASSING, true),
            ] {
                let (_directory, common) = fixture();
                snapshot(&common, true);
                if !report.is_empty() {
                    fs::write(common.reports.join(name), report).unwrap();
                }
                assert_eq!(
                    check(&common, LEGACY_BRANCH).is_ok(),
                    passes,
                    "{name}: {report}"
                );
            }
        }

        #[test]
        fn a_branch_requires_its_producers_valid_selection() {
            for evidence in [
                None,
                Some(""),
                Some("{"),
                Some("{}"),
                Some("null"),
                Some("[false]"),
                Some("[null]"),
            ] {
                let (_directory, common) = fixture();
                fs::write(common.reports.join("unrelated.selection.json"), "[]").unwrap();
                fs::write(common.reports.join("unrelated.xml"), PASSING).unwrap();
                if let Some(evidence) = evidence {
                    fs::write(common.reports.join("apple-test.selection.json"), evidence).unwrap();
                }
                assert!(
                    check(&common, LEGACY_BRANCH).is_err(),
                    "invalid selection: {evidence:?}"
                );
            }
        }

        #[test]
        fn an_empty_selection_does_not_hide_failures() {
            for (name, contents) in [
                ("apple-test.failed", ""),
                ("unrelated.failed", ""),
                ("apple-test.xml", "not XML"),
                (
                    "apple-test.xml",
                    r#"<testsuites><testsuite name="suite"><testcase classname="suite" name="failure" time="0.1"><failure/></testcase></testsuite></testsuites>"#,
                ),
            ] {
                let (_directory, common) = fixture();
                snapshot(&common, false);
                fs::write(common.reports.join(name), contents).unwrap();
                assert!(check(&common, LEGACY_BRANCH).is_err(), "{name}: {contents}");
            }
        }

        #[test]
        fn a_failed_producer_cannot_excuse_a_selected_missing_report() {
            let (_directory, common) = fixture();
            snapshot(&common, true);
            fs::write(common.reports.join("apple-test.failed"), "").unwrap();
            assert!(check(&common, LEGACY_BRANCH).is_err());
        }

        #[test]
        fn a_producer_failure_blocks_an_empty_selection() {
            let (_directory, common) = fixture();
            snapshot(&common, false);
            check(&common, LEGACY_BRANCH).unwrap();

            fs::write(common.reports.join("apple-test.failed"), "").unwrap();
            let error = check(&common, LEGACY_BRANCH).unwrap_err();
            assert!(
                error.to_string().contains("failed producers"),
                "the producer failed: {error}"
            );
        }

        fn judge_with_env(
            common: &Common,
            kind: PipelineKind,
            part_jobs: Option<BTreeSet<String>>,
            env_pairs: &[(&str, &str)],
        ) -> Result<()> {
            let (ci, test) = repository();
            let env_map: BTreeMap<&str, &str> = env_pairs.iter().copied().collect();
            let var = |key: &str| env_map.get(key).map(OsString::from);
            let required_checks = required_checks(kind, &ci, part_jobs.as_ref(), &var)?;
            let part = Part {
                follows_draft: false,
                jobs: part_jobs,
                required_checks,
            };
            judge(common, (kind, &part), &ci, &test)
        }

        fn seeded_passing(files: &[&str]) -> (TempDir, Common) {
            let (directory, common) = fixture();
            snapshot(&common, true);
            let apple = PASSING.replace("name=\"pass\"", "name=\"backend::apple::tests::pass\"");
            fs::write(common.reports.join("apple-test.xml"), PASSING).unwrap();
            fs::write(
                common.reports.join("apple-net-units.selection.json"),
                r#"["workspace"]"#,
            )
            .unwrap();
            fs::write(common.reports.join("apple-net-units.xml"), apple).unwrap();
            for file in files {
                fs::write(common.reports.join(file), PASSING).unwrap();
            }
            (directory, common)
        }

        #[test]
        fn required_checks_enforce_declared_mobile_junit_reports() {
            let (_dir, common) = seeded_passing(&["android-test.xml"]);
            judge_with_env(
                &common,
                PipelineKind::MergeRequest,
                None,
                &[("KITHARA_REQUIRED_CHECKS", "android-test")],
            )
            .unwrap();

            fs::remove_file(common.reports.join("android-test.xml")).unwrap();
            assert!(
                judge_with_env(
                    &common,
                    PipelineKind::MergeRequest,
                    None,
                    &[("KITHARA_REQUIRED_CHECKS", "android-test")],
                )
                .is_err()
            );

            fs::write(common.reports.join("android-test.xml"), "<testsuites/>").unwrap();
            assert!(
                judge_with_env(
                    &common,
                    PipelineKind::MergeRequest,
                    None,
                    &[("KITHARA_REQUIRED_CHECKS", "android-test")],
                )
                .is_err()
            );

            let (_dir, common) = seeded_passing(&["apple-ios-test.xml", "apple-ios-test-rust.xml"]);
            judge_with_env(
                &common,
                PipelineKind::MergeRequest,
                None,
                &[("KITHARA_REQUIRED_CHECKS", "apple-ios-test")],
            )
            .unwrap();

            fs::remove_file(common.reports.join("apple-ios-test-rust.xml")).unwrap();
            assert!(
                judge_with_env(
                    &common,
                    PipelineKind::MergeRequest,
                    None,
                    &[("KITHARA_REQUIRED_CHECKS", "apple-ios-test")],
                )
                .is_err()
            );

            let (_dir, common) = seeded_passing(&[
                "android-test.xml",
                "apple-ios-test.xml",
                "apple-ios-test-rust.xml",
            ]);
            judge_with_env(
                &common,
                PipelineKind::Quarantine,
                None,
                &[("KITHARA_REQUIRED_CHECKS", "android-test,apple-ios-test")],
            )
            .unwrap();

            fs::remove_file(common.reports.join("apple-ios-test.xml")).unwrap();
            assert!(
                judge_with_env(
                    &common,
                    PipelineKind::Quarantine,
                    None,
                    &[("KITHARA_REQUIRED_CHECKS", "android-test,apple-ios-test")],
                )
                .is_err()
            );
        }

        #[test]
        fn platforms_android_requires_android_report_unless_repeat_omits_it() {
            let (ci, test) = repository();
            let (_dir, common) = seeded_passing(&[]);
            let android_env =
                |key: &str| (key == "KITHARA_PLATFORMS").then(|| OsString::from("android"));
            let full_part = Part {
                follows_draft: false,
                jobs: None,
                required_checks: required_checks(PipelineKind::Platforms, &ci, None, &android_env)
                    .unwrap(),
            };
            assert!(judge(&common, (PipelineKind::Platforms, &full_part), &ci, &test,).is_err());

            fs::write(common.reports.join("android-test.xml"), PASSING).unwrap();
            judge(&common, (PipelineKind::Platforms, &full_part), &ci, &test).unwrap();

            let (_dir, empty_common) = fixture();
            let lint_jobs = Some(BTreeSet::from(["linux:lint".to_owned()]));
            let repeat_lint = Part {
                follows_draft: false,
                jobs: lint_jobs.clone(),
                required_checks: required_checks(
                    PipelineKind::Platforms,
                    &ci,
                    lint_jobs.as_ref(),
                    &android_env,
                )
                .unwrap(),
            };
            judge(
                &empty_common,
                (PipelineKind::Platforms, &repeat_lint),
                &ci,
                &test,
            )
            .unwrap();

            assert!(
                judge_with_env(
                    &common,
                    PipelineKind::MergeRequest,
                    None,
                    &[("KITHARA_REQUIRED_CHECKS", "no-such-check")],
                )
                .is_err()
            );
        }

        #[test]
        fn warm_cache_clears_stale_report_so_failing_mobile_run_cannot_pass() {
            let (ci, test) = repository();
            let root = tempfile::tempdir().unwrap();
            let (_seed_dir, seeded) = seeded_passing(&[]);

            let staged_dir = root.path().join(consts::REPORT_DIR);
            fs::create_dir_all(&staged_dir).unwrap();
            fs::write(staged_dir.join("android-test.xml"), PASSING).unwrap();

            let raw = root
                .path()
                .join("target")
                .join(produced_report("android-test").unwrap());
            fs::create_dir_all(raw.parent().unwrap()).unwrap();
            fs::write(&raw, PASSING).unwrap();

            clear(root.path(), "android-test").unwrap();
            let run_err = with_report(root.path(), "android-test", &raw, || {
                bail!("android job crashed before writing junit")
            })
            .unwrap_err();
            assert!(run_err.to_string().contains("crashed"), "{run_err}");
            assert!(!staged_dir.join("android-test.xml").exists());
            assert!(!raw.exists());

            fs::create_dir_all(&staged_dir).unwrap();
            for name in [
                "apple-test.xml",
                "apple-net-units.selection.json",
                "apple-net-units.xml",
            ] {
                fs::copy(seeded.reports.join(name), staged_dir.join(name)).unwrap();
            }

            let env_var = |key: &str| match key {
                "KITHARA_REQUIRED_CHECKS" => Some(OsString::from("android-test")),
                _ => None,
            };
            let err = lane_in(
                root.path(),
                PipelineKind::MergeRequest,
                &ci,
                &test,
                &env_var,
            )
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("android-test"), "{msg}");
        }

        #[cfg(unix)]
        #[test]
        fn symlinks_in_reports_tree_or_required_files_are_rejected() {
            use std::os::unix::fs::symlink;

            let (ci, _) = repository();
            let temp = tempfile::tempdir().unwrap();
            let outside = temp.path().join("outside.xml");
            fs::write(&outside, PASSING).unwrap();

            let reports = temp.path().join("reports");
            fs::create_dir_all(&reports).unwrap();
            let linked_required = reports.join("android-test.xml");
            symlink(&outside, &linked_required).unwrap();

            let required = BTreeSet::from(["android-test".to_owned()]);
            let err = verify_required_reports(&reports, &required, &ci).unwrap_err();
            assert!(format!("{err:#}").contains("non-symlink"), "{err:#}");

            let collect_err = collect(&reports).unwrap_err();
            assert!(collect_err.to_string().contains("symlink"), "{collect_err}");

            let linked_root = temp.path().join("reports-link");
            symlink(&outside, &linked_root).unwrap();
            assert!(collect(&linked_root).is_err());
        }

        #[test]
        fn report_artifact_file_and_verify_required_reports_fail_closed() {
            let (ci, _) = repository();
            assert_eq!(
                report_artifact_file("windows-arm64", "windows-arm64-junit").unwrap(),
                "windows-arm64.xml"
            );
            assert_eq!(
                report_artifact_file("windows-x64", "windows-x64-junit").unwrap(),
                "windows-x64.xml"
            );
            assert!(report_artifact_file("windows", "cache-evidence").is_err());
            assert!(report_artifact_file("evil", "../escape-junit").is_err());

            let temp = tempfile::tempdir().unwrap();
            let required = BTreeSet::from(["windows".to_owned()]);
            let err = verify_required_reports(temp.path(), &required, &ci).unwrap_err();
            assert!(
                err.to_string()
                    .contains("non-JUnit report `cache-evidence`"),
                "{err}"
            );
        }

        #[test]
        fn required_checks_unions_explicit_checks_with_platforms_android_and_filters_repeats() {
            let (_dir, common) = seeded_passing(&["apple-ios-test.xml", "apple-ios-test-rust.xml"]);
            let err = judge_with_env(
                &common,
                PipelineKind::Platforms,
                None,
                &[
                    ("KITHARA_REQUIRED_CHECKS", "apple-ios-test"),
                    ("KITHARA_PLATFORMS", "android"),
                ],
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("android-test"), "{err:#}");

            fs::write(common.reports.join("android-test.xml"), PASSING).unwrap();
            judge_with_env(
                &common,
                PipelineKind::Platforms,
                None,
                &[
                    ("KITHARA_REQUIRED_CHECKS", "apple-ios-test"),
                    ("KITHARA_PLATFORMS", "android"),
                ],
            )
            .unwrap();

            let (_dir, empty_common) = fixture();
            judge_with_env(
                &empty_common,
                PipelineKind::Quarantine,
                Some(BTreeSet::from(["linux:lint".to_owned()])),
                &[("KITHARA_REQUIRED_CHECKS", "android-test")],
            )
            .unwrap();

            let (_dir, android_only) = seeded_passing(&["android-test.xml"]);
            judge_with_env(
                &android_only,
                PipelineKind::Quarantine,
                Some(BTreeSet::from(["android:test".to_owned()])),
                &[("KITHARA_REQUIRED_CHECKS", "android-test,apple-ios-test")],
            )
            .unwrap();
        }

        #[cfg(unix)]
        #[test]
        fn non_utf8_verdict_env_vars_fail_closed() {
            use std::os::unix::ffi::OsStringExt;

            let (ci, test) = repository();
            let temp = tempfile::tempdir().unwrap();

            for key in [
                "KITHARA_REQUIRED_CHECKS",
                "KITHARA_PLATFORMS",
                consts::QUARANTINE_JOBS_ENV,
            ] {
                let bad_var = |asked: &str| (asked == key).then(|| OsString::from_vec(vec![0xff]));
                let err = lane_in(
                    temp.path(),
                    PipelineKind::MergeRequest,
                    &ci,
                    &test,
                    &bad_var,
                )
                .unwrap_err();
                assert!(err.to_string().contains("UTF-8"), "{key}: {err}");
            }
        }
    }
}
