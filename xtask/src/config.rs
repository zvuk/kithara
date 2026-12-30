use std::{
    collections::{BTreeMap, BTreeSet},
    iter,
    num::NonZeroU64,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use kithara_devtools::{Ctx, common::project::ProjectConfig};
use serde::{Deserialize, Serialize};

use crate::{ci::PipelineKind, consts};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CiCheckKind {
    Validation,
    PackageValidation,
    EvidenceControl,
    Publication,
    Signing,
    Provisioning,
    Diagnostic,
}

impl CiCheckKind {
    pub(crate) const fn validates(self) -> bool {
        matches!(self, Self::Validation | Self::PackageValidation)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CiCheckSemantics {
    pub(crate) kind: CiCheckKind,
    pub(crate) acceptance: String,
    pub(crate) automatic_kinds: Option<BTreeSet<String>>,
    #[serde(default)]
    pub(crate) capabilities: BTreeSet<String>,
    #[serde(default)]
    pub(crate) reports: BTreeSet<String>,
    #[serde(default)]
    pub(crate) path_globs: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CiExtraCheck {
    pub(crate) semantics: CiCheckSemantics,
    pub(crate) platforms: BTreeSet<String>,
    pub(crate) kinds: BTreeSet<String>,
    pub(crate) owner: String,
    pub(crate) sources: BTreeSet<String>,
    #[serde(default)]
    pub(crate) needs: BTreeSet<String>,
    #[serde(default)]
    pub(crate) parameters: BTreeSet<String>,
    pub(crate) timeout_minutes: Option<u32>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CiPlanningConfig {
    pub(crate) scheduled_devices: Vec<String>,
    pub(crate) residuals: BTreeMap<String, CiExtraCheck>,
    pub(crate) dedicated: BTreeMap<String, CiExtraCheck>,
    pub(crate) bindings: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct KitharaExt {
    pub(crate) android: AndroidConfig,
    pub(crate) apple: AppleConfig,
    pub(crate) ci: CiProjectConfig,
    pub(crate) release: ReleaseConfig,
    pub(crate) publish: PublishConfig,
    agent_hook: Option<AgentHookConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CiProjectConfig {
    pub(crate) pins: PathBuf,
    pub(crate) pr_review_line_limit: Option<NonZeroU64>,
    pub(crate) lanes: BTreeMap<String, CiLaneConfig>,
    pub(crate) planning: CiPlanningConfig,
    pub(crate) verdict: CiVerdictConfig,
    /// How long a lane slot keeps a build unit its builds stopped using,
    /// counted back from the slot's latest use.
    lane_unit_window_hours: u64,
}

impl Default for CiProjectConfig {
    fn default() -> Self {
        Self {
            pins: PathBuf::new(),
            pr_review_line_limit: None,
            lanes: BTreeMap::new(),
            planning: CiPlanningConfig::default(),
            verdict: CiVerdictConfig::default(),
            lane_unit_window_hours: consts::LANE_UNIT_WINDOW_HOURS,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CiVerdictConfig {
    /// Old test ID prefixes mapped to their current names. Test source moves
    /// change nextest's package and binary prefix without changing the test,
    /// while the executor's journal necessarily still contains the old ID.
    pub(crate) id_aliases: BTreeMap<String, String>,
}

/// Native admission controls supplement catalog scope; they never add a check.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CiGitlabSelection {
    pub(crate) skip_draft: bool,
    pub(crate) pool: Option<String>,
    pub(crate) platform: Option<String>,
    pub(crate) requires: Option<String>,
    pub(crate) unavailable: Option<String>,
    pub(crate) offer_review: bool,
    pub(crate) manual_only: bool,
    pub(crate) request_if: Option<String>,
}

/// A CI lane that is nothing but the work it asks the executor for. Lanes that
/// need more than parameters keep a function; this is what the rest are.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CiLaneConfig {
    pub(crate) gitlab: CiGitlabSelection,
    pub(crate) semantics: Option<CiCheckSemantics>,
    /// The shared cache the lane leases, named the way the runner tags are.
    pub(crate) cache_group: String,
    /// How the lane names itself when it refuses a platform.
    pub(crate) label: String,
    /// Every operating system the lane runs on. Either provider runs it on a
    /// pool of that system, when the provider has one enabled.
    #[serde(deserialize_with = "one_or_many")]
    pub(crate) os: Vec<String>,
    pub(crate) tools: Vec<String>,
    /// Tool readiness commands run before installing tools or restoring caches.
    pub(crate) checks: Vec<CiLaneCheck>,
    /// Paths a predecessor job has to have left in the checkout, and the job
    /// that leaves them. A lane that arrives without them fails minutes in, on
    /// a device, with nothing more informative than a link error.
    pub(crate) left_behind: Vec<String>,
    pub(crate) left_behind_by: String,
    pub(crate) program: String,
    pub(crate) steps: Vec<CiLaneStep>,
    /// Packages selected by the lane's interpreter test command.
    pub(crate) test_packages: Vec<String>,
    /// Pipeline kinds this lane refuses rather than runs. Unscheduled lanes
    /// never reach this. A scheduled lane that declines states its refusal
    /// where the schedule can be checked.
    pub(crate) kinds_refused: BTreeMap<String, String>,
    /// Which role workflow schedules this lane. Roles are a field rather than
    /// a workflow each, because five workflows differing by one string is the
    /// duplication this catalog exists to remove.
    pub(crate) role: String,
    /// Pipeline kinds GitLab runs this lane in. Every lane has a job on both
    /// providers; these two lists decide which of them runs it, so load is
    /// split between their pools. Empty on both means the lane is reachable
    /// only by name, through a dispatch that asks for it.
    pub(crate) kinds_gitlab: Vec<String>,
    /// Pipeline kinds GitHub runs this lane in. Empty turns the GitHub copy off.
    pub(crate) kinds_github: Vec<String>,
    /// Changed paths that schedule this lane in a narrowing pipeline. Full
    /// pipeline kinds and explicit lane requests ignore this filter.
    pub(crate) path_globs: Vec<String>,
    /// Whether the lane reads nothing under
    /// [`consts::CI_ORCHESTRATION_INPUTS`]. A lane that says so is left out of
    /// a change confined to that source, which the lanes owning it check. It
    /// only narrows the lane's default of running on any change, so a lane
    /// naming `path_globs` has nothing to narrow.
    pub(crate) reads_no_orchestration: bool,
    /// The GitHub runner label. An absent value uses the shared pool.
    pub(crate) github_runner: Option<String>,
    /// The protected GitHub runner label used by this lane on `main`.
    pub(crate) github_runner_main: Option<String>,
    /// The GitHub runner label for a priority pull request outside `main`.
    pub(crate) github_runner_priority: Option<String>,
    /// Immutable trusted Cargo target snapshot this lane restores before it
    /// builds. The key names a compatible Cargo invocation, not a revision.
    pub(crate) target_snapshot: Option<String>,
    /// Whether this lane publishes dependency sources on its scope's default
    /// branch. The client's credentials select the bucket on either host.
    #[serde(default)]
    pub(crate) publishes_sources: bool,
    /// Whether this lane runs only for ready pull requests (`merge-request`)
    /// and stays off draft branch pushes (`branch`).
    #[serde(default)]
    pub(crate) ready_only: bool,
    pub(crate) timeout_minutes: u32,
    /// Whether the lane reads the history of the commit it checks out, as a
    /// comparison against an earlier revision does. Without it the lane runs
    /// on the tip alone.
    pub(crate) history: bool,
    pub(crate) artifact: Option<CiLaneArtifact>,
    /// The concurrency group a lane wanting the whole host queues in.
    pub(crate) queue: Option<String>,
    /// Lanes whose artifacts this one consumes. A lane with needs runs after
    /// them and only when at least one of them was selected.
    pub(crate) needs: Vec<String>,
}

fn one_or_many<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(os) => vec![os],
        OneOrMany::Many(os) => os,
    })
}

/// What a lane has left to run in a ready verification that follows its
/// draft's passed run of the same merge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AfterDraft {
    /// The draft ran another plan, or none: the lane runs whole.
    Whole,
    /// The draft ran the same plan, and its suites the draft scope of it: the
    /// lane runs again with each suite less that scope.
    Rest,
    /// The draft ran the same plan and nothing in it narrows to a scope.
    Nothing,
}

impl CiLaneConfig {
    /// Add GitHub jobs to GitLab. Use quarantine for imported pull requests.
    pub(crate) fn gitlab_only_kinds(&self) -> BTreeSet<&str> {
        let mut additional: BTreeSet<_> = self
            .kinds_github
            .iter()
            .map(String::as_str)
            .filter(|kind| !self.kinds_gitlab.iter().any(|own| own == kind))
            .collect();
        if self
            .kinds_github
            .iter()
            .any(|kind| kind == PipelineKind::MergeRequest.name())
            && !self
                .kinds_gitlab
                .iter()
                .any(|kind| kind == PipelineKind::Quarantine.name())
        {
            additional.insert(PipelineKind::Quarantine.name());
        }
        additional
    }

    pub(crate) fn after_draft(&self, gitlab_only: bool) -> AfterDraft {
        let draft = PipelineKind::Branch.name();
        let ready = PipelineKind::Quarantine.name();
        let eligible = self.kinds_gitlab.iter().any(|kind| kind == draft)
            || (gitlab_only && self.kinds_github.iter().any(|kind| kind == draft));
        if !eligible
            || self.gitlab.skip_draft
            || self.gitlab.manual_only
            || self
                .semantics
                .as_ref()
                .and_then(|s| s.automatic_kinds.as_ref())
                .is_some_and(|kinds| !kinds.contains(draft))
            || self
                .steps
                .iter()
                .any(|step| step.args_in(draft) != step.args_in(ready))
        {
            return AfterDraft::Whole;
        }
        if self
            .steps
            .iter()
            .any(|step| step.suite_request(self, step.args_in(ready)).is_some())
        {
            AfterDraft::Rest
        } else {
            AfterDraft::Nothing
        }
    }

    /// Whether a change of `changed` paths reaches what the lane checks: any
    /// change does, unless the lane names the paths it reads.
    pub(crate) fn scheduled_by(&self, name: &str, changed: &[String]) -> Result<bool> {
        if self.path_globs.is_empty() {
            return Ok(true);
        }
        for glob in &self.path_globs {
            let glob = glob::Pattern::new(glob)
                .with_context(|| format!("invalid path glob for CI lane `{name}`"))?;
            if changed
                .iter()
                .any(|path| glob.matches_path(Path::new(path)))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Whether a change is confined to source that implements CI itself. An empty
/// change is not one, so a lane still runs when nothing moved.
pub(crate) fn orchestration_only<'a>(changed: impl IntoIterator<Item = &'a str>) -> bool {
    let mut moved = false;
    for path in changed {
        if !consts::CI_ORCHESTRATION_INPUTS
            .iter()
            .any(|prefix| path.starts_with(prefix))
        {
            return false;
        }
        moved = true;
    }
    moved
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CiLaneStep {
    pub(crate) args: Vec<String>,
    pub(crate) label: String,
    /// What the step needs from the executor, such as a job cap or browser
    /// path. Values can use `{root}` and `{pin.<key>}`. They cannot name the
    /// build directory, which the executor owns.
    pub(crate) env: BTreeMap<String, String>,
    /// The program for this step alone. A lane that installs a target before
    /// using it runs two, so the lane's own `program` is only the default.
    pub(crate) program: Option<String>,
    /// Arguments for one pipeline kind, replacing `args` there. A review ref
    /// and the default branch ask the same question of a gate; a quarantine
    /// run deliberately asks a narrower one.
    pub(crate) args_by_kind: BTreeMap<String, Vec<String>>,
    /// Repeats the step in build-only mode and fails on any unit cargo would
    /// rebuild. The next job of this commit in the same build directory would
    /// rebuild it too. Only a `just test run` step can ask.
    pub(crate) rebuild_check: bool,
}

impl CiLaneStep {
    /// The arguments the step runs with in pipeline `kind`.
    pub(crate) fn args_in(&self, kind: &str) -> &[String] {
        self.args_by_kind.get(kind).unwrap_or(&self.args)
    }

    /// What the step asks of the test suite when `lane` runs it with `args`
    /// through `just test run`; any other step asks nothing of it.
    pub(crate) fn suite_request<'a>(
        &self,
        lane: &CiLaneConfig,
        args: &'a [String],
    ) -> Option<&'a [String]> {
        let program = self.program.as_deref().unwrap_or(lane.program.as_str());
        match args {
            [test, run, request @ ..] if program == "just" && test == "test" && run == "run" => {
                Some(request)
            }
            _ => None,
        }
    }

    /// The test request that runs tests, excluding compile-only steps.
    pub(crate) fn suite_execution_request<'a>(
        &self,
        lane: &CiLaneConfig,
        args: &'a [String],
    ) -> Option<&'a [String]> {
        self.suite_request(lane, args).filter(|request| {
            !request
                .iter()
                .take_while(|arg| arg.as_str() != "--")
                .any(|arg| arg == "--no-run")
        })
    }

    pub(crate) fn miri_request<'a>(
        &self,
        lane: &CiLaneConfig,
        args: &'a [String],
    ) -> Option<&'a [String]> {
        let program = self.program.as_deref().unwrap_or(lane.program.as_str());
        match args {
            [test, miri, request @ ..] if program == "just" && test == "test" && miri == "miri" => {
                Some(request)
            }
            _ => None,
        }
    }
}

/// What a lane leaves for humans or later lanes. Either a `path` in the
/// checkout, or a `report` written for this job alone.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CiLaneArtifact {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    /// The lane's executor captures this report in a fresh directory. GitHub
    /// jobs store it under `RUNNER_TEMP` before releasing the build. Other
    /// runners store it in that build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) report: Option<LaneReport>,
    #[serde(default)]
    pub(crate) when: ArtifactWhen,
}

impl CiLaneArtifact {
    /// Whether a lane that ended this way leaves the artifact.
    pub(crate) fn wanted(&self, failed: bool) -> bool {
        match self.when {
            ArtifactWhen::Always => true,
            ArtifactWhen::Failure => failed,
        }
    }
}

/// A report only the executor can capture for one job.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LaneReport {
    /// The `chromedriver` log and the wrapper's network logs.
    Chromium,
}

impl LaneReport {
    /// The name the catalog and the workflow call this report by.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Chromium => "chromium",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ArtifactWhen {
    #[default]
    Always,
    Failure,
}

/// A tool command that must succeed before the lane can build.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CiLaneCheck {
    pub(crate) args: Vec<String>,
    pub(crate) tool: String,
}

impl CiProjectConfig {
    /// How long a lane slot keeps a build unit its builds stopped using.
    pub(crate) fn lane_unit_window(&self) -> Duration {
        Duration::from_secs(self.lane_unit_window_hours.saturating_mul(60 * 60))
    }

    fn validate_lanes(&self) -> Result<()> {
        for (name, lane) in &self.lanes {
            if !matches!(
                lane.cache_group.as_str(),
                "macos" | "linux" | "windows" | "host"
            ) {
                bail!(
                    "ext.ci.lanes.{name}.cache_group must be macos, linux, windows or host, got `{}`",
                    lane.cache_group
                );
            }
            if lane.program.is_empty() {
                bail!("ext.ci.lanes.{name} must name a program");
            }
            if lane.steps.is_empty() {
                bail!("ext.ci.lanes.{name} must declare at least one step");
            }
            // Every lane names the machine it needs. The GitHub fan-out has one
            // runner pool and it is Linux, so a lane that named none would be
            // scheduled onto it by omission rather than by declaration, and run
            // an emulator recipe with no emulator under it.
            if lane.os.is_empty() {
                bail!("ext.ci.lanes.{name} must name the operating system it runs on");
            }
            if let Some(os) = lane
                .os
                .iter()
                .find(|os| !matches!(os.as_str(), "linux" | "macos" | "windows"))
            {
                bail!("ext.ci.lanes.{name}.os must be linux, macos or windows, got `{os}`");
            }
            for (field, label) in [
                ("github_runner", &lane.github_runner),
                ("github_runner_main", &lane.github_runner_main),
                ("github_runner_priority", &lane.github_runner_priority),
            ] {
                if label
                    .as_deref()
                    .is_some_and(|label| label.trim().is_empty())
                {
                    bail!("ext.ci.lanes.{name}.{field} must not be empty");
                }
            }
            if lane.target_snapshot.as_deref().is_some_and(str::is_empty) {
                bail!("ext.ci.lanes.{name}.target_snapshot must not be empty");
            }
            if lane.publishes_sources
                && !matches!(lane.os.as_slice(), [os] if matches!(os.as_str(), "linux" | "macos"))
            {
                bail!(
                    "ext.ci.lanes.{name}.publishes_sources requires one supported native platform (linux or macos)"
                );
            }
            if lane.label.is_empty() {
                bail!("ext.ci.lanes.{name} must carry a label to refuse under");
            }
            validate_path_globs(&format!("ext.ci.lanes.{name}.path_globs"), &lane.path_globs)?;
            // The flag narrows the lane's default of running on any change. A
            // lane that names the paths it reads has no such default, so the
            // two together would read as a narrowing that never applies.
            if lane.reads_no_orchestration && !lane.path_globs.is_empty() {
                bail!("ext.ci.lanes.{name} cannot set both reads_no_orchestration and path_globs");
            }
            if let Some(semantics) = &lane.semantics {
                if !lane.path_globs.is_empty() && !semantics.path_globs.is_empty() {
                    bail!(
                        "ext.ci.lanes.{name} cannot set both path_globs and semantics.path_globs"
                    );
                }
                validate_path_globs(
                    &format!("ext.ci.lanes.{name}.semantics.path_globs"),
                    &semantics.path_globs,
                )?;
                validate_reports(
                    &format!("ext.ci.lanes.{name}.semantics.reports"),
                    &semantics.reports,
                )?;
            }
            for check in &lane.checks {
                if check.tool.is_empty() {
                    bail!("ext.ci.lanes.{name}.checks must name a tool");
                }
            }
            if let Some(artifact) = &lane.artifact {
                validate_artifact(name, artifact)?;
            }
            if !lane.left_behind.is_empty() && lane.left_behind_by.is_empty() {
                bail!("ext.ci.lanes.{name} must name the job its left_behind paths come from");
            }
            for step in &lane.steps {
                validate_step(name, lane, step)?;
            }
            if !consts::LANE_ROLES.contains(&lane.role.as_str()) {
                bail!(
                    "ext.ci.lanes.{name}.role must be one of {}, got `{}`",
                    consts::LANE_ROLES.join(", "),
                    lane.role
                );
            }
            for (field, listed) in [
                ("kinds_gitlab", lane.kinds_gitlab.as_slice()),
                ("kinds_github", lane.kinds_github.as_slice()),
            ] {
                for kind in listed {
                    if !consts::PIPELINE_KINDS.contains(&kind.as_str()) {
                        bail!("ext.ci.lanes.{name}.{field} names unknown kind `{kind}`");
                    }
                }
            }
            if let Some((github_kind, gitlab_kind)) =
                consts::PAIRED_REVIEW_KINDS.iter().find(|(gh, gl)| {
                    lane.kinds_github.iter().any(|listed| listed == *gh)
                        && lane.kinds_gitlab.iter().any(|listed| listed == *gl)
                })
            {
                if github_kind == gitlab_kind {
                    bail!("ext.ci.lanes.{name} runs review kind `{github_kind}` on both providers");
                }
                bail!(
                    "ext.ci.lanes.{name} runs paired review kinds `{github_kind}` (GitHub) and \
                     `{gitlab_kind}` (GitLab)"
                );
            }
            if lane.ready_only {
                let has_merge_request = lane
                    .kinds_github
                    .iter()
                    .chain(&lane.kinds_gitlab)
                    .any(|kind| kind == "merge-request");
                if !has_merge_request {
                    bail!(
                        "ext.ci.lanes.{name} sets ready_only but does not schedule `merge-request`"
                    );
                }
                if lane
                    .kinds_github
                    .iter()
                    .chain(&lane.kinds_gitlab)
                    .any(|kind| kind == "branch")
                {
                    bail!("ext.ci.lanes.{name} sets ready_only and must not schedule `branch`");
                }
            }
            if lane.timeout_minutes == 0 {
                bail!("ext.ci.lanes.{name} must declare a non-zero timeout_minutes");
            }
        }
        for (name, lane) in &self.lanes {
            for needed in &lane.needs {
                if !self.lanes.contains_key(needed) {
                    bail!("ext.ci.lanes.{name}.needs names `{needed}`, which is not a lane");
                }
                if needed == name {
                    bail!("ext.ci.lanes.{name} cannot need itself");
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.validate_lanes()?;
        for (name, extra) in &self.planning.residuals {
            validate_path_globs(
                &format!("ext.ci.planning.residuals.{name}.semantics.path_globs"),
                &extra.semantics.path_globs,
            )?;
            validate_reports(
                &format!("ext.ci.planning.residuals.{name}.semantics.reports"),
                &extra.semantics.reports,
            )?;
        }
        for (name, extra) in &self.planning.dedicated {
            validate_path_globs(
                &format!("ext.ci.planning.dedicated.{name}.semantics.path_globs"),
                &extra.semantics.path_globs,
            )?;
            validate_reports(
                &format!("ext.ci.planning.dedicated.{name}.semantics.reports"),
                &extra.semantics.reports,
            )?;
        }
        for (old, new) in &self.verdict.id_aliases {
            if old.is_empty() || new.is_empty() || old == new {
                bail!(
                    "ext.ci.verdict.id_aliases must map a non-empty old prefix to a different prefix"
                );
            }
        }
        if self.pins.as_os_str().is_empty()
            || self.pins.is_absolute()
            || self
                .pins
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            bail!("ext.ci.pins must be a project-relative file");
        }
        if self.lane_unit_window_hours == 0 {
            bail!(
                "ext.ci.lane_unit_window_hours must be at least one hour; at zero a lane's \
                 build directory would keep only the unit its latest build touched last"
            );
        }
        Ok(())
    }
}

pub(crate) fn validate_report_id(owner: &str, report_id: &str) -> Result<()> {
    if report_id.is_empty()
        || !report_id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
    {
        bail!("{owner} contains invalid report ID `{report_id}`");
    }
    Ok(())
}

fn validate_reports(owner: &str, reports: &BTreeSet<String>) -> Result<()> {
    for report_id in reports {
        validate_report_id(owner, report_id)?;
    }
    Ok(())
}

fn validate_path_globs(owner: &str, patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        if pattern.is_empty() {
            bail!("{owner} contains an empty glob");
        }
        if pattern.ends_with("/**") {
            bail!(
                "{owner} contains trailing `/**` in `{pattern}`; use `/**/*` so single-component descendants match"
            );
        }
        glob::Pattern::new(pattern).with_context(|| format!("{owner} contains an invalid glob"))?;
    }
    Ok(())
}

/// An artifact comes from one place, either a static checkout path or a
/// captured run report staged for upload by its provider executor.
fn validate_artifact(name: &str, artifact: &CiLaneArtifact) -> Result<()> {
    match (&artifact.path, artifact.report) {
        (Some(path), None) if !path.is_empty() => Ok(()),
        (None, Some(_)) => Ok(()),
        _ => bail!("ext.ci.lanes.{name}.artifact must name either a non-empty path or a report"),
    }
}

/// A step uses only substitutions the lane understands and leaves the build
/// directory to the executor. Compiler caches key on each `CARGO_*` value, so
/// naming the build directory splits keys by checkout.
fn validate_step(name: &str, lane: &CiLaneConfig, step: &CiLaneStep) -> Result<()> {
    for (key, value) in &step.env {
        validate_substitutions(name, key, value)?;
    }
    let by_kind = step.args_by_kind.values().flatten();
    for value in step.args.iter().chain(by_kind) {
        validate_substitutions(name, "an argument", value)?;
    }
    if step.env.contains_key(consts::TARGET_DIR_ENV) {
        bail!(
            "ext.ci.lanes.{name} sets {TARGET_DIR_ENV} in a step; the executor owns the build directory",
            TARGET_DIR_ENV = consts::TARGET_DIR_ENV
        );
    }
    if step.rebuild_check {
        let runs_the_suite = iter::once(&step.args)
            .chain(step.args_by_kind.values())
            .all(|args| step.suite_request(lane, args).is_some());
        if !runs_the_suite {
            bail!("ext.ci.lanes.{name}: a rebuild_check repeats a `just test run` step");
        }
    }
    Ok(())
}

/// `{root}` and `{pin.<key>}` are the whole substitution vocabulary. A typo
/// reaching the runner would stay a literal brace and fail as a missing header
/// or unknown toolchain, not bad config.
fn validate_substitutions(lane: &str, whose: &str, value: &str) -> Result<()> {
    let mut rest = value.replace(consts::ROOT_PLACEHOLDER, "");
    while let Some(start) = rest.find(consts::PIN_PREFIX) {
        let Some(end) = rest[start..].find('}') else {
            bail!(
                "ext.ci.lanes.{lane} leaves {PIN_PREFIX} unclosed in {whose}: `{value}`",
                PIN_PREFIX = consts::PIN_PREFIX
            );
        };
        rest.replace_range(start..=start + end, "");
    }
    if rest.contains('{') {
        bail!(
            "ext.ci.lanes.{lane} names something other than {ROOT_PLACEHOLDER} or \
             {PIN_PREFIX}<key>}} in {whose}: `{value}`",
            PIN_PREFIX = consts::PIN_PREFIX,
            ROOT_PLACEHOLDER = consts::ROOT_PLACEHOLDER
        );
    }
    Ok(())
}

impl KitharaExt {
    pub(crate) fn from_ctx(ctx: &Ctx) -> Result<Self> {
        Self::from_project_config(&ctx.config)
    }

    pub(crate) fn load(root: &Path) -> Result<Self> {
        let config = ProjectConfig::load(root)?;
        Self::from_project_config(&config)
    }

    pub(crate) fn from_project_config(config: &ProjectConfig) -> Result<Self> {
        toml::Value::Table(config.ext.clone())
            .try_into()
            .context("parse project config [ext]")
    }

    pub(crate) fn agent_hook(&self) -> Result<&AgentHookConfig> {
        let config = self
            .agent_hook
            .as_ref()
            .context("ext.agent_hook is not set in .config/xtask.toml")?;
        config.validate()?;
        Ok(config)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct XtaskConfig {
    cache: Option<XtaskCacheConfig>,
}

/// The self-cache view of `.config/xtask.toml`: `ext.xtask.cache` and nothing
/// else. A cached binary must report freshness across schema changes in
/// unowned sections. Otherwise an older generation can never refresh.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CacheDocument {
    ext: CacheExt,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CacheExt {
    xtask: XtaskConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct XtaskCacheConfig {
    pub(crate) extra_inputs: Vec<PathBuf>,
    pub(crate) keep_generations: usize,
    pub(crate) generation_grace_secs: u64,
}

impl XtaskCacheConfig {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        let path = root.join(".config/xtask.toml");
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("read project config {}", path.display()))?;
        let document: CacheDocument = toml::from_str(&text)
            .with_context(|| format!("parse project config {}", path.display()))?;
        let config = document
            .ext
            .xtask
            .cache
            .context("ext.xtask.cache is not set in .config/xtask.toml")?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.keep_generations < 2 {
            bail!("ext.xtask.cache.keep_generations must be at least 2");
        }
        if self.generation_grace_secs == 0 {
            bail!("ext.xtask.cache.generation_grace_secs must be positive");
        }
        for path in &self.extra_inputs {
            if path.as_os_str().is_empty()
                || path.is_absolute()
                || path
                    .components()
                    .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
            {
                bail!(
                    "ext.xtask.cache.extra_inputs must contain project-relative paths: {}",
                    path.display()
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentHookConfig {
    pub(crate) destructive_git_override_env: String,
    pub(crate) routes: Vec<HookRoute>,
}

impl AgentHookConfig {
    fn validate(&self) -> Result<()> {
        if self.destructive_git_override_env.is_empty() {
            bail!("ext.agent_hook.destructive_git_override_env must not be empty");
        }
        if self.routes.is_empty() {
            bail!("ext.agent_hook.routes must not be empty");
        }
        let mut routes = BTreeSet::new();
        for route in &self.routes {
            let compatible = matches!(
                (route.event, route.tool_kind, route.handler),
                (
                    HookEvent::PreToolUse,
                    HookToolKind::Shell,
                    HookHandler::CommandGuard
                ) | (
                    HookEvent::PostToolUse,
                    HookToolKind::FileEdit,
                    HookHandler::FormatEditedPaths
                )
            );
            if !compatible {
                bail!(
                    "ext.agent_hook route {:?}/{:?} is incompatible with handler {:?}",
                    route.event,
                    route.tool_kind,
                    route.handler
                );
            }
            if !routes.insert((route.event, route.tool_kind)) {
                bail!(
                    "ext.agent_hook.routes contains a duplicate {:?}/{:?} route",
                    route.event,
                    route.tool_kind
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum HookEvent {
    PreToolUse,
    PostToolUse,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum HookToolKind {
    Shell,
    FileEdit,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum HookHandler {
    CommandGuard,
    FormatEditedPaths,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HookRoute {
    pub(crate) event: HookEvent,
    pub(crate) tool_kind: HookToolKind,
    pub(crate) handler: HookHandler,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AndroidConfig {
    pub(crate) test_lane: String,
    /// Cargo package compiled into the Android JNI libraries.
    pub(crate) ffi_crate: String,
    /// AAR artifacts the Gradle export is expected to produce.
    pub(crate) aars: Vec<String>,
    /// AVD name used by `android run` when `--avd` is omitted.
    pub(crate) default_avd: String,
    /// Android demo application id installed and launched by `android run`.
    pub(crate) demo_package: String,
    /// Android demo activity component launched by `android run`.
    pub(crate) demo_activity: String,
    /// Android API level passed to `cargo ndk`.
    pub(crate) api_level: String,
    /// Number of boot-completion polls before `android run` gives up.
    pub(crate) boot_wait_attempts: Option<u32>,
    /// Seconds between Android boot-completion polls.
    pub(crate) boot_poll_interval_secs: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReleaseConfig {
    /// Swift package manifest the tag step stamps with the version and the
    /// built framework's checksum, and the publish steps read at the tag.
    pub(crate) manifest: String,
    /// Product name used in generated release titles.
    pub(crate) title: String,
    /// GitHub repo (`owner/name`) that hosts the canonical releases.
    pub(crate) github_repo: String,
    /// Self-hosted `GitLab` instance that mirrors release artifacts.
    pub(crate) gitlab_host: String,
    /// `GitLab` project: numeric id or `group/name` path.
    pub(crate) gitlab_project: String,
    /// Generic package name in the `GitLab` registry.
    pub(crate) gitlab_package: String,
    /// Tag the rolling build channel replaces on every nightly run. Empty
    /// disables that channel.
    pub(crate) nightly_tag: String,
    /// Rust core plus its `UniFFI` binding, consumed as the Swift package's
    /// binary target.
    pub(crate) core_asset: String,
    /// Swift layer merged into the framework for manual drag-in consumers.
    /// Empty disables that channel.
    pub(crate) merged_asset: String,
    /// Other required CI-built artifacts published with the Apple
    /// frameworks, such as Android AARs.
    pub(crate) platform_assets: Vec<String>,
    /// Documentation channels, keyed by the platform that renders them. Each
    /// names the directory a `doc` recipe writes, the zip it is published as,
    /// and where the Pages site serves it.
    pub(crate) docs: BTreeMap<String, DocsChannel>,
    /// WebAssembly channel: zip name for the trunk `dist` bundle the Pages site
    /// serves at its root, with the release section added to the player page.
    pub(crate) wasm_asset: String,
    /// Workspace-relative trunk `dist` dir zipped into [`Self::wasm_asset`]
    /// (the `just platform wasm build` output).
    pub(crate) wasm_dist: String,
    /// Studio bundle zip name. Empty disables the studio.
    pub(crate) wasm_app_asset: String,
    /// Workspace-relative `dist` dir zipped into [`Self::wasm_app_asset`].
    pub(crate) wasm_app_dist: String,
    /// Relative Pages directory the studio is served from.
    pub(crate) wasm_app_pages_path: String,
    /// Branch GitHub Pages classic serves from (force-orphan deploy of the
    /// site).
    pub(crate) pages_branch: String,
    /// How `CHANGELOG.md` is rendered from commit subjects.
    pub(crate) changelog: ChangelogConfig,
    /// Seconds before `GitLab` API curl requests time out.
    pub(crate) http_timeout_secs: Option<u64>,
    /// Seconds before `GitLab` package upload curl requests time out.
    pub(crate) upload_timeout_secs: Option<u64>,
    /// Named packaging profiles. A lane names one; nothing infers it.
    pub(crate) packages: BTreeMap<String, PackageProfile>,
    /// Named delivery channels. A lane names one; nothing infers it.
    pub(crate) channels: BTreeMap<String, ChannelProfile>,
}

impl ReleaseConfig {
    pub(crate) fn package(&self, name: &str) -> Result<&PackageProfile> {
        self.packages
            .get(name)
            .with_context(|| format!("ext.release.packages.{name} is not defined"))
    }

    pub(crate) fn docs_channel(&self, name: &str) -> Result<&DocsChannel> {
        self.docs
            .get(name)
            .with_context(|| format!("ext.release.docs.{name} is not defined"))
    }

    /// Every published documentation zip, in a stable order.
    pub(crate) fn docs_assets(&self) -> impl Iterator<Item = &str> {
        self.docs
            .values()
            .map(|channel| channel.asset.as_str())
            .filter(|name| !name.is_empty())
    }

    /// Every artifact the release build jobs hand to the publish job, in the
    /// order a release lists them.
    pub(crate) fn assets(&self) -> impl Iterator<Item = &str> {
        [
            self.core_asset.as_str(),
            self.merged_asset.as_str(),
            self.wasm_asset.as_str(),
            self.wasm_app_asset.as_str(),
        ]
        .into_iter()
        .chain(self.platform_assets.iter().map(String::as_str))
        .chain(self.docs_assets())
        .filter(|name| !name.is_empty())
    }

    pub(crate) fn channel(&self, name: &str) -> Result<&ChannelProfile> {
        self.channels
            .get(name)
            .with_context(|| format!("ext.release.channels.{name} is not defined"))
    }

    pub(crate) fn asset_name(&self, key: AssetKey) -> &str {
        match key {
            AssetKey::Core => &self.core_asset,
            AssetKey::Merged => &self.merged_asset,
            AssetKey::Wasm => &self.wasm_asset,
        }
    }
}

/// One rendered documentation set: the directory a `doc` recipe writes, the
/// zip that directory is published as, and where the Pages site serves it.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DocsChannel {
    /// Zip name uploaded as a release asset.
    pub(crate) asset: String,
    /// Workspace-relative directory zipped into [`Self::asset`].
    pub(crate) archive: String,
    /// Name the Pages site lists the documentation under.
    pub(crate) label: String,
    /// Pages site path the archive's contents are served under.
    pub(crate) pages_path: String,
    /// Page inside [`Self::pages_path`] a reader lands on.
    pub(crate) entry: String,
}

/// The git-cliff render of `CHANGELOG.md`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ChangelogConfig {
    /// Workspace-relative git-cliff configuration.
    pub(crate) config: String,
    /// Workspace-relative file the render is written to.
    pub(crate) output: String,
    /// Release tag the rendered history starts after; everything before it is
    /// hand-written in the configuration's footer.
    pub(crate) base: String,
}

/// One packaged artifact, named by what it carries rather than by file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssetKey {
    Core,
    Merged,
    Wasm,
}

/// What a packaging run collects. The pipeline, not the profile, decides
/// whether the built framework must match a version. One job builds assets
/// for both versioned releases and unversioned rolling nightlies.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PackageProfile {
    pub(crate) assets: Vec<AssetKey>,
}

/// One step of delivery. Naming the steps individually is what lets a channel
/// be data the config carries rather than a branch the code takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PublishStep {
    Tag,
    Retained,
    NightlyRetained,
    Pages,
    Crates,
}

/// What a delivery channel requires before it runs and what it then does.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ChannelProfile {
    /// Whether `KITHARA_RELEASE_VERSION` must be set and agree with every
    /// published crate's version at the built commit.
    pub(crate) requires_version: bool,
    /// Whether every retained asset must be present, or only those that are.
    pub(crate) require_all_assets: bool,
    pub(crate) tokens: Vec<String>,
    pub(crate) steps: Vec<PublishStep>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PublishConfig {
    /// Generated workspace-hack crate, stripped from published manifests.
    pub(crate) workspace_hack_crate: String,
    /// Delay in seconds between crate uploads when `--delay` is omitted.
    pub(crate) delay_secs: Option<u64>,
    /// New crates crates.io registers for one uploader at once.
    pub(crate) new_crate_burst: Option<usize>,
    /// Seconds crates.io makes one uploader wait between new crates once the
    /// burst is spent.
    pub(crate) new_crate_interval_secs: Option<u64>,
    /// Seconds before crates.io availability checks time out.
    pub(crate) http_timeout_secs: Option<u64>,
    /// User-agent sent to the registry when checking crate availability.
    pub(crate) user_agent: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AppleConfig {
    /// Simulator name used by `apple run` when `--simulator` is omitted.
    pub(crate) default_simulator: String,
    /// Xcode scheme used by `apple run` when `--scheme` is omitted.
    pub(crate) default_scheme: String,
    /// Bundle id launched by `apple run`.
    pub(crate) demo_bundle_id: String,
    /// Symbol substrings forbidden in Apple release `XCFramework` slices.
    pub(crate) banned_symbol_needles: Vec<String>,
    /// Symbol substrings proving the Apple backend is linked in every slice.
    pub(crate) apple_proof_needles: Vec<String>,
    /// DocC documentation-extension generator configuration.
    pub(crate) docgen: DocgenConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DocgenConfig {
    /// Cargo package whose rustdoc JSON is the documentation source. The JSON
    /// filename stem is this name with dashes replaced by underscores.
    pub(crate) package: String,
    /// Features enabled for the rustdoc JSON build.
    pub(crate) features: Vec<String>,
    /// DocC module name used in the generated extension page headers.
    pub(crate) module: String,
    /// Workspace-relative directory the generated `.md` extensions are written
    /// to (a `.docc` catalog subfolder; gitignored, rebuilt by
    /// `just platform apple doc`).
    pub(crate) output_dir: String,
    /// facade DocC symbol -> Rust type allowlist/mapping.
    pub(crate) symbols: Vec<DocgenSymbol>,
    /// Workspace-relative Swift source dirs whose every `public`/`open`
    /// declaration must carry a `///` doc comment. Enforced by
    /// `apple docgen --check` so no public symbol ships undocumented.
    pub(crate) swift_dirs: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocgenSymbol {
    /// DocC symbol name in the facade module (for example `TrackStatus`).
    pub(crate) docc: String,
    /// Rust type name in the rustdoc JSON (for example `FfiTrackStatus`).
    pub(crate) rust: String,
}

/// The trimmed `value` of `ext.{section}.{key}`, or an error pointing at the
/// config section to fill in when it is blank.
///
/// # Errors
/// Returns an error when `value` is empty or whitespace.
pub(crate) fn require_ext_str<'a>(section: &str, value: &'a str, key: &str) -> Result<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!(
            "ext.{section}.{key} is not set; fill in the [ext.{section}] section of .config/xtask.toml"
        );
    }
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kithara_devtools::Ctx;
    use tempfile::TempDir;

    use super::{AssetKey, KitharaExt, ProjectConfig, PublishStep, XtaskCacheConfig};
    use crate::consts;

    fn config_root(body: &str) -> (TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("create fixture root");
        let root = temp.path().to_path_buf();
        std::fs::create_dir_all(root.join(".config")).expect("create config dir");
        std::fs::write(root.join(".config/xtask.toml"), body).expect("write project config");
        (temp, root)
    }

    fn ctx_from_config(text: &str) -> Ctx {
        Ctx::new(
            PathBuf::new(),
            toml::from_str(text).expect("parse project config"),
        )
    }

    /// A workspace declaring one lane `suite` with the given step, and the
    /// given further keys in the lane's table.
    fn lane_config(keys: &str, step: &str) -> Ctx {
        ctx_from_config(&format!(
            r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.suite]
cache_group = "linux"
label = "Linux"
os = "linux"
program = "just"
{keys}
steps = [{step}]
role = "gate"
timeout_minutes = 30
"#
        ))
    }

    /// A lane's build directory follows one checkout, so the mtimes cargo
    /// reads are honest and no lane chooses another way to judge them.
    #[test]
    fn a_lane_does_not_choose_how_its_build_is_judged_fresh() {
        let error = KitharaExt::from_ctx(&lane_config(
            r#"freshness = "checksum""#,
            r#"{ args = ["test", "run"], label = "suite" }"#,
        ))
        .expect_err("freshness is no lane's choice");

        assert!(format!("{error:#}").contains("freshness"), "{error:#}");
    }

    /// The flag narrows the lane's default of running on any change. A lane
    /// that names the paths it reads has no such default, so the two cannot
    /// be combined.
    #[test]
    fn the_orchestration_narrowing_needs_the_default_it_narrows() {
        let validate = |keys: &str| {
            KitharaExt::from_ctx(&lane_config(
                keys,
                r#"{ args = ["test", "run"], label = "suite" }"#,
            ))
            .expect("parse kithara extension")
            .ci
            .validate()
        };
        validate("reads_no_orchestration = true")
            .expect("a lane with no path globs narrows the default it has");
        let error = validate("reads_no_orchestration = true\npath_globs = [\"crates/**/*\"]")
            .expect_err("a lane that names its paths has no default to narrow");
        assert!(
            format!("{error:#}").contains("reads_no_orchestration"),
            "{error:#}"
        );
    }

    /// An artifact comes from a checkout path or from a report `ci lane`
    /// captures, never both or neither, and GitLab runs no lane with a report.
    #[test]
    fn an_artifact_names_one_source_and_a_report_stays_off_gitlab() {
        let validate = |keys: &str| {
            KitharaExt::from_ctx(&lane_config(
                keys,
                r#"{ args = ["test", "wasm"], label = "suite" }"#,
            ))
            .expect("parse kithara extension")
            .ci
            .validate()
        };
        let parsed = KitharaExt::from_ctx(&lane_config(
            r#"artifact = { name = "driver", report = "chromium", when = "failure" }"#,
            r#"{ args = ["test", "wasm"], label = "suite" }"#,
        ))
        .expect("parse kithara extension");
        let artifact = parsed.ci.lanes["suite"]
            .artifact
            .as_ref()
            .expect("the lane names its artifact");
        assert_eq!(artifact.report, Some(super::LaneReport::Chromium));
        assert_eq!(artifact.path, None);
        assert_eq!(
            serde_json::to_value(super::LaneReport::Chromium).expect("serialize a report"),
            super::LaneReport::Chromium.name(),
            "the matrix carries a report under the name its executor ends a copy with"
        );

        validate(r#"artifact = { name = "driver", report = "chromium", when = "failure" }"#)
            .expect("a GitHub-only lane captures a report");
        validate(
            "kinds_gitlab = [\"merge-request\"]\nartifact = { name = \"driver\", report = \"chromium\", when = \"failure\" }",
        )
        .expect("a GitLab MR lane also stages a Chromium report");
        validate(r#"artifact = { name = "log", path = "target/log" }"#)
            .expect("a checkout path is an artifact");
        for (keys, refusal) in [
            (
                r#"artifact = { name = "driver", path = "target/log", report = "chromium" }"#,
                "either a non-empty path or a report",
            ),
            (
                r#"artifact = { name = "driver" }"#,
                "either a non-empty path or a report",
            ),
            (
                r#"artifact = { name = "driver", path = "" }"#,
                "either a non-empty path or a report",
            ),
        ] {
            let error = validate(keys).expect_err(keys);
            assert!(format!("{error:#}").contains(refusal), "{keys}: {error:#}");
        }
    }

    /// A rebuild check repeats a `just test run` step building only; any other
    /// step has no cargo status lines to read.
    #[test]
    fn a_rebuild_check_repeats_a_suite_alone() {
        let validate = |step: &str| {
            KitharaExt::from_ctx(&lane_config("", step))
                .expect("parse kithara extension")
                .ci
                .validate()
        };

        validate(
            r#"{ args = ["test", "run", "--timings"], label = "suite", rebuild_check = true }"#,
        )
        .expect("a suite checks its rebuild");
        for step in [
            r#"{ args = ["lint"], label = "lint", rebuild_check = true }"#,
            r#"{ args = ["test", "run"], label = "suite", rebuild_check = true, args_by_kind = { quarantine = ["lint"] } }"#,
            r#"{ args = ["test", "run"], label = "suite", rebuild_check = true, program = "cargo" }"#,
        ] {
            let error = validate(step).expect_err(step);
            assert!(error.to_string().contains("rebuild_check"), "{error}");
        }
    }

    #[test]
    fn release_assets_are_named_by_layer() {
        let ctx = ctx_from_config(
            r#"
[ext.release]
core_asset = "KitharaFFIInternal.xcframework.zip"
merged_asset = "Kithara.xcframework.zip"
"#,
        );

        let ext = KitharaExt::from_ctx(&ctx).expect("parse kithara extension");

        assert_eq!(ext.release.core_asset, "KitharaFFIInternal.xcframework.zip");
        assert_eq!(ext.release.merged_asset, "Kithara.xcframework.zip");
    }

    #[test]
    fn a_packaging_profile_names_its_assets() {
        let ctx = ctx_from_config(
            r#"
[ext.release]
core_asset = "KitharaFFIInternal.xcframework.zip"
merged_asset = "Kithara.xcframework.zip"

[ext.release.packages.snapshot]
assets = ["merged"]
"#,
        );

        let ext = KitharaExt::from_ctx(&ctx).expect("parse kithara extension");

        let profile = ext.release.package("snapshot").expect("snapshot profile");

        assert_eq!(profile.assets, vec![AssetKey::Merged]);
    }

    #[test]
    fn a_release_channel_tags_before_it_publishes() {
        let ctx = ctx_from_config(
            r#"
[ext.release.channels.release]
requires_version = true
require_all_assets = true
tokens = ["CARGO_REGISTRY_TOKEN", "GH_TOKEN", "GITLAB_TOKEN"]
steps = ["tag", "retained", "pages", "crates"]

[ext.release.channels.nightly]
requires_version = false
require_all_assets = false
tokens = ["GH_TOKEN", "GITLAB_TOKEN"]
steps = ["nightly_retained"]
"#,
        );

        let ext = KitharaExt::from_ctx(&ctx).expect("parse kithara extension");

        let release = ext.release.channel("release").expect("release channel");
        assert!(release.requires_version);
        assert!(release.require_all_assets);
        assert_eq!(
            release.tokens,
            ["CARGO_REGISTRY_TOKEN", "GH_TOKEN", "GITLAB_TOKEN"]
        );
        assert_eq!(
            release.steps,
            vec![
                PublishStep::Tag,
                PublishStep::Retained,
                PublishStep::Pages,
                PublishStep::Crates
            ]
        );

        let nightly = ext.release.channel("nightly").expect("nightly channel");
        assert!(!nightly.requires_version);
        assert!(!nightly.require_all_assets);
        assert_eq!(nightly.tokens, ["GH_TOKEN", "GITLAB_TOKEN"]);
        assert_eq!(nightly.steps, vec![PublishStep::NightlyRetained]);
    }

    // Both providers carry every lane, so a macOS lane can name GitHub kinds:
    // GitHub runs it once it has an enabled macOS pool.
    #[test]
    fn a_macos_lane_may_declare_a_github_schedule() {
        let ctx = ctx_from_config(
            r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.apple-thing]
cache_group = "macos"
label = "Apple"
os = "macos"
program = "just"
steps = [{ args = ["test"], label = "suite" }]
role = "platforms"
kinds_gitlab = ["nightly"]
kinds_github = ["nightly"]
timeout_minutes = 30
"#,
        );

        KitharaExt::from_ctx(&ctx)
            .expect("parse kithara extension")
            .ci
            .validate()
            .expect("a macOS lane may name GitHub kinds");
    }

    #[test]
    fn only_a_supported_native_lane_may_publish_the_source_layer() {
        let declared = |cache_group: &str, os: &str| {
            let ctx = ctx_from_config(&format!(
                r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.publisher]
cache_group = "{cache_group}"
label = "Publisher"
os = {os}
program = "just"
role = "gate"
timeout_minutes = 60
steps = [{{ args = ["lint", "full"], label = "lint" }}]
publishes_sources = true
"#
            ));
            KitharaExt::from_ctx(&ctx)
                .expect("parse kithara extension")
                .ci
                .validate()
        };

        for (cache_group, os) in [
            ("linux", r#""linux""#),
            ("macos", r#""macos""#),
            ("linux", r#"["linux"]"#),
            ("macos", r#"["macos"]"#),
        ] {
            declared(cache_group, os).expect("a supported native lane may publish");
        }
        for (cache_group, os) in [
            ("windows", r#""windows""#),
            ("host", r#"["macos", "linux"]"#),
            ("host", r#"["linux", "windows"]"#),
            ("host", r#"["macos", "windows"]"#),
        ] {
            let refusal = declared(cache_group, os).expect_err(os);
            assert!(
                refusal.to_string().contains("publishes_sources"),
                "the refusal must name the field: {refusal}"
            );
        }
    }

    /// Every CI role validates its lanes before any lane starts. A rejected
    /// shipped config fails the whole run with no lane verdict.
    #[test]
    fn the_shipped_ci_config_validates() {
        let root = crate::testing::workspace::root();
        KitharaExt::load(&root)
            .expect("parse the shipped kithara extension")
            .ci
            .validate()
            .unwrap_or_else(|error| panic!("the shipped [ext.ci] is refused: {error:#}"));
    }

    #[test]
    fn github_runner_labels_reject_empty_and_non_string_values() {
        for field in [
            "github_runner",
            "github_runner_main",
            "github_runner_priority",
        ] {
            for value in [r#""""#, r#""   ""#] {
                let ctx = lane_config(
                    &format!("{field} = {value}"),
                    r#"{ args = ["test"], label = "suite" }"#,
                );
                let error = KitharaExt::from_ctx(&ctx)
                    .unwrap()
                    .ci
                    .validate()
                    .unwrap_err();
                assert!(error.to_string().contains(field), "{error}");
            }
            let ctx = lane_config(
                &format!("{field} = 7"),
                r#"{ args = ["test"], label = "suite" }"#,
            );
            assert!(KitharaExt::from_ctx(&ctx).is_err(), "{field}");
        }
    }

    #[test]
    fn a_lane_may_name_every_operating_system_it_runs_on() {
        let ctx = ctx_from_config(
            r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.device]
cache_group = "host"
label = "Android"
os = ["macos", "linux"]
program = "just"
steps = [{ args = ["test"], label = "suite" }]
role = "platforms"
kinds_gitlab = ["nightly"]
timeout_minutes = 30
"#,
        );

        let ci = KitharaExt::from_ctx(&ctx)
            .expect("parse kithara extension")
            .ci;
        ci.validate().expect("a lane may run on two machines");
        assert_eq!(ci.lanes["device"].os, ["macos", "linux"]);
        assert!(ci.lanes["device"].os.iter().any(|os| os == "linux"));
    }

    /// The compiler cache keys on each `CARGO_*` value. Naming a build
    /// directory, even `<checkout>/target`, splits keys by checkout. The
    /// executor owns the build directory: Cargo finds `<checkout>/target` by
    /// itself.
    #[test]
    fn a_lane_step_may_not_name_the_build_directory() {
        for target in ["{root}/target", "/elsewhere"] {
            let ctx = ctx_from_config(&format!(
                r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.suite]
cache_group = "linux"
label = "Linux"
os = "linux"
program = "just"
steps = [{{ args = ["test"], label = "suite", env = {{ {name} = "{target}" }} }}]
role = "gate"
timeout_minutes = 30
"#,
                name = consts::TARGET_DIR_ENV,
            ));

            let error = KitharaExt::from_ctx(&ctx)
                .expect("parse kithara extension")
                .ci
                .validate()
                .expect_err("the executor owns the build directory");
            assert!(
                error.to_string().contains(consts::TARGET_DIR_ENV),
                "the refusal must name the variable: {error}"
            );
        }
    }

    #[test]
    fn an_unknown_publish_step_fails_the_config() {
        let ctx = ctx_from_config(
            r#"
[ext.release.channels.release]
steps = ["retaind"]
"#,
        );

        assert!(KitharaExt::from_ctx(&ctx).is_err());
    }

    #[test]
    fn an_unknown_asset_key_fails_the_config() {
        let ctx = ctx_from_config(
            r#"
[ext.release.packages.snapshot]
assets = ["mergd"]
"#,
        );

        assert!(KitharaExt::from_ctx(&ctx).is_err());
    }

    #[test]
    fn an_unknown_profile_name_is_an_error_not_a_default() {
        let ctx = ctx_from_config(
            r#"
[ext.release.packages.release]
assets = ["core", "merged"]
"#,
        );

        let ext = KitharaExt::from_ctx(&ctx).expect("parse kithara extension");

        assert!(ext.release.package("snapshot").is_err());
    }

    #[test]
    fn unknown_ext_sibling_sections_are_passthrough() {
        let ctx = ctx_from_config(
            r#"
[ext.android]
ffi_crate = "kithara-ffi"

[ext.local_tool]
enabled = true
"#,
        );

        let ext = KitharaExt::from_ctx(&ctx).expect("parse kithara extension");

        assert_eq!(ext.android.ffi_crate, "kithara-ffi");
    }

    #[test]
    fn known_ext_sections_reject_unknown_fields() {
        let ctx = ctx_from_config(
            r#"
[ext.android]
ffi_crate = "kithara-ffi"
typo = true
"#,
        );

        let error = KitharaExt::from_ctx(&ctx).expect_err("android typo fails");
        let message = format!("{error:#}");

        assert!(
            message.contains("typo"),
            "error did not mention offending token: {message}"
        );
    }

    #[test]
    fn migrated_xtask_ext_fields_parse() {
        let ctx = ctx_from_config(
            r#"
[ext.publish]
workspace_hack_crate = "kithara-workspace-hack"
delay_secs = 20
http_timeout_secs = 20
user_agent = "kithara-xtask-publish"

[ext.release]
manifest = "Package.swift"
title = "Kithara"
github_repo = "zvuk/kithara"
gitlab_host = "gitlab.zvq.me"
gitlab_project = "disrupt/kithara"
gitlab_package = "kithara"
core_asset = "KitharaFFIInternal.xcframework.zip"
http_timeout_secs = 60
upload_timeout_secs = 600

[ext.android]
ffi_crate = "kithara-ffi"
test_lane = "android"
aars = ["kithara.aar"]
default_avd = "Pixel_6"
demo_package = "com.kithara.example"
demo_activity = "com.kithara.example.MainActivity"
api_level = "26"
boot_wait_attempts = 120
boot_poll_interval_secs = 1

[ext.apple]
default_simulator = "iPhone 17 Pro Max"
default_scheme = "KitharaDemo_iOS"
demo_bundle_id = "com.kithara.demo"
banned_symbol_needles = ["symphonia_bundle_"]
apple_proof_needles = ["AppleCodec"]
"#,
        );

        let ext = KitharaExt::from_ctx(&ctx).expect("parse kithara extension");

        assert_eq!(ext.publish.delay_secs, Some(20));
        assert_eq!(ext.publish.http_timeout_secs, Some(20));
        assert_eq!(ext.release.manifest, "Package.swift");
        assert_eq!(ext.release.title, "Kithara");
        assert_eq!(ext.release.http_timeout_secs, Some(60));
        assert_eq!(ext.release.upload_timeout_secs, Some(600));
        assert_eq!(ext.android.test_lane, "android");
        assert_eq!(ext.android.default_avd, "Pixel_6");
        assert_eq!(ext.android.boot_wait_attempts, Some(120));
        assert_eq!(ext.android.boot_poll_interval_secs, Some(1));
        assert_eq!(ext.apple.default_simulator, "iPhone 17 Pro Max");
        assert_eq!(ext.apple.default_scheme, "KitharaDemo_iOS");
        assert_eq!(ext.apple.demo_bundle_id, "com.kithara.demo");
        assert_eq!(ext.apple.banned_symbol_needles, ["symphonia_bundle_"]);
        assert_eq!(ext.apple.apple_proof_needles, ["AppleCodec"]);
    }

    #[test]
    fn migrated_xtask_ext_fields_reject_unknown_fields() {
        let ctx = ctx_from_config(
            r#"
[ext.apple]
default_simulator = "iPhone 17 Pro Max"
default_scheme = "KitharaDemo_iOS"
demo_bundle_id = "com.kithara.demo"
banned_symbol_needles = ["symphonia_bundle_"]
apple_proof_needles = ["AppleCodec"]
typo = true
"#,
        );

        let error = KitharaExt::from_ctx(&ctx).expect_err("apple typo fails");
        let message = format!("{error:#}");

        assert!(
            message.contains("typo"),
            "error did not mention offending token: {message}"
        );
    }

    #[test]
    fn hook_section_is_required_and_typed() {
        let ctx = ctx_from_config(
            r#"
[ext.agent_hook]
destructive_git_override_env = "KITHARA_AGENT_ALLOW_DESTRUCTIVE_GIT"

[[ext.agent_hook.routes]]
event = "pre-tool-use"
tool_kind = "shell"
handler = "command-guard"
"#,
        );

        let ext = KitharaExt::from_ctx(&ctx).expect("parse kithara extension");
        let hook = ext.agent_hook().expect("resolve agent hook config");

        assert_eq!(hook.routes.len(), 1);
    }

    #[test]
    fn missing_hook_section_fails_resolution() {
        let ctx = ctx_from_config("");
        let ext = KitharaExt::from_ctx(&ctx).expect("parse empty extension");

        assert!(ext.agent_hook().is_err());
    }

    #[test]
    fn hook_routes_reject_incompatible_handler_types() {
        let ctx = ctx_from_config(
            r#"
[ext.agent_hook]
destructive_git_override_env = "KITHARA_AGENT_ALLOW_DESTRUCTIVE_GIT"

[[ext.agent_hook.routes]]
event = "pre-tool-use"
tool_kind = "file-edit"
handler = "command-guard"
"#,
        );
        let ext = KitharaExt::from_ctx(&ctx).expect("parse hook extension");

        let error = ext
            .agent_hook()
            .expect_err("incompatible hook handler must fail");

        assert!(format!("{error:#}").contains("incompatible"));
    }

    #[test]
    fn cache_policy_loads_across_schema_drift_it_does_not_own() {
        let (_temp, root) = config_root(
            r#"
[ext.xtask.cache]
extra_inputs = ["justfile"]
keep_generations = 2
generation_grace_secs = 3600

[ext.apple]
default_simulator = "iPhone 17 Pro Max"
field_from_a_later_schema = true

[[health.feature_invariants]]
when_feature = "resample"
always = ["kithara/resample-glide"]
"#,
        );

        let config = XtaskCacheConfig::load(&root).expect("load cache policy");

        assert_eq!(config.keep_generations, 2);
        assert_eq!(config.extra_inputs, [PathBuf::from("justfile")]);
    }

    #[test]
    fn self_cache_reads_inline_settings_without_opening_unavailable_fragments() {
        let cache = r#"
extra_inputs = ["justfile", "xtask"]
keep_generations = 3
generation_grace_secs = 900
"#;
        let (_temp, root) = config_root(&format!(
            "include = ['xtask/missing.toml']\n[ext.xtask.cache]\n{cache}"
        ));

        assert!(ProjectConfig::load_document(&root).is_err());
        let actual = XtaskCacheConfig::load(&root).expect("inline cache settings");
        let expected: XtaskCacheConfig = toml::from_str(cache).expect("cache settings");
        assert_eq!(actual.extra_inputs, expected.extra_inputs);
        assert_eq!(actual.keep_generations, expected.keep_generations);
        assert_eq!(actual.generation_grace_secs, expected.generation_grace_secs);
    }

    #[test]
    fn unparsable_project_config_is_a_parse_error() {
        let (_temp, root) = config_root("this is not valid TOML\n");

        let error = XtaskCacheConfig::load(&root).expect_err("invalid TOML fails");

        assert!(format!("{error:#}").contains("parse"));
    }

    #[test]
    fn self_cache_requires_the_section_in_the_root_document() {
        let (_temp, root) = config_root("include = ['cache.toml']\n");
        std::fs::write(
            root.join(".config/cache.toml"),
            "[ext.xtask.cache]\nextra_inputs = []\nkeep_generations = 2\ngeneration_grace_secs = 900\n",
        )
        .expect("cache fragment");

        let error = XtaskCacheConfig::load(&root).expect_err("missing inline cache settings");
        assert!(error.to_string().contains("ext.xtask.cache is not set"));
    }

    #[test]
    fn owned_self_cache_section_rejects_unknown_fields() {
        let (_temp, root) = config_root(
            r#"
[ext.xtask.cache]
extra_inputs = []
keep_generations = 2
generation_grace_secs = 3600
typo = true
"#,
        );

        let error = XtaskCacheConfig::load(&root).expect_err("cache typo fails");

        assert!(format!("{error:#}").contains("typo"));
    }

    #[test]
    fn a_lane_slot_keeps_a_day_of_units_unless_the_project_says_otherwise() {
        let unset = KitharaExt::from_ctx(&ctx_from_config(
            r#"
[ext.ci]
pins = "ci-pins.toml"
"#,
        ))
        .expect("parse kithara extension");
        let named = KitharaExt::from_ctx(&ctx_from_config(
            r#"
[ext.ci]
pins = "ci-pins.toml"
lane_unit_window_hours = 6
"#,
        ))
        .expect("parse kithara extension");

        assert_eq!(unset.ci.lane_unit_window_hours, 24);
        assert_eq!(named.ci.lane_unit_window_hours, 6);
        named.ci.validate().expect("a window of hours is valid");
    }

    #[test]
    fn a_lane_slot_window_of_zero_hours_is_refused() {
        let ext = KitharaExt::from_ctx(&ctx_from_config(
            r#"
[ext.ci]
pins = "ci-pins.toml"
lane_unit_window_hours = 0
"#,
        ))
        .expect("parse kithara extension");

        let error = ext
            .ci
            .validate()
            .expect_err("a zero window keeps nothing but the latest build");
        assert!(
            error.to_string().contains("lane_unit_window_hours"),
            "the error must name the key: {error}"
        );
    }

    #[test]
    fn each_provider_reads_only_its_own_membership() {
        for (declaration, expected) in [
            ("", Vec::new()),
            ("kinds_github = []", Vec::new()),
            (
                "kinds_github = [\"main\", \"nightly\"]",
                vec!["main".to_owned(), "nightly".to_owned()],
            ),
        ] {
            let lane: super::CiLaneConfig = toml::from_str(&format!(
                "kinds_gitlab = [\"weekly\"]\nhistory = true\n{declaration}\n"
            ))
            .expect("the lane parses");
            assert_eq!(lane.kinds_github, expected);
            assert_eq!(lane.kinds_gitlab, ["weekly"]);
            assert!(lane.history);
        }
    }

    #[test]
    fn an_explicit_github_declination_allows_a_gitlab_only_machine() {
        let ctx = ctx_from_config(
            r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.apple-thing]
cache_group = "macos"
label = "Apple"
os = "macos"
program = "just"
steps = [{ args = ["test"], label = "suite" }]
role = "platforms"
kinds_gitlab = ["weekly"]
kinds_github = []
timeout_minutes = 30
history = true
"#,
        );
        let ci = KitharaExt::from_ctx(&ctx)
            .expect("parse kithara extension")
            .ci;
        ci.validate().expect("GitLab owns the macOS schedule");
        assert!(ci.lanes["apple-thing"].kinds_github.is_empty());
        assert!(ci.lanes["apple-thing"].history);
    }

    #[test]
    fn an_explicit_github_membership_still_rejects_unknown_kinds() {
        let ctx = ctx_from_config(
            r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.suite]
cache_group = "linux"
label = "Linux"
os = "linux"
program = "just"
steps = [{ args = ["test"], label = "suite" }]
role = "gate"
kinds_gitlab = ["weekly"]
kinds_github = ["unknown"]
timeout_minutes = 30
"#,
        );
        let error = KitharaExt::from_ctx(&ctx)
            .expect("parse kithara extension")
            .ci
            .validate()
            .expect_err("an explicit membership must use known pipeline kinds");
        assert!(
            error
                .to_string()
                .contains("kinds_github names unknown kind"),
            "{error}"
        );
    }

    #[test]
    fn a_review_kind_belongs_to_one_provider() {
        let validate = |kinds_gitlab: &str, kinds_github: &str| {
            let toml = format!(
                r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.suite]
cache_group = "linux"
label = "Linux"
os = "linux"
program = "just"
steps = [{{ args = ["test"], label = "suite" }}]
role = "gate"
kinds_gitlab = {kinds_gitlab}
kinds_github = {kinds_github}
timeout_minutes = 30
"#
            );
            KitharaExt::from_ctx(&ctx_from_config(&toml))
                .expect("parse kithara extension")
                .ci
                .validate()
        };

        for (gl, gh, expected) in [
            (
                r#"["quarantine", "main"]"#,
                r#"["main", "quarantine"]"#,
                "ext.ci.lanes.suite runs review kind `quarantine` on both providers",
            ),
            (
                r#"["branch", "main"]"#,
                r#"["branch"]"#,
                "ext.ci.lanes.suite runs review kind `branch` on both providers",
            ),
            (
                r#"["quarantine"]"#,
                r#"["merge-request"]"#,
                "ext.ci.lanes.suite runs paired review kinds `merge-request` (GitHub) and `quarantine` (GitLab)",
            ),
        ] {
            let error = validate(gl, gh)
                .expect_err("paired review kinds on both providers verify a change twice");
            assert_eq!(error.to_string(), expected);
        }

        validate(r#"["merge-request"]"#, r#"["merge-request"]"#)
            .expect("standalone GitLab MRs run without a GitHub PR run");
    }

    #[test]
    fn ready_only_requires_merge_request_without_branch() {
        let validate = |kinds: &str| {
            let toml = format!(
                "[ext.ci]\npins = \"ci-pins.toml\"\n[ext.ci.lanes.doc]\ncache_group = \"linux\"\n\
                 label = \"Linux\"\nos = \"linux\"\nprogram = \"just\"\n\
                 steps = [{{ args = [\"test\"], label = \"doc\" }}]\nrole = \"gate\"\n\
                 ready_only = true\nkinds_gitlab = []\nkinds_github = {kinds}\ntimeout_minutes = 30\n"
            );
            KitharaExt::from_ctx(&ctx_from_config(&toml))
                .expect("parse ready_only config")
                .ci
                .validate()
        };

        validate("[\"main\", \"merge-request\", \"nightly\"]").expect("valid ready_only config");
        let b = validate("[\"branch\", \"merge-request\"]").expect_err("branch");
        let bs = b.to_string();
        assert!(bs.contains("must not schedule `branch`"), "{bs}");
        let m = validate("[\"main\"]").expect_err("merge-request");
        let ms = m.to_string();
        assert!(ms.contains("does not schedule `merge-request`"), "{ms}");
    }

    #[test]
    fn semantics_reports_reject_traversal_separators_and_non_id_chars() {
        for bad in [
            "",
            "../escape",
            "dir/report",
            "dir\\report",
            "Android-junit",
            "a.xml",
        ] {
            let lane_toml = format!(
                "[ext.ci]\npins = \"ci-pins.toml\"\n[ext.ci.lanes.suite]\ncache_group = \"linux\"\n\
                 label = \"Linux\"\nos = \"linux\"\nprogram = \"just\"\n\
                 steps = [{{ args = [\"test\"], label = \"suite\" }}]\nrole = \"gate\"\n\
                 kinds_gitlab = [\"main\"]\nkinds_github = []\ntimeout_minutes = 30\n\
                 [ext.ci.lanes.suite.semantics]\nkind = \"validation\"\nacceptance = \"required\"\nreports = [\"{bad}\"]\n"
            )
            .replace('\\', "\\\\");
            let err = KitharaExt::from_ctx(&ctx_from_config(&lane_toml))
                .expect("parse lane reports")
                .ci
                .validate()
                .expect_err("invalid lane report ID must fail");
            assert!(err.to_string().contains("invalid report ID"), "{err}");

            for section in ["residuals", "dedicated"] {
                let planning_toml = format!(
                    "[ext.ci]\npins = \"ci-pins.toml\"\n[ext.ci.planning.{section}.extra]\n\
                     platforms = [\"linux\"]\nkinds = [\"main\"]\nowner = \"xtask/src/ci/run.rs\"\n\
                     sources = [\"xtask/src/ci/run.rs\"]\n\
                     [ext.ci.planning.{section}.extra.semantics]\n\
                     kind = \"validation\"\nacceptance = \"required\"\nreports = [\"{bad}\"]\n"
                )
                .replace('\\', "\\\\");
                let err = KitharaExt::from_ctx(&ctx_from_config(&planning_toml))
                    .expect("parse planning reports")
                    .ci
                    .validate()
                    .expect_err("invalid planning report ID must fail");
                assert!(
                    err.to_string().contains("invalid report ID"),
                    "{section}: {err}"
                );
            }
        }
    }

    #[test]
    fn path_globs_reject_empty_and_trailing_double_star() {
        for bad in ["", "crates/foo/**"] {
            let toml = format!(
                "[ext.ci]\npins = \"ci-pins.toml\"\n[ext.ci.lanes.suite]\ncache_group = \"linux\"\n\
                 label = \"Linux\"\nos = \"linux\"\nprogram = \"just\"\n\
                 steps = [{{ args = [\"test\"], label = \"suite\" }}]\nrole = \"gate\"\n\
                 kinds_gitlab = [\"main\"]\nkinds_github = []\ntimeout_minutes = 30\n\
                 path_globs = [\"{bad}\"]\n"
            );
            let err = KitharaExt::from_ctx(&ctx_from_config(&toml))
                .expect("parse glob config")
                .ci
                .validate()
                .expect_err("invalid path_globs entry must fail");
            let msg = err.to_string();
            assert!(
                msg.contains("empty glob") || msg.contains("trailing `/**`"),
                "{msg}"
            );
        }
    }
}
