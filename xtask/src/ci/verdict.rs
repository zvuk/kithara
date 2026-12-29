use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use kithara_devtools::{
    common::project::TestCommandConfig,
    io::remove_file_if_exists,
    junit::{CaseTiming, parse_junit},
    lock::{FileLock, Wait},
    publication::replace_file,
    test::selection_receipt,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::{environment::process_var, lane::plan::admission_variable, partial, run::PipelineKind};
use crate::{
    config::{AfterDraft, CiLaneConfig, CiProjectConfig},
    consts,
};

#[derive(Debug, Args)]
pub(crate) struct VerdictArgs {
    #[command(subcommand)]
    command: VerdictCommand,
}

#[derive(Debug, Subcommand)]
enum VerdictCommand {
    Record {
        #[command(flatten)]
        common: Common,
        #[arg(long)]
        sha: String,
    },
    Check {
        #[command(flatten)]
        common: Common,
    },
}

#[derive(Clone, Debug, Args)]
struct Common {
    #[arg(long, default_value = ".ci-artifacts/junit")]
    reports: PathBuf,
    #[arg(long, env = "KITHARA_VERDICT_JOURNAL")]
    journal: PathBuf,
    /// Commit this run is based on.
    /// An explicit value takes precedence over pipeline variables.
    /// When the journal remembers that commit, the report names failures
    /// that the commit already had.
    #[arg(long)]
    base: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Run {
    sha: String,
    tests: BTreeSet<String>,
    jobs: BTreeSet<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    runs: Vec<Run>,
}

struct JournalFile {
    path: PathBuf,
    lock_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JournalAction {
    Record,
    Check,
}

const fn journal_action(kind: PipelineKind) -> JournalAction {
    match kind {
        PipelineKind::Main | PipelineKind::Nightly => JournalAction::Record,
        PipelineKind::Bench
        | PipelineKind::Branch
        | PipelineKind::Platforms
        | PipelineKind::MergeRequest
        | PipelineKind::Quarantine
        | PipelineKind::Weekly
        | PipelineKind::Release => JournalAction::Check,
    }
}

impl JournalFile {
    fn new(path: PathBuf) -> Self {
        let lock_path = path.with_extension("json.lock");
        Self { path, lock_path }
    }

    fn load(&self) -> Result<Journal> {
        let subject = format!("verdict journal {}", self.path.display());
        let _lock = FileLock::shared(self.open_lock()?, &subject)
            .with_context(|| format!("locking {subject} for reading"))?;
        Journal::load(&self.path)
    }

    fn open_lock(&self) -> Result<fs::File> {
        let parent = self
            .lock_path
            .parent()
            .context("verdict journal lock has no parent directory")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("creating verdict directory {}", parent.display()))?;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock_path)
            .with_context(|| format!("opening verdict lock {}", self.lock_path.display()))
    }

    fn update<T>(&self, operation: impl FnOnce(&mut Journal) -> Result<T>) -> Result<T> {
        let subject = format!("verdict journal {}", self.path.display());
        let holder = crate::job::lock_holder();
        let _lock = FileLock::exclusive(
            self.open_lock()?,
            &Wait {
                subject: &subject,
                holder: &holder,
            },
        )
        .with_context(|| format!("locking {subject} for update"))?;
        let mut journal = Journal::load(&self.path)?;
        let output = operation(&mut journal)?;
        journal.store(&self.path)?;
        Ok(output)
    }
}

impl Journal {
    fn jobs(&self) -> BTreeSet<&str> {
        self.runs
            .iter()
            .flat_map(|run| run.jobs.iter().map(String::as_str))
            .collect()
    }

    fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    fn record(&mut self, run: Run) {
        self.runs.retain(|kept| kept.sha != run.sha);
        self.runs.push(run);
        let excess = self.runs.len().saturating_sub(consts::REMEMBERED_RUNS);
        self.runs.drain(..excess);
    }

    fn run_at(&self, sha: &str) -> Option<&Run> {
        self.runs.iter().find(|run| run.sha == sha)
    }

    fn store(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut bytes =
            serde_json::to_vec_pretty(self).context("serializing the verdict journal")?;
        bytes.push(b'\n');
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before Unix epoch")?
            .as_nanos();
        let temporary = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), suffix));
        replace_file(&temporary, path, &bytes)
            .with_context(|| format!("publishing verdict journal {}", path.display()))?;
        sync::directory(path)
    }

    fn tests(&self) -> BTreeSet<&str> {
        self.runs
            .iter()
            .flat_map(|run| run.tests.iter().map(String::as_str))
            .collect()
    }
}

#[cfg(unix)]
mod sync {
    use std::{fs, path::Path};

    use anyhow::{Context, Result};

    pub(super) fn directory(path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .context("verdict journal has no parent directory")?;
        fs::File::open(parent)
            .with_context(|| format!("opening verdict directory {}", parent.display()))?
            .sync_all()
            .with_context(|| format!("syncing verdict directory {}", parent.display()))
    }
}

#[cfg(not(unix))]
mod sync {
    use std::path::Path;

    use anyhow::Result;

    pub(super) fn directory(_path: &Path) -> Result<()> {
        Ok(())
    }
}

fn canonical_id(id: &str, aliases: &BTreeMap<String, String>) -> String {
    aliases
        .iter()
        .filter_map(|(old, new)| {
            id.strip_prefix(old)
                .map(|suffix| (old.len(), format!("{new}{suffix}")))
        })
        .max_by_key(|(prefix_len, _)| *prefix_len)
        .map_or_else(|| id.to_owned(), |(_, canonical)| canonical)
}

fn case_id(case: &CaseTiming, aliases: &BTreeMap<String, String>) -> String {
    canonical_id(&format!("{}::{}", case.suite, case.name), aliases)
}

pub(crate) fn produced_report(lane: &str) -> Option<&'static str> {
    match lane {
        "apple-test"
        | "apple-net-units"
        | "apple-test-flash-off"
        | "linux-test-simulated-clock"
        | "windows-arm64"
        | "windows-x64" => Some("nextest/ci/junit.xml"),
        "deep-rtsan-fast" | "deep-rtsan-file" | "deep-rtsan-hls" => Some("nextest/rtsan/junit.xml"),
        "deep-miri" => Some("nextest/miri/junit.xml"),
        "android-test" => Some("android-test/junit.xml"),
        "apple-ios-test" => Some("xcresult/ios-test.junit.xml"),
        "apple-swift-test" => Some("xcresult/swift-test.junit.xml"),
        _ => None,
    }
}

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

fn journal_path(shared_root: &Path) -> PathBuf {
    shared_root.join("verdict/journal.json")
}

fn pipeline_base(
    kind: Option<PipelineKind>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<String>> {
    let read = |key| Ok(env_utf8(key, var)?.filter(|value| !value.is_empty()));
    match kind {
        Some(PipelineKind::Quarantine | PipelineKind::Branch) => {
            read("KITHARA_QUARANTINE_BASE_SHA")
        }
        Some(PipelineKind::MergeRequest) => read("KITHARA_MERGE_REQUEST_BASE_SHA")?.map_or_else(
            || read("CI_MERGE_REQUEST_DIFF_BASE_SHA"),
            |base| Ok(Some(base)),
        ),
        None => read("CI_MERGE_REQUEST_DIFF_BASE_SHA"),
        _ => Ok(None),
    }
}

fn resolve_journal_path(shared_root: &Path, var: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    var("KITHARA_VERDICT_JOURNAL")
        .filter(|value| !value.is_empty())
        .map_or_else(|| journal_path(shared_root), PathBuf::from)
}

/// `main` and nightly record; all other pipelines compare against the journal.
pub(crate) fn lane(
    root: &Path,
    shared_root: &Path,
    kind: PipelineKind,
    ci: &CiProjectConfig,
    test: &TestCommandConfig,
) -> Result<()> {
    lane_in(root, shared_root, kind, ci, test, &process_var)
}

pub(crate) fn lane_in(
    root: &Path,
    shared_root: &Path,
    kind: PipelineKind,
    ci: &CiProjectConfig,
    test: &TestCommandConfig,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<()> {
    let common = Common {
        reports: root.join(consts::REPORT_DIR),
        journal: resolve_journal_path(shared_root, var),
        base: pipeline_base(Some(kind), var)?,
    };
    let jobs = partial::repeated_jobs_in(var)?;
    let draft_jobs = partial::draft_jobs_in(var)?;
    let required_checks = required_checks(kind, ci, jobs.as_ref(), var)?;
    let part = Part {
        follows_draft: partial::follows_draft_in(var),
        gitlab_only: gitlab_only_in(var)?,
        full_share: full_share_in(var)?,
        jobs,
        draft_jobs,
        required_checks,
    };
    let sha = var("CI_COMMIT_SHA").and_then(|value| value.into_string().ok());
    judge(&common, (kind, &part), ci, test, sha.as_deref())
}

#[derive(Default)]
struct Part {
    follows_draft: bool,
    /// GitLab runs GitHub Draft jobs from the GitHub lane list.
    gitlab_only: bool,
    /// An explicit name or `KITHARA_AFFECTED=all` keeps the whole suite.
    full_share: bool,
    /// It repeats only these jobs.
    jobs: Option<BTreeSet<String>>,
    /// Jobs the prior draft ran with success, when that evidence is known.
    draft_jobs: Option<BTreeSet<String>>,
    /// Checks whose declared `JUnit` reports must be present and non-empty.
    required_checks: BTreeSet<String>,
}

fn gitlab_only_in(var: &dyn Fn(&str) -> Option<OsString>) -> Result<bool> {
    Ok(env_utf8("KITHARA_CI_PROFILE", var)?.as_deref() == Some("gitlab-only"))
}

fn full_share_in(var: &dyn Fn(&str) -> Option<OsString>) -> Result<bool> {
    let only = env_utf8("KITHARA_ONLY", var)?;
    let affected = env_utf8("KITHARA_AFFECTED", var)?;
    Ok(only.is_some_and(|value| !value.is_empty()) || affected.as_deref() == Some("all"))
}

fn lane_runs_on_gitlab(lane: &CiLaneConfig, kind: PipelineKind, gitlab_only: bool) -> bool {
    let name = kind.name();
    lane.kinds_gitlab.iter().any(|candidate| candidate == name)
        || (gitlab_only && lane.gitlab_only_kinds().contains(name))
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

/// Whether a bound GitLab job of `lane` succeeded in the prior draft.
fn lane_answered_by_draft(
    ci: &CiProjectConfig,
    lane: &str,
    draft_jobs: Option<&BTreeSet<String>>,
) -> bool {
    let Some(jobs) = draft_jobs else {
        return false;
    };
    let bound = ci
        .planning
        .bindings
        .iter()
        .filter(|(entrypoint, targets)| {
            entrypoint.starts_with(".gitlab/") && targets.contains(lane)
        })
        .filter_map(|(entrypoint, _)| entrypoint.split_once("::").map(|(_, job)| job))
        .collect::<Vec<_>>();
    !bound.is_empty() && bound.iter().all(|job| jobs.contains(*job))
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
        PipelineKind::Platforms | PipelineKind::Main | PipelineKind::Weekly
    ) && platforms.is_some_and(|platforms| {
        platforms
            .split(',')
            .any(|platform| platform.trim() == "android")
    }) {
        checks.insert("android-test".to_owned());
    }
    if env_utf8("KITHARA_PLAN_VERIFIED", var)?.as_deref() == Some("1")
        && env_utf8("KITHARA_PLAN_GENERATION", var)?
            .is_some_and(|generation| !generation.is_empty())
    {
        for name in ["android-test", "apple-ios-test"] {
            if !declared_reports(ci, name)?.is_empty() {
                require_admitted_report(name, &mut checks, var)?;
            }
        }
    }
    if let Some(repeated) = repeated_checks(ci, part_jobs) {
        checks.retain(|check| repeated.contains(check.as_str()));
    }
    Ok(checks)
}

fn require_admitted_report(
    name: &str,
    checks: &mut BTreeSet<String>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<()> {
    let variable = admission_variable(name);
    match env_utf8(&variable, var)?.as_deref() {
        Some("1") => {
            checks.insert(name.to_owned());
        }
        Some("0") => {}
        Some(_) => bail!("{variable} is not 0 or 1"),
        None => bail!("{variable} is missing"),
    }
    Ok(())
}

fn declared_reports<'a>(ci: &'a CiProjectConfig, check_id: &str) -> Result<&'a BTreeSet<String>> {
    if let Some(lane) = ci.lanes.get(check_id) {
        let semantics = lane
            .semantics
            .as_ref()
            .with_context(|| format!("required check `{check_id}` is missing CI semantics"))?;
        return Ok(&semantics.reports);
    }
    if let Some(extra) = ci
        .planning
        .residuals
        .get(check_id)
        .or_else(|| ci.planning.dedicated.get(check_id))
    {
        return Ok(&extra.semantics.reports);
    }
    bail!("required check `{check_id}` is not declared in ext.ci")
}

pub(super) fn report_artifact_file(check_id: &str, report_id: &str) -> Result<String> {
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
    sha: Option<&str>,
) -> Result<()> {
    let expected = expected_producers(ci, test, kind, part)?;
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
    let aliases = &ci.verdict.id_aliases;
    match journal_action(kind) {
        JournalAction::Record => {
            let sha = sha.context("CI_COMMIT_SHA names the run being recorded")?;
            record(common, sha, aliases, &expected)
        }
        JournalAction::Check => check(common, aliases, &expected),
    }
}

pub(crate) fn run(args: &VerdictArgs) -> Result<()> {
    let aliases = BTreeMap::new();
    match &args.command {
        VerdictCommand::Record { common, sha } => record(common, sha, &aliases, &[]),
        VerdictCommand::Check { common } => {
            let mut common = common.clone();
            if common.base.is_none() {
                let kind = env_utf8("KITHARA_PIPELINE_KIND", &process_var)?
                    .filter(|value| !value.is_empty())
                    .map(|value| PipelineKind::from_str(&value, true).map_err(anyhow::Error::msg))
                    .transpose()?;
                common.base = pipeline_base(kind, &process_var)?;
            }
            check(&common, &aliases, &[])
        }
    }
}

fn record(
    common: &Common,
    sha: &str,
    aliases: &BTreeMap<String, String>,
    expected: &[ExpectedProducer<'_>],
) -> Result<()> {
    let observed = observe(common, aliases, expected)?;
    let remembered = JournalFile::new(common.journal.clone()).update(|journal| {
        journal.record(Run {
            sha: sha.to_owned(),
            tests: observed.tests.clone(),
            jobs: observed.jobs.clone(),
        });
        Ok(journal.runs.len())
    })?;
    info!(
        tests = observed.tests.len(),
        jobs = observed.jobs.len(),
        remembered,
        "recorded what the default branch is failing"
    );
    Ok(())
}

fn check(
    common: &Common,
    aliases: &BTreeMap<String, String>,
    expected: &[ExpectedProducer<'_>],
) -> Result<()> {
    let observed = observe(common, aliases, expected)?;
    let journal = JournalFile::new(common.journal.clone()).load()?;
    if journal.runs.is_empty() {
        if observed.tests.is_empty() && observed.jobs.is_empty() {
            warn!(
                journal = %common.journal.display(),
                cases = observed.cases,
                "verdict journal has no recorded default-branch runs yet; passing with zero failures"
            );
            return Ok(());
        }
        bail!(
            "the journal at {} is empty; the default branch has to record a run before a \
             regression can be told from what it already carries",
            common.journal.display()
        );
    }
    let known_tests: BTreeSet<String> = journal
        .tests()
        .into_iter()
        .map(|id| canonical_id(id, aliases))
        .collect();
    let known_jobs = journal.jobs();
    let at_base = attested_at_base(&journal, common.base.as_deref(), aliases);
    let new_tests: Vec<&String> = observed
        .tests
        .iter()
        .filter(|id| !known_tests.contains(id.as_str()))
        .collect();
    let new_jobs: Vec<&String> = observed
        .jobs
        .iter()
        .filter(|job| !known_jobs.contains(job.as_str()))
        .collect();
    report(
        &observed,
        &known_tests,
        &at_base,
        &new_tests,
        &new_jobs,
        &journal,
    );
    if new_tests.is_empty() && new_jobs.is_empty() {
        return Ok(());
    }
    bail!(
        "{} test(s) and {} lane(s) fail here and not on the default branch",
        new_tests.len(),
        new_jobs.len()
    )
}

/// Window unions the last default-branch runs to absorb flakes; base failures
/// are returned separately.
fn attested_at_base(
    journal: &Journal,
    base: Option<&str>,
    aliases: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let Some(sha) = base else {
        warn!("no base commit named; a known failure cannot be attributed to one");
        return BTreeSet::new();
    };
    let Some(run) = journal.run_at(sha) else {
        warn!(
            base = %sha,
            "the journal does not remember this base commit, so nothing can be attributed to it; \
             the window still decides the verdict"
        );
        return BTreeSet::new();
    };
    info!(base = %sha, "the base commit has a recorded run");
    run.tests
        .iter()
        .map(|id| canonical_id(id, aliases))
        .collect()
}

fn report(
    observed: &Observed,
    known_tests: &BTreeSet<String>,
    at_base: &BTreeSet<String>,
    new_tests: &[&String],
    new_jobs: &[&String],
    journal: &Journal,
) {
    report_known(observed, known_tests, at_base);
    for id in new_tests {
        warn!(test = %id, "failing here and not on the default branch");
    }
    for job in new_jobs {
        warn!(job = %job, "lane failed without per-test identity, and not on the default branch");
    }
    info!(
        cases = observed.cases,
        regressed_tests = new_tests.len(),
        regressed_jobs = new_jobs.len(),
        attested_at_base = at_base.len(),
        remembered_runs = journal.runs.len(),
        "verdict"
    );
}

fn report_known(observed: &Observed, known_tests: &BTreeSet<String>, at_base: &BTreeSet<String>) {
    for id in observed
        .tests
        .iter()
        .filter(|id| known_tests.contains(id.as_str()))
    {
        if at_base.contains(id.as_str()) {
            warn!(test = %id, "failing, and failing at the base commit too");
        } else {
            warn!(test = %id, "failing, and seen failing on the default branch recently");
        }
    }
}

struct Observed {
    tests: BTreeSet<String>,
    jobs: BTreeSet<String>,
    cases: usize,
}

/// Lanes without per-test IDs (browser, sanitizer, mutation) report by lane name.
fn observe(
    common: &Common,
    aliases: &BTreeMap<String, String>,
    expected: &[ExpectedProducer<'_>],
) -> Result<Observed> {
    let cases = collect(&common.reports)?;
    let jobs = failed_markers(&common.reports)?;
    let selection_is_empty = no_applicable_suites(&common.reports, expected, &jobs)?;
    if cases.is_empty() && jobs.is_empty() && !selection_is_empty {
        bail!(
            "no `JUnit` reports and no failure markers under {} — a verdict on nothing is not a \
             verdict",
            common.reports.display()
        );
    }
    Ok(Observed {
        tests: cases
            .iter()
            .filter(|case| case.failing())
            .map(|case| case_id(case, aliases))
            .collect(),
        jobs,
        cases: cases.len(),
    })
}

struct ExpectedProducer<'a> {
    lane: &'a str,
    test_lane: &'a str,
    prefix: Option<&'a str>,
    share: Share,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Share {
    Whole,
    Draft,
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
        if !lane_runs_on_gitlab(lane, kind, part.gitlab_only)
            || repeated
                .as_ref()
                .is_some_and(|lanes| !lanes.contains(name.as_str()))
        {
            continue;
        }
        let reuse = part.follows_draft
            && !part.full_share
            && lane_answered_by_draft(ci, name, part.draft_jobs.as_ref());
        let share = match kind {
            PipelineKind::Branch => Share::Draft,
            PipelineKind::Quarantine
                if reuse && lane.after_draft(part.gitlab_only) == AfterDraft::Rest =>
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

fn no_applicable_suites(
    reports: &Path,
    expected: &[ExpectedProducer<'_>],
    failed: &BTreeSet<String>,
) -> Result<bool> {
    let mut empty = !expected.is_empty();
    for producer in expected {
        let lane = producer.lane;
        let strict = producer.prefix.is_some();
        if strict && failed.contains(lane) {
            bail!("producer `{lane}` failed");
        }
        let path = reports.join(format!("{lane}.selection.json"));
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound && failed.contains(lane) => {
                empty = false;
                continue;
            }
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

/// Failure markers carry status across GitLab `needs` jobs.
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
    use std::{io::Read, sync::mpsc, thread};

    use super::*;

    mod consts {
        use super::{ExpectedProducer, Share};

        pub(super) const LEGACY_BRANCH: &[ExpectedProducer<'static>] = &[ExpectedProducer {
            lane: "apple-test",
            test_lane: "workspace",
            prefix: None,
            share: Share::Draft,
        }];
        pub(super) const APPLE_NET_UNITS: &str = "apple-net-units";
        pub(super) const PASSING: &str = r#"<testsuites><testsuite name="suite"><testcase classname="suite" name="pass" time="0.1"/></testsuite></testsuites>"#;
    }

    fn run_of(sha: &str, tests: &[&str], jobs: &[&str]) -> Run {
        Run {
            sha: sha.to_owned(),
            tests: tests.iter().map(|id| (*id).to_owned()).collect(),
            jobs: jobs.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    #[test]
    fn the_window_unions_every_run_it_remembers() {
        let mut journal = Journal::default();
        journal.record(run_of("one", &["suite::a"], &[]));
        journal.record(run_of("two", &["suite::b"], &["web:firefox"]));
        assert_eq!(journal.tests(), BTreeSet::from(["suite::a", "suite::b"]));
        assert_eq!(journal.jobs(), BTreeSet::from(["web:firefox"]));
    }

    #[test]
    fn platform_runs_check_without_recording_a_default_branch_baseline() {
        assert_eq!(
            journal_action(PipelineKind::Platforms),
            JournalAction::Check
        );
    }

    #[test]
    fn a_retried_commit_does_not_hold_two_seats() {
        let mut journal = Journal::default();
        journal.record(run_of("one", &["suite::a"], &[]));
        journal.record(run_of("one", &["suite::b"], &[]));
        assert_eq!(journal.runs.len(), 1);
        assert_eq!(journal.tests(), BTreeSet::from(["suite::b"]));
    }

    #[test]
    fn the_window_forgets_what_falls_out_of_it() {
        let mut journal = Journal::default();
        for index in 0..=crate::consts::REMEMBERED_RUNS {
            journal.record(run_of(
                &index.to_string(),
                &[&format!("suite::{index}")],
                &[],
            ));
        }
        assert_eq!(journal.runs.len(), crate::consts::REMEMBERED_RUNS);
        assert!(!journal.tests().contains("suite::0"));
        assert!(journal.tests().contains("suite::5"));
    }

    #[test]
    fn the_journal_can_answer_for_one_commit() {
        let mut journal = Journal::default();
        journal.record(run_of("base", &["suite::a"], &[]));
        journal.record(run_of("later", &["suite::b"], &[]));
        assert_eq!(
            journal.run_at("base").map(|run| run.tests.clone()),
            Some(BTreeSet::from(["suite::a".to_owned()]))
        );
        assert!(journal.run_at("absent").is_none());
    }

    #[test]
    fn a_failure_is_attributed_to_the_base_commit_when_the_journal_has_it() {
        let mut journal = Journal::default();
        journal.record(run_of("base", &["suite::a"], &[]));
        journal.record(run_of("later", &["suite::b"], &[]));
        assert_eq!(
            attested_at_base(&journal, Some("base"), &BTreeMap::new()),
            BTreeSet::from(["suite::a".to_owned()])
        );
    }

    #[test]
    fn an_unremembered_base_attributes_nothing_and_still_lets_the_window_decide() {
        let mut journal = Journal::default();
        journal.record(run_of("later", &["suite::b"], &[]));
        assert!(attested_at_base(&journal, Some("gone"), &BTreeMap::new()).is_empty());
        assert!(attested_at_base(&journal, None, &BTreeMap::new()).is_empty());
        assert_eq!(journal.tests(), BTreeSet::from(["suite::b"]));
    }

    #[test]
    fn pipeline_base_keeps_imported_and_native_changes_separate() -> Result<()> {
        let both = |key: &str| match key {
            "KITHARA_QUARANTINE_BASE_SHA" => Some(OsString::from("imported")),
            "CI_MERGE_REQUEST_DIFF_BASE_SHA" => Some(OsString::from("native")),
            _ => None,
        };
        assert_eq!(
            pipeline_base(Some(PipelineKind::Quarantine), &both)?.as_deref(),
            Some("imported")
        );
        assert_eq!(
            pipeline_base(Some(PipelineKind::MergeRequest), &both)?.as_deref(),
            Some("native")
        );
        assert_eq!(pipeline_base(Some(PipelineKind::Main), &both)?, None);
        Ok(())
    }

    #[test]
    fn a_relocated_test_matches_its_journal_identity() {
        let aliases = BTreeMap::from([(
            "suite_light::kithara_audio::".to_owned(),
            "kithara-audio-tests::audio::".to_owned(),
        )]);
        let old = "suite_light::kithara_audio::reader::still_fails";
        let current = "kithara-audio-tests::audio::reader::still_fails";

        assert_eq!(canonical_id(old, &aliases), current);
        assert_eq!(canonical_id(current, &aliases), current);
    }

    #[test]
    fn a_lane_that_produced_nothing_publishes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let reports = directory.path().join(crate::consts::REPORT_DIR);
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
            failed_markers(&directory.path().join(crate::consts::REPORT_DIR)).unwrap(),
            BTreeSet::from(["web-chromium".to_owned()])
        );
    }

    #[test]
    fn a_draft_lane_skipped_as_not_required_passes_without_junit() {
        let directory = tempfile::tempdir().unwrap();
        let common = Common {
            reports: directory.path().join(crate::consts::REPORT_DIR),
            journal: directory.path().join("journal.json"),
            base: Some("base".to_owned()),
        };
        fs::create_dir_all(&common.reports).unwrap();
        fs::write(common.reports.join("apple-test.selection.json"), "[]").unwrap();
        let mut journal = Journal::default();
        journal.record(run_of("base", &[], &[]));
        journal.store(&common.journal).unwrap();

        check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).unwrap();
        assert!(check(&common, &BTreeMap::new(), &[]).is_err());
    }

    #[test]
    fn a_retried_pass_cannot_hide_behind_a_known_lane_failure() {
        let directory = tempfile::tempdir().unwrap();
        let common = Common {
            reports: directory.path().join(crate::consts::REPORT_DIR),
            journal: directory.path().join("journal.json"),
            base: Some("base".to_owned()),
        };
        let mut journal = Journal::default();
        journal.record(run_of("base", &[], &["apple-test"]));
        journal.store(&common.journal).unwrap();
        let report = directory
            .path()
            .join("target")
            .join(produced_report("apple-test").unwrap());
        fs::create_dir_all(report.parent().unwrap()).unwrap();
        fs::write(
            &report,
            "<testsuites><testsuite name=\"suite\"><testcase classname=\"suite\" name=\"retry\" time=\"0.1\"/></testsuite></testsuites>",
        )
        .unwrap();
        stage_report(directory.path(), "apple-test", &report).unwrap();
        check(&common, &BTreeMap::new(), &[]).unwrap();

        for outcome in ["failure", "error", "flakyFailure", "flakyError"] {
            fs::write(
                &report,
                format!(
                    "<testsuites><testsuite name=\"suite\"><testcase classname=\"suite\" name=\"retry\" time=\"0.1\"><{outcome} message=\"failed attempt\"/></testcase></testsuite></testsuites>"
                ),
            )
            .unwrap();
            stage_report(directory.path(), "apple-test", &report).unwrap();
            mark_failed(directory.path(), "apple-test").unwrap();
            let error = check(&common, &BTreeMap::new(), &[]).unwrap_err();
            assert_eq!(
                error.to_string(),
                "1 test(s) and 0 lane(s) fail here and not on the default branch",
                "{outcome} must preserve the test identity despite a known lane marker"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_producer_never_collects_stale_reports_from_either_slot() {
        use crate::ci::build_dir::{LaneTarget, Target, fixture::git_checkout};

        let checkout = git_checkout(&[]);
        let builds = tempfile::tempdir().unwrap();
        let other = builds.path().join("apple-test-0");
        let own = builds.path().join("apple-net-units-0");
        let report = produced_report(consts::APPLE_NET_UNITS).unwrap();
        for slot in [&other, &own] {
            let path = slot.join(report);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "<testsuites/>").unwrap();
        }
        let root = checkout.path();
        std::os::unix::fs::symlink(&other, root.join("target")).unwrap();

        clear(root, consts::APPLE_NET_UNITS).unwrap();
        mark_failed(root, consts::APPLE_NET_UNITS).unwrap();
        let staged = root.join(crate::consts::REPORT_DIR);
        let marker = staged.join("apple-net-units.failed");
        assert!(marker.is_file());
        assert!(!staged.join("apple-net-units.xml").exists());
        assert!(other.join(report).is_file());
        assert!(own.join(report).is_file());

        clear(root, consts::APPLE_NET_UNITS).unwrap();
        assert!(!marker.exists());
        let target = Target::enter(
            root,
            LaneTarget {
                name: consts::APPLE_NET_UNITS,
                window: crate::consts::DAY,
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
        let outcome = with_report(root, consts::APPLE_NET_UNITS, &raw, || {
            assert!(!raw.exists());
            bail!("tool preflight failed");
        });
        assert!(outcome.is_err());
        mark_failed(root, consts::APPLE_NET_UNITS).unwrap();

        assert!(marker.is_file());
        assert!(!staged.join("apple-net-units.xml").exists());
        assert!(other.join(report).is_file());
        assert!(!raw.exists());

        clear(root, consts::APPLE_NET_UNITS).unwrap();
        with_report(root, consts::APPLE_NET_UNITS, &raw, || {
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
        let reports = directory.path().join(crate::consts::REPORT_DIR);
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
        let reports = directory.path().join(crate::consts::REPORT_DIR);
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
        let reports = directory.path().join(crate::consts::REPORT_DIR);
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

    #[test]
    fn a_journal_round_trips_through_the_executor() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state/regressions.json");
        let mut journal = Journal::default();
        journal.record(run_of("one", &["suite::a"], &["deep:rtsan"]));
        journal.store(&path).unwrap();

        let loaded = Journal::load(&path).unwrap();
        assert_eq!(loaded.tests(), BTreeSet::from(["suite::a"]));
        assert_eq!(loaded.jobs(), BTreeSet::from(["deep:rtsan"]));
    }

    #[test]
    fn publishing_a_journal_replaces_the_file_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state/regressions.json");
        let mut old = Journal::default();
        old.record(run_of("old", &["suite::old"], &[]));
        old.store(&path).unwrap();
        let mut reader = fs::File::open(&path).unwrap();

        let mut new = Journal::default();
        new.record(run_of("new", &["suite::new"], &[]));
        new.store(&path).unwrap();

        let mut old_bytes = String::new();
        reader.read_to_string(&mut old_bytes).unwrap();
        let observed_old: Journal = serde_json::from_str(&old_bytes).unwrap();
        let observed_new = Journal::load(&path).unwrap();
        assert_eq!(observed_old.tests(), BTreeSet::from(["suite::old"]));
        assert_eq!(observed_new.tests(), BTreeSet::from(["suite::new"]));
    }

    #[test]
    fn concurrent_journal_transactions_keep_both_updates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state/regressions.json");
        let first_store = JournalFile::new(path.clone());
        let second_store = JournalFile::new(path.clone());
        let (first_entered_tx, first_entered_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let first = thread::spawn(move || {
            first_store
                .update(|journal| {
                    first_entered_tx.send(()).unwrap();
                    release_first_rx.recv().unwrap();
                    journal.record(run_of("one", &["suite::one"], &[]));
                    Ok(())
                })
                .unwrap();
        });
        first_entered_rx.recv().unwrap();

        let contender = JournalFile::new(path.clone()).open_lock().unwrap();
        assert!(matches!(
            FileLock::try_exclusive(contender),
            Err(fs4::TryLockError::WouldBlock)
        ));

        let second = thread::spawn(move || {
            second_store
                .update(|journal| {
                    journal.record(run_of("two", &["suite::two"], &[]));
                    Ok(())
                })
                .unwrap();
        });

        release_first_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();

        let journal = JournalFile::new(path).load().unwrap();
        assert_eq!(
            journal.tests(),
            BTreeSet::from(["suite::one", "suite::two"])
        );
    }

    #[test]
    fn journal_lives_under_the_executors_shared_cache_root() {
        assert_eq!(
            journal_path(Path::new("/shared-cache")),
            Path::new("/shared-cache/verdict/journal.json")
        );
        assert_eq!(
            resolve_journal_path(Path::new("/shared-cache"), &|_| None),
            Path::new("/shared-cache/verdict/journal.json")
        );
        assert_eq!(
            resolve_journal_path(Path::new("/shared-cache"), &|name| {
                (name == "KITHARA_VERDICT_JOURNAL")
                    .then(|| OsString::from("/cache/fixtures/verdict/journal.json"))
            }),
            Path::new("/cache/fixtures/verdict/journal.json")
        );
    }

    #[test]
    fn a_missing_journal_reads_as_empty_rather_than_failing() {
        let directory = tempfile::tempdir().unwrap();
        let journal = Journal::load(&directory.path().join("absent.json")).unwrap();
        assert!(journal.runs.is_empty());
    }

    mod selection {
        use std::collections::BTreeMap;

        use tempfile::TempDir;

        use super::*;
        use crate::config::CiLaneStep;

        fn fixture(jobs: &[&str]) -> (TempDir, Common) {
            let directory = tempfile::tempdir().unwrap();
            let common = Common {
                reports: directory.path().join(crate::consts::REPORT_DIR),
                journal: directory.path().join("journal.json"),
                base: Some("base".to_owned()),
            };
            fs::create_dir_all(&common.reports).unwrap();
            let mut journal = Journal::default();
            journal.record(Run {
                sha: "base".to_owned(),
                tests: BTreeSet::new(),
                jobs: jobs.iter().map(|job| (*job).to_owned()).collect(),
            });
            journal.store(&common.journal).unwrap();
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
        fn the_apple_net_producer_is_strict_before_check_and_record() {
            let ci = crate::config::KitharaExt::load(&crate::testing::workspace::root())
                .unwrap()
                .ci;
            ci.validate().unwrap();
            let project = kithara_devtools::common::project::ProjectConfig::load(
                &crate::testing::workspace::root(),
            )
            .unwrap();
            let apple =
                consts::PASSING.replace("name=\"pass\"", "name=\"backend::apple::tests::pass\"");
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
                PipelineKind::Weekly,
                PipelineKind::Release,
            ] {
                let (directory, common) = fixture(&[consts::APPLE_NET_UNITS]);
                snapshot(&common, true);
                fs::write(common.reports.join("apple-test.xml"), consts::PASSING).unwrap();
                let selection = common.reports.join("apple-net-units.selection.json");
                let report = common.reports.join("apple-net-units.xml");
                let marker = common.reports.join("apple-net-units.failed");
                let before = fs::read(&common.journal).unwrap();
                for (selected, xml, failed, passes) in [
                    (None, Some(consts::PASSING), false, false),
                    (Some("{"), Some(consts::PASSING), false, false),
                    (Some(r#"["other"]"#), Some(consts::PASSING), false, false),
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
                    (Some(r#"["workspace"]"#), Some(consts::PASSING), true, false),
                    (Some("[]"), Some(consts::PASSING), false, false),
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
                        mark_failed(directory.path(), consts::APPLE_NET_UNITS).unwrap();
                    }
                    let result = judge(
                        &common,
                        (kind, &Part::default()),
                        &ci,
                        &project.test,
                        Some("current"),
                    );
                    assert_eq!(
                        result.is_ok(),
                        passes,
                        "{kind:?} {selected:?} {xml:?} {failed}: {result:?}"
                    );
                    if !passes {
                        assert_eq!(fs::read(&common.journal).unwrap(), before);
                    }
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

        #[test]
        fn a_ready_run_after_its_draft_still_requires_full_apple_evidence() {
            let (ci, test) = repository();
            let apple =
                consts::PASSING.replace("name=\"pass\"", "name=\"backend::apple::tests::pass\"");
            let failing = apple.replace("/>", "><failure/></testcase>");
            let after_draft = Part {
                follows_draft: true,
                jobs: None,
                ..Part::default()
            };
            for (part, xml, passes) in [
                (&after_draft, "<testsuites/>", false),
                (&after_draft, consts::PASSING, false),
                (&after_draft, failing.as_str(), false),
                (&after_draft, apple.as_str(), true),
                (&Part::default(), "<testsuites/>", false),
                (&Part::default(), consts::PASSING, false),
            ] {
                let (_directory, common) = fixture(&[]);
                snapshot(&common, true);
                fs::write(common.reports.join("apple-test.xml"), consts::PASSING).unwrap();
                fs::write(
                    common.reports.join("apple-net-units.selection.json"),
                    r#"["workspace"]"#,
                )
                .unwrap();
                fs::write(common.reports.join("apple-net-units.xml"), xml).unwrap();
                let result = judge(
                    &common,
                    (PipelineKind::Quarantine, part),
                    &ci,
                    &test,
                    Some("current"),
                );
                assert_eq!(
                    result.is_ok(),
                    passes,
                    "{}: {xml}: {result:?}",
                    part.follows_draft
                );
            }
        }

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
                let (_directory, common) = fixture(&[]);
                if apple_test {
                    snapshot(&common, true);
                    fs::write(common.reports.join("apple-test.xml"), consts::PASSING).unwrap();
                }
                let result = judge(
                    &common,
                    (PipelineKind::Quarantine, &part),
                    &ci,
                    &test,
                    Some("current"),
                );
                assert_eq!(result.is_ok(), passes, "{:?}: {result:?}", part.jobs);
            }
        }

        #[test]
        fn a_selected_producer_requires_its_own_test_cases() {
            for (name, report, passes) in [
                ("apple-test.xml", "", false),
                ("apple-test.xml", "<testsuites/>", false),
                ("unrelated.xml", consts::PASSING, false),
                ("apple-test.xml", consts::PASSING, true),
            ] {
                let (_directory, common) = fixture(&[]);
                snapshot(&common, true);
                if !report.is_empty() {
                    fs::write(common.reports.join(name), report).unwrap();
                }
                assert_eq!(
                    check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).is_ok(),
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
                let (_directory, common) = fixture(&[]);
                fs::write(common.reports.join("unrelated.selection.json"), "[]").unwrap();
                fs::write(common.reports.join("unrelated.xml"), consts::PASSING).unwrap();
                if let Some(evidence) = evidence {
                    fs::write(common.reports.join("apple-test.selection.json"), evidence).unwrap();
                }
                assert!(
                    check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).is_err(),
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
                let (_directory, common) = fixture(&[]);
                snapshot(&common, false);
                fs::write(common.reports.join(name), contents).unwrap();
                assert!(
                    check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).is_err(),
                    "{name}: {contents}"
                );
            }
        }

        #[test]
        fn a_known_lane_failure_cannot_excuse_a_selected_missing_report() {
            let (_directory, common) = fixture(&["apple-test"]);
            snapshot(&common, true);
            fs::write(common.reports.join("apple-test.failed"), "").unwrap();
            assert!(check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).is_err());
        }

        #[test]
        fn a_failed_preflight_keeps_the_journals_failure_policy() {
            for (known, passes) in [(&[][..], false), (&["apple-test"][..], true)] {
                let (_directory, common) = fixture(known);
                fs::write(common.reports.join("apple-test.failed"), "").unwrap();
                assert_eq!(
                    check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).is_ok(),
                    passes
                );
            }
        }

        #[test]
        fn an_unseeded_journal_passes_zero_failures_and_rejects_any_failure() {
            let (_directory, common) = fixture(&[]);
            snapshot(&common, false);
            fs::remove_file(&common.journal).unwrap();
            check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).unwrap();

            fs::write(common.reports.join("apple-test.failed"), "").unwrap();
            let error = check(&common, &BTreeMap::new(), consts::LEGACY_BRANCH).unwrap_err();
            assert!(
                error.to_string().contains("is empty"),
                "an unseeded journal must still fail when anything fails: {error}"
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
                draft_jobs: None,
                ..Part::default()
            };
            judge(common, (kind, &part), &ci, &test, Some("current"))
        }

        fn verified_plan_env() -> Vec<(&'static str, &'static str)> {
            vec![
                ("KITHARA_PLAN_VERIFIED", "1"),
                ("KITHARA_PLAN_GENERATION", "1"),
                ("KITHARA_ADMIT_ANDROID_TEST", "0"),
                ("KITHARA_ADMIT_APPLE_IOS_TEST", "0"),
            ]
        }

        fn set_plan_env(env: &mut [(&'static str, &'static str)], key: &str, value: &'static str) {
            env.iter_mut().find(|(name, _)| *name == key).unwrap().1 = value;
        }

        fn seeded_passing(files: &[&str]) -> (TempDir, Common) {
            let (directory, common) = fixture(&[]);
            snapshot(&common, true);
            let apple =
                consts::PASSING.replace("name=\"pass\"", "name=\"backend::apple::tests::pass\"");
            fs::write(common.reports.join("apple-test.xml"), consts::PASSING).unwrap();
            fs::write(
                common.reports.join("apple-net-units.selection.json"),
                r#"["workspace"]"#,
            )
            .unwrap();
            fs::write(common.reports.join("apple-net-units.xml"), apple).unwrap();
            for file in files {
                fs::write(common.reports.join(file), consts::PASSING).unwrap();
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
        fn verified_admission_flags_require_declared_mobile_reports() {
            let (_dir, common) = seeded_passing(&[]);
            let mut env = verified_plan_env();
            set_plan_env(&mut env, "KITHARA_ADMIT_ANDROID_TEST", "1");
            let err = judge_with_env(&common, PipelineKind::MergeRequest, None, &env).unwrap_err();
            assert!(format!("{err:#}").contains("android-test"), "{err:#}");

            let (_dir, common) = seeded_passing(&["apple-ios-test.xml"]);
            let mut env = verified_plan_env();
            set_plan_env(&mut env, "KITHARA_ADMIT_APPLE_IOS_TEST", "1");
            assert!(judge_with_env(&common, PipelineKind::MergeRequest, None, &env).is_err());

            let (_dir, common) = seeded_passing(&["apple-ios-test-rust.xml"]);
            let mut env = verified_plan_env();
            set_plan_env(&mut env, "KITHARA_ADMIT_APPLE_IOS_TEST", "1");
            assert!(judge_with_env(&common, PipelineKind::MergeRequest, None, &env).is_err());

            let (_dir, common) = seeded_passing(&[
                "android-test.xml",
                "apple-ios-test.xml",
                "apple-ios-test-rust.xml",
            ]);
            let mut env = verified_plan_env();
            set_plan_env(&mut env, "KITHARA_ADMIT_ANDROID_TEST", "1");
            set_plan_env(&mut env, "KITHARA_ADMIT_APPLE_IOS_TEST", "1");
            judge_with_env(&common, PipelineKind::MergeRequest, None, &env).unwrap();

            fs::remove_file(common.reports.join("android-test.xml")).unwrap();
            assert!(judge_with_env(&common, PipelineKind::MergeRequest, None, &env).is_err());

            let (_dir, common) = seeded_passing(&[]);
            judge_with_env(
                &common,
                PipelineKind::MergeRequest,
                None,
                &verified_plan_env(),
            )
            .unwrap();

            let (_dir, common) = seeded_passing(&[]);
            let mut env = verified_plan_env();
            env.retain(|(key, _)| *key != "KITHARA_ADMIT_ANDROID_TEST");
            let err = judge_with_env(&common, PipelineKind::MergeRequest, None, &env).unwrap_err();
            assert!(
                format!("{err:#}").contains("KITHARA_ADMIT_ANDROID_TEST"),
                "{err:#}"
            );

            let mut env = verified_plan_env();
            set_plan_env(&mut env, "KITHARA_ADMIT_ANDROID_TEST", "yes");
            let err = judge_with_env(&common, PipelineKind::MergeRequest, None, &env).unwrap_err();
            assert!(
                format!("{err:#}").contains("KITHARA_ADMIT_ANDROID_TEST"),
                "{err:#}"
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
                ..Part::default()
            };
            assert!(
                judge(
                    &common,
                    (PipelineKind::Platforms, &full_part),
                    &ci,
                    &test,
                    Some("current")
                )
                .is_err()
            );

            fs::write(common.reports.join("android-test.xml"), consts::PASSING).unwrap();
            judge(
                &common,
                (PipelineKind::Platforms, &full_part),
                &ci,
                &test,
                Some("current"),
            )
            .unwrap();

            let (_dir, empty_common) = fixture(&[]);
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
                ..Part::default()
            };
            judge(
                &empty_common,
                (PipelineKind::Platforms, &repeat_lint),
                &ci,
                &test,
                Some("current"),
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
            let shared_root = tempfile::tempdir().unwrap();
            let (_seed_dir, seeded) = seeded_passing(&[]);

            let staged_dir = root.path().join(crate::consts::REPORT_DIR);
            fs::create_dir_all(&staged_dir).unwrap();
            fs::write(staged_dir.join("android-test.xml"), consts::PASSING).unwrap();

            let raw = root
                .path()
                .join("target")
                .join(produced_report("android-test").unwrap());
            fs::create_dir_all(raw.parent().unwrap()).unwrap();
            fs::write(&raw, consts::PASSING).unwrap();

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
                "KITHARA_VERDICT_JOURNAL" => Some(seeded.journal.as_os_str().to_os_string()),
                "KITHARA_REQUIRED_CHECKS" => Some(OsString::from("android-test")),
                _ => None,
            };
            let err = lane_in(
                root.path(),
                shared_root.path(),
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
            fs::write(&outside, consts::PASSING).unwrap();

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

            fs::write(common.reports.join("android-test.xml"), consts::PASSING).unwrap();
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

            let (_dir, empty_common) = fixture(&[]);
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
            let shared = tempfile::tempdir().unwrap();

            for key in [
                "KITHARA_REQUIRED_CHECKS",
                "KITHARA_PLATFORMS",
                "KITHARA_CI_PROFILE",
                "KITHARA_ONLY",
                "KITHARA_AFFECTED",
                crate::consts::QUARANTINE_JOBS_ENV,
                crate::consts::QUARANTINE_DRAFT_JOBS_ENV,
            ] {
                let bad_var = |asked: &str| (asked == key).then(|| OsString::from_vec(vec![0xff]));
                let err = lane_in(
                    temp.path(),
                    shared.path(),
                    PipelineKind::MergeRequest,
                    &ci,
                    &test,
                    &bad_var,
                )
                .unwrap_err();
                assert!(err.to_string().contains("UTF-8"), "{key}: {err}");
            }
        }

        fn github_draft_suite() -> (CiProjectConfig, TestCommandConfig) {
            let mut ci = CiProjectConfig::default();
            ci.lanes.insert(
                "apple-test".to_owned(),
                CiLaneConfig {
                    program: "just".to_owned(),
                    steps: vec![CiLaneStep {
                        args: vec![
                            "test".to_owned(),
                            "run".to_owned(),
                            "--selection-output=.ci-artifacts/junit/apple-test.selection.json"
                                .to_owned(),
                        ],
                        label: "suite".to_owned(),
                        ..CiLaneStep::default()
                    }],
                    kinds_gitlab: vec!["merge-request".to_owned()],
                    kinds_github: vec!["branch".to_owned(), "merge-request".to_owned()],
                    ..CiLaneConfig::default()
                },
            );
            ci.planning.bindings.insert(
                ".gitlab/ci/apple.yml::apple:test".to_owned(),
                BTreeSet::from(["apple-test".to_owned()]),
            );
            let test = TestCommandConfig {
                default_lane: "workspace".to_owned(),
                lanes: BTreeMap::from([(
                    "workspace".to_owned(),
                    kithara_devtools::common::project::TestLaneConfig::default(),
                )]),
                ..TestCommandConfig::default()
            };
            (ci, test)
        }

        #[test]
        fn gitlab_only_profile_expects_github_draft_suite_evidence() {
            let (ci, test) = github_draft_suite();
            let split = Part::default();
            let gitlab_only = Part {
                gitlab_only: true,
                ..Part::default()
            };
            assert!(
                expected_producers(&ci, &test, PipelineKind::Branch, &split)
                    .unwrap()
                    .is_empty()
            );
            let draft = expected_producers(&ci, &test, PipelineKind::Branch, &gitlab_only).unwrap();
            assert_eq!(draft.len(), 1);
            assert_eq!(draft[0].share, Share::Draft);

            let ready =
                expected_producers(&ci, &test, PipelineKind::Quarantine, &gitlab_only).unwrap();
            assert_eq!(ready.len(), 1);
            assert_eq!(ready[0].share, Share::Whole);

            let unknown = Part {
                follows_draft: true,
                gitlab_only: true,
                ..Part::default()
            };
            let unknown_ready =
                expected_producers(&ci, &test, PipelineKind::Quarantine, &unknown).unwrap();
            assert_eq!(unknown_ready[0].share, Share::Whole);

            let rest = Part {
                follows_draft: true,
                gitlab_only: true,
                draft_jobs: Some(BTreeSet::from(["apple:test".to_owned()])),
                ..Part::default()
            };
            let rest_ready =
                expected_producers(&ci, &test, PipelineKind::Quarantine, &rest).unwrap();
            assert_eq!(rest_ready[0].share, Share::Rest);

            let other_job = Part {
                follows_draft: true,
                gitlab_only: true,
                draft_jobs: Some(BTreeSet::from(["linux:lint".to_owned()])),
                ..Part::default()
            };
            let split_ready =
                expected_producers(&ci, &test, PipelineKind::Quarantine, &other_job).unwrap();
            assert_eq!(split_ready[0].share, Share::Whole);

            let explicit = Part {
                follows_draft: true,
                gitlab_only: true,
                full_share: true,
                draft_jobs: Some(BTreeSet::from(["apple:test".to_owned()])),
                ..Part::default()
            };
            let full_ready =
                expected_producers(&ci, &test, PipelineKind::Quarantine, &explicit).unwrap();
            assert_eq!(full_ready[0].share, Share::Whole);

            let (_directory, common) = fixture(&[]);
            let missing = judge(
                &common,
                (PipelineKind::Branch, &gitlab_only),
                &ci,
                &test,
                Some("current"),
            );
            assert!(missing.is_err(), "{missing:?}");

            fs::write(common.reports.join("apple-test.selection.json"), "[]").unwrap();
            judge(
                &common,
                (PipelineKind::Branch, &gitlab_only),
                &ci,
                &test,
                Some("current"),
            )
            .unwrap();

            fs::write(common.reports.join("apple-test.selection.json"), "[]").unwrap();
            judge(
                &common,
                (PipelineKind::Quarantine, &rest),
                &ci,
                &test,
                Some("current"),
            )
            .unwrap();

            assert!(
                judge(
                    &common,
                    (PipelineKind::Quarantine, &unknown),
                    &ci,
                    &test,
                    Some("current"),
                )
                .is_err(),
                "unknown draft evidence still expects the full suite"
            );
            assert!(
                judge(
                    &common,
                    (PipelineKind::Quarantine, &other_job),
                    &ci,
                    &test,
                    Some("current"),
                )
                .is_err(),
                "a split draft that never ran this job still expects the full suite"
            );

            assert!(
                judge(
                    &common,
                    (PipelineKind::Quarantine, &explicit),
                    &ci,
                    &test,
                    Some("current"),
                )
                .is_err()
            );
        }
    }
}
