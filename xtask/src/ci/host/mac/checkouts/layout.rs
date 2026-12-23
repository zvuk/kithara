use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use kithara_devtools::lease;
use tracing::{info, warn};

use super::state::Attempt;
use crate::{
    ci::{
        config::{
            CiConfig, PipelineCheckoutCleanup, checkout_project_segments as project_segments,
        },
        process::Process,
    },
    consts,
};

const APPLE_TEST_SUITE_DIR: &str = "apple-test";
const APPLE_TEST_FLASH_OFF_SUITE_DIR: &str = "apple-test-flash-off";
const APPLE_SAFARI_SUITE_DIR: &str = "apple-safari";
const APPLE_TEST_PRODUCER_JOB: &str = "apple:test-build";
const APPLE_TEST_FLASH_OFF_PRODUCER_JOB: &str = "apple:test-flash-off-build";
const APPLE_SAFARI_PRODUCER_JOB: &str = "apple:safari-build";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Produce,
    Consume,
}

/// Pipeline checkout suite that owns one producer job name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PipelineSuite {
    IosTest,
    AppleTest,
    AppleTestFlashOff,
    AppleSafari,
}

impl PipelineSuite {
    const ALL: [Self; 4] = [
        Self::IosTest,
        Self::AppleTest,
        Self::AppleTestFlashOff,
        Self::AppleSafari,
    ];

    const fn dir(self) -> &'static str {
        match self {
            Self::IosTest => consts::IOS_TEST_SUITE_DIR,
            Self::AppleTest => APPLE_TEST_SUITE_DIR,
            Self::AppleTestFlashOff => APPLE_TEST_FLASH_OFF_SUITE_DIR,
            Self::AppleSafari => APPLE_SAFARI_SUITE_DIR,
        }
    }

    const fn producer_job(self) -> &'static str {
        match self {
            Self::IosTest => consts::IOS_TEST_PRODUCER_JOB,
            Self::AppleTest => APPLE_TEST_PRODUCER_JOB,
            Self::AppleTestFlashOff => APPLE_TEST_FLASH_OFF_PRODUCER_JOB,
            Self::AppleSafari => APPLE_SAFARI_PRODUCER_JOB,
        }
    }

    fn from_dir(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|suite| suite.dir() == name)
    }
}

/// Producer job ids grouped by the suite directory that owns them.
pub(super) type SuiteProducers = BTreeMap<PipelineSuite, BTreeSet<u64>>;

/// True when `name` is a pipeline checkout suite directory.
pub(in crate::ci::host::mac) fn is_pipeline_suite(name: &str) -> bool {
    PipelineSuite::from_dir(name).is_some()
}

fn is_producer_job(name: &str) -> bool {
    PipelineSuite::ALL
        .iter()
        .any(|suite| suite.producer_job() == name)
}

pub(super) struct CloneTarget {
    pub(super) pipeline_root: PathBuf,
    pub(super) checkout: PathBuf,
    pub(super) phase: Phase,
}

#[derive(Clone, Copy)]
pub(super) enum Candidate {
    Live(u64),
    Retired(u64),
}

impl Candidate {
    pub(super) const fn id(self) -> u64 {
        match self {
            Self::Live(id) | Self::Retired(id) => id,
        }
    }

    pub(super) const fn already_retired(self) -> bool {
        matches!(self, Self::Retired(_))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Node {
    Dir,
    Symlink,
    Other,
}

pub(super) fn locate_project(build_root: &Path, project_path: &str) -> Result<Option<PathBuf>> {
    let Some(segments) = project_segments(project_path) else {
        bail!("pipeline checkout project path is not a normal project");
    };
    let mut cursor = build_root.join("workspaces").join("gitlab");
    reject_symlinks_under(build_root, &cursor)?;
    for segment in segments {
        match node(&cursor)? {
            None => return Ok(None),
            Some(Node::Symlink) => {
                bail!(
                    "pipeline checkout path traverses a symlink at {}",
                    cursor.display()
                )
            }
            Some(Node::Other) => {
                bail!(
                    "pipeline checkout path is not a directory at {}",
                    cursor.display()
                )
            }
            Some(Node::Dir) => {}
        }
        cursor.push(segment);
    }
    match node(&cursor)? {
        None => Ok(None),
        Some(Node::Dir) => Ok(Some(cursor)),
        Some(Node::Symlink) => {
            bail!(
                "pipeline checkout project root is a symlink at {}",
                cursor.display()
            )
        }
        Some(Node::Other) => {
            bail!(
                "pipeline checkout project root is not a directory at {}",
                cursor.display()
            )
        }
    }
}

pub(super) fn candidates(project_root: &Path) -> Result<Vec<Candidate>> {
    let mut live = BTreeSet::new();
    let mut retired = BTreeSet::new();
    for entry in fs::read_dir(project_root)
        .with_context(|| format!("reading pipeline checkouts in {}", project_root.display()))?
    {
        let entry = entry.with_context(|| {
            format!("reading a pipeline checkout in {}", project_root.display())
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            warn!(path = %entry.path().display(), "retaining a non-utf8 pipeline workspace entry");
            continue;
        };
        match node(&entry.path())? {
            Some(Node::Symlink) => {
                warn!(path = %entry.path().display(), "retaining a symlinked pipeline workspace entry");
            }
            Some(Node::Dir) => classify(name, &mut live, &mut retired),
            _ => {}
        }
    }
    let mut chosen = Vec::new();
    for id in &live {
        if retired.contains(id) {
            chosen.push(Candidate::Retired(*id));
            continue;
        }
        chosen.push(Candidate::Live(*id));
    }
    for id in &retired {
        if !live.contains(id) {
            chosen.push(Candidate::Retired(*id));
        }
    }
    chosen.sort_by_key(|candidate| candidate.id());
    Ok(chosen)
}

fn classify(name: &str, live: &mut BTreeSet<u64>, retired: &mut BTreeSet<u64>) {
    if let Some(id) = numeric_id(name) {
        live.insert(id);
    } else if let Some(id) = name
        .strip_prefix(consts::PIPELINE_RETIRING_PREFIX)
        .and_then(numeric_id)
    {
        retired.insert(id);
    } else {
        info!(
            entry = name,
            "leaving an unexpected pipeline workspace entry"
        );
    }
}

pub(super) fn checkout_name(candidate: Candidate) -> String {
    match candidate {
        Candidate::Live(id) => id.to_string(),
        Candidate::Retired(id) => format!("{}{id}", consts::PIPELINE_RETIRING_PREFIX),
    }
}

pub(super) fn move_aside_and_remove(
    project_root: &Path,
    source: &Path,
    pipeline_id: u64,
    already_retired: bool,
) -> Result<()> {
    let live = project_root.join(pipeline_id.to_string());
    let retired = project_root.join(format!("{}{pipeline_id}", consts::PIPELINE_RETIRING_PREFIX));
    let destination = if already_retired {
        if source != retired {
            bail!("interrupted pipeline retirement escaped its project root");
        }
        retired
    } else {
        if source != live {
            bail!("pipeline checkout escaped its project root");
        }
        match fs::symlink_metadata(&retired) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => bail!("pipeline retirement name is already present"),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("inspecting pipeline retirement {}", retired.display())
                });
            }
        }
        fs::rename(source, &retired)
            .with_context(|| format!("moving pipeline checkout {} aside", source.display()))?;
        retired
    };
    if !is_direct_real_dir(project_root, &destination)? {
        bail!(
            "pipeline retirement {} is not a direct child of its project",
            destination.display()
        );
    }
    info!(pipeline = pipeline_id, path = %destination.display(), "removing completed pipeline checkout");
    fs::remove_dir_all(&destination).with_context(|| {
        format!(
            "removing retired pipeline checkout {}",
            destination.display()
        )
    })
}

fn is_direct_real_dir(parent: &Path, child: &Path) -> Result<bool> {
    if node(child)?.is_none_or(|kind| kind != Node::Dir) {
        return Ok(false);
    }
    let parent =
        fs::canonicalize(parent).with_context(|| format!("resolving {}", parent.display()))?;
    let child =
        fs::canonicalize(child).with_context(|| format!("resolving {}", child.display()))?;
    Ok(child.parent() == Some(parent.as_path()))
}

pub(super) fn inspect(path: &Path, recovering: bool) -> Result<SuiteProducers> {
    let mut producers = SuiteProducers::new();
    let mut seen = BTreeSet::new();
    let mut saw_suite = false;
    for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
        let entry = entry.with_context(|| format!("reading an entry in {}", path.display()))?;
        let name = entry.file_name();
        if let Some(suite) = name.to_str().and_then(PipelineSuite::from_dir) {
            record_suite(&mut producers, &mut seen, suite, &entry.path())?;
            saw_suite = true;
        } else if name != OsStr::new(lease::FILE) && name != OsStr::new(lease::HEARTBEAT) {
            bail!(
                "unexpected pipeline checkout entry {}",
                entry.path().display()
            );
        }
    }
    if (!saw_suite || producers.is_empty()) && !recovering {
        bail!("pipeline checkout has no producer directory");
    }
    Ok(producers)
}

fn record_suite(
    producers: &mut SuiteProducers,
    seen: &mut BTreeSet<u64>,
    suite: PipelineSuite,
    path: &Path,
) -> Result<()> {
    if node(path)? != Some(Node::Dir) {
        bail!("suite checkout is not a directory");
    }
    let jobs = suite_jobs(path)?;
    for id in &jobs {
        if !seen.insert(*id) {
            bail!("producer job {id} is present in more than one suite");
        }
    }
    if !jobs.is_empty() {
        producers.insert(suite, jobs);
    }
    Ok(())
}

fn suite_jobs(suite: &Path) -> Result<BTreeSet<u64>> {
    let mut jobs = BTreeSet::new();
    let project = suite
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
        .context("suite has no project directory")?;
    let target_name = format!(".{project}.target");
    for entry in fs::read_dir(suite).with_context(|| format!("reading {}", suite.display()))? {
        let entry = entry.with_context(|| format!("reading an entry in {}", suite.display()))?;
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else {
            bail!("suite checkout has a non-utf8 entry");
        };
        if name == target_name {
            if node(&entry.path())? != Some(Node::Dir) {
                bail!("suite target root is not a directory");
            }
            continue;
        }
        let Some(id) = numeric_id(name.strip_suffix(".tmp").unwrap_or(name)) else {
            bail!("suite checkout entry {name} is not a producer job");
        };
        if node(&entry.path())? != Some(Node::Dir) {
            bail!("producer checkout {name} is not a directory");
        }
        jobs.insert(id);
    }
    Ok(jobs)
}

pub(super) fn producers_match(
    jobs: &BTreeMap<u64, Attempt>,
    dirs: &SuiteProducers,
    recovering: bool,
) -> bool {
    (recovering || !dirs.is_empty())
        && jobs.values().any(|job| is_producer_job(&job.name))
        && dirs.iter().all(|(suite, ids)| {
            ids.iter().all(|id| {
                jobs.get(id)
                    .is_some_and(|job| job.name == suite.producer_job())
            })
        })
}

pub(super) fn clone_target(
    config: &CiConfig,
    cleanup: &PipelineCheckoutCleanup,
    process: &Process,
) -> Result<Option<CloneTarget>> {
    let Some(raw) = process.job_text("GIT_CLONE_PATH") else {
        return Ok(None);
    };
    if raw.contains('$') || raw.contains('\0') {
        bail!("GIT_CLONE_PATH is not an expanded absolute path");
    }
    let given = Path::new(&raw);
    if !given.is_absolute()
        || given
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        bail!("GIT_CLONE_PATH must be an absolute pipeline checkout");
    }
    let Some(segments) = project_segments(&cleanup.project_path) else {
        bail!("pipeline checkout project path is not a normal project");
    };
    let project = process
        .job_text("CI_PROJECT_PATH")
        .context("GIT_CLONE_PATH is set without CI_PROJECT_PATH")?;
    let pipeline = process
        .job_text("CI_PIPELINE_ID")
        .context("GIT_CLONE_PATH is set without CI_PIPELINE_ID")?;
    let builds = process
        .job_text("CI_BUILDS_DIR")
        .context("GIT_CLONE_PATH is set without CI_BUILDS_DIR")?;
    if project != cleanup.project_path {
        return Ok(None);
    }
    if numeric_id(&pipeline).is_none() {
        bail!("CI_PIPELINE_ID is not a pipeline checkout id");
    }
    let workspace = config.host.build_root().join("workspaces").join("gitlab");
    if Path::new(&builds) != workspace {
        bail!("CI_BUILDS_DIR is not this host's GitLab workspace root");
    }
    let mut pipeline_root = workspace;
    for segment in segments {
        pipeline_root.push(segment);
    }
    pipeline_root.push(&pipeline);
    let Some(job) = given
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| numeric_id(name).is_some())
    else {
        bail!("GIT_CLONE_PATH has no producer job id");
    };
    let Some(suite) = given
        .parent()
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
        .filter(|name| is_pipeline_suite(name))
    else {
        bail!("GIT_CLONE_PATH is not the pipeline checkout for this job");
    };
    let checkout = pipeline_root.join(suite).join(job);
    if given != checkout {
        bail!("GIT_CLONE_PATH is not the pipeline checkout for this job");
    }
    let phase = match process.job_text("KITHARA_CI_PHASE").as_deref() {
        Some("produce") => Phase::Produce,
        Some("consume") => Phase::Consume,
        _ => bail!("GIT_CLONE_PATH requires KITHARA_CI_PHASE produce or consume"),
    };
    if phase == Phase::Produce {
        let own = process
            .job_text("CI_JOB_ID")
            .context("a producer checkout needs CI_JOB_ID")?;
        if checkout.file_name() != Some(OsStr::new(&own)) {
            bail!("a producer retry must check out under its own CI_JOB_ID");
        }
    }
    Ok(Some(CloneTarget {
        pipeline_root,
        checkout,
        phase,
    }))
}

pub(super) fn require_producer_checkout(build_root: &Path, target: &CloneTarget) -> Result<()> {
    if node(&target.checkout)? != Some(Node::Dir) {
        bail!(
            "producer checkout {} is gone; a fresh producer is required",
            target.checkout.display()
        );
    }
    let pipeline = canonical_under(build_root, &target.pipeline_root)?;
    let checkout = canonical_under(build_root, &target.checkout)?;
    if !checkout.starts_with(&pipeline) {
        bail!("producer checkout is outside the leased pipeline");
    }
    Ok(())
}

pub(super) fn canonical_under(build_root: &Path, path: &Path) -> Result<PathBuf> {
    reject_symlinks_under(build_root, path)?;
    let build = fs::canonicalize(build_root)
        .with_context(|| format!("resolving {}", build_root.display()))?;
    let resolved =
        fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    if !resolved.starts_with(&build) {
        bail!("pipeline checkout escaped {}", build.display());
    }
    Ok(resolved)
}

pub(in crate::ci::host::mac) fn reject_symlinks_under(root: &Path, path: &Path) -> Result<()> {
    if node(root)? == Some(Node::Symlink) {
        bail!("build root {} is a symlink", root.display());
    }
    let relative = path.strip_prefix(root).with_context(|| {
        format!(
            "pipeline checkout {} is outside {}",
            path.display(),
            root.display()
        )
    })?;
    let mut cursor = root.to_path_buf();
    for component in relative.components() {
        cursor.push(component);
        match node(&cursor)? {
            Some(Node::Symlink) => {
                bail!("pipeline checkout traverses symlink {}", cursor.display())
            }
            None => return Ok(()),
            Some(Node::Dir | Node::Other) => {}
        }
    }
    Ok(())
}

pub(super) fn node(path: &Path) -> Result<Option<Node>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Ok(Some(Node::Symlink)),
        Ok(metadata) if metadata.is_dir() => Ok(Some(Node::Dir)),
        Ok(_) => Ok(Some(Node::Other)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

pub(super) fn numeric_id(name: &str) -> Option<u64> {
    if name.is_empty() || name.starts_with('0') || !name.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    name.parse().ok()
}
