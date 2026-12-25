#[cfg(test)]
use std::{cell::RefCell, collections::VecDeque};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    process::Output,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools::common::timestamp::unix_time_secs;
#[cfg(unix)]
use kithara_devtools::lock::FileLock;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::{
    super::{checkouts, toolchain},
    external,
};
#[cfg(test)]
use crate::ci::process::Recording;
use crate::{
    ci::{
        build_cache,
        capacity::{Accounting, StoreAccounting},
        config::CiConfig,
        environment::{CacheTrust, scratch_root},
        kache, log_rotation,
        process::Process,
    },
    consts,
};

/// Whether a stale tree still has to be asked if anything is using it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Liveness {
    /// A workspace is leased and handed to job after job, so its timestamp says
    /// nothing about whether one is running in it right now.
    Ask,
    /// A scratch entry belongs to one job, so age alone suffices. Running
    /// `lsof` per entry on a 68k backlog took hours inside a five-minute pass,
    /// stalling every later cleanup step.
    Age,
}

/// Ordered least to most urgent: the watchdog reports the worst volume, not
/// the total, so that a roomy one cannot hide a full one.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Pressure {
    Normal,
    Soft,
    Aggressive,
    Reject,
}

pub(in crate::ci::host::mac) struct HostStorage<'a> {
    host_root: PathBuf,
    build_root: PathBuf,
    /// Shared absolute path where lanes write temporaries. The test constructor
    /// points it inside its fixture so tests never sweep real scratch files.
    scratch_root: PathBuf,
    developer_root: Option<PathBuf>,
    simulator_runtime_root: PathBuf,
    config: &'a CiConfig,
    pub(super) process: &'a Process,
    /// What the volume reports as free, so a test states one world rather than
    /// a pressure and a free-space reading that can contradict each other.
    #[cfg(test)]
    available_sequence: RefCell<VecDeque<u64>>,
}

#[derive(Serialize)]
struct Health<'a> {
    /// What is left where there is least of it. The thresholds are free-space
    /// floors, so this is the number `pressure` was read from - reporting bytes
    /// spent instead described a quantity no decision uses.
    free_bytes: u64,
    pressure: Pressure,
    /// Named so an operator can see which volume is under pressure without
    /// running `df` by hand.
    volumes: Vec<VolumeHealth>,
    footprints: Vec<Footprint>,
    /// Every agent that has to be running for work to reach this host, by label
    /// suffix. Watching only the `gitlab-runner` agent missed the one whose death
    /// stops the work without stopping anything else.
    agents: BTreeMap<&'a str, &'static str>,
    /// macOS does not expose Linux `/proc/stat` steal, PSI, or cgroup v2
    /// counters, so health records their absence explicitly.
    host_pressure: &'static str,
    timestamp: u64,
}

#[derive(Serialize)]
struct VolumeHealth {
    path: String,
    free_bytes: u64,
    total_bytes: u64,
    pressure: Pressure,
}

#[derive(Serialize)]
struct Footprint {
    path: PathBuf,
    owner: &'static str,
    allocated_bytes: Option<u64>,
}

struct Volume {
    path: PathBuf,
    total: u64,
    available: u64,
}

/// What one cleanup pass measured of the budgets it owns, to record against
/// the floor the volume keeps. A configured target is a logical budget; only
/// these measurements say what the host pays.
struct Measured {
    budget: Accounting,
    stores: Vec<StoreAccounting>,
}

/// One entry of `tart list --format json`. Only liveness is read here; the
/// sizes it also reports are apparent and say nothing about what the volume
/// pays for a sparse disk image.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TartVm {
    name: String,
    running: bool,
}

impl Volume {
    fn read(path: &Path) -> Result<Self> {
        let total = fs4::total_space(path)
            .with_context(|| format!("reading total space for {}", path.display()))?;
        let available = fs4::available_space(path)
            .with_context(|| format!("reading available space for {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            total,
            available,
        })
    }
}

/// Every pressure floor is shared, so the least available volume owns the shortfall.
fn least_free_volume(volumes: Vec<Volume>) -> Result<Volume> {
    volumes
        .into_iter()
        .min_by_key(|volume| volume.available)
        .context("no CI volume to measure")
}
/// Refuse a clone path the runner would fetch before checkout.
///
/// Unset is every job except a split producer and its consumer. A set path
/// has to be `$CI_BUILDS_DIR/$CI_PROJECT_PATH/$CI_PIPELINE_ID/<suite>/<job>`
/// where `<suite>` is `apple-ios-test`, `apple-test`, `apple-test-flash-off`,
/// or `apple-safari`.
/// A recording reads only the variables it was given, so the executor's
/// checkout is not this job's path.
pub(in crate::ci::host::mac) fn admit_clone_path(process: &Process) -> Result<()> {
    let Some(raw) = process.job_text("GIT_CLONE_PATH") else {
        return Ok(());
    };
    let Some(builds) = process.job_text("CI_BUILDS_DIR") else {
        bail!("GIT_CLONE_PATH is set without CI_BUILDS_DIR");
    };
    let Some(project) = process.job_text("CI_PROJECT_PATH") else {
        bail!("GIT_CLONE_PATH is set without CI_PROJECT_PATH");
    };
    let Some(pipeline) = process.job_text("CI_PIPELINE_ID") else {
        bail!("GIT_CLONE_PATH is set without CI_PIPELINE_ID");
    };
    if raw.contains('$') || raw.contains('\0') {
        bail!("GIT_CLONE_PATH is not an expanded absolute path");
    }
    let path = Path::new(&raw);
    if !path.is_absolute() {
        bail!("GIT_CLONE_PATH must be absolute");
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir | Component::CurDir) {
            bail!("GIT_CLONE_PATH contains traversal");
        }
    }
    let builds_path = Path::new(&builds);
    let relative = path
        .strip_prefix(builds_path)
        .with_context(|| format!("GIT_CLONE_PATH {raw} is outside CI_BUILDS_DIR {builds}"))?;
    let mut cursor = builds_path.to_path_buf();
    for component in relative.components() {
        cursor.push(component);
        if let Ok(metadata) = fs::symlink_metadata(&cursor)
            && metadata.file_type().is_symlink()
        {
            bail!("GIT_CLONE_PATH traverses symlink {}", cursor.display());
        }
    }
    let rest = relative
        .strip_prefix(&project)
        .with_context(|| format!("GIT_CLONE_PATH {raw} is outside CI_PROJECT_PATH {project}"))?;
    let parts: Vec<&str> = rest
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => value.to_str(),
            _ => None,
        })
        .collect();
    if parts.len() != 3
        || parts[0] != pipeline
        || !checkouts::is_pipeline_suite(parts[1])
        || parts[2].is_empty()
        || !parts[2].chars().all(|c| c.is_ascii_digit())
    {
        bail!(
            "GIT_CLONE_PATH must be $CI_BUILDS_DIR/$CI_PROJECT_PATH/$CI_PIPELINE_ID/<apple-ios-test|apple-test|apple-test-flash-off|apple-safari>/$CI_JOB_ID"
        );
    }
    if process.job_text("KITHARA_CI_PHASE").as_deref() == Some("produce") {
        let own = process
            .job_text("CI_JOB_ID")
            .context("a producer checkout needs CI_JOB_ID")?;
        if parts[2] != own {
            bail!("a producer retry must check out under its own CI_JOB_ID");
        }
    }
    Ok(())
}

impl<'a> HostStorage<'a> {
    pub(super) const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    #[cfg(unix)]
    const CARGO_LOCK: &'static str =
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock"));

    pub(in crate::ci::host::mac) fn new(
        config: &'a CiConfig,
        process: &'a Process,
    ) -> Result<Self> {
        let host_root = config.host.host_root.clone();
        let build_root = config.host.build_root().to_path_buf();
        validate_root(&host_root)?;
        validate_root(&build_root)?;
        Ok(Self {
            host_root,
            build_root,
            scratch_root: scratch_root(),
            developer_root: process
                .environment_path("HOME")
                .map(|home| home.join("Library/Developer")),
            simulator_runtime_root: PathBuf::from("/Library/Developer/CoreSimulator"),
            config,
            process,
            #[cfg(test)]
            available_sequence: RefCell::new(VecDeque::new()),
        })
    }

    #[cfg(test)]
    pub(super) fn for_test(config: &'a CiConfig, process: &'a Process) -> Result<Self> {
        let host_root = config.host.host_root.clone();
        let build_root = config.host.build_root().to_path_buf();
        validate_root(&host_root)?;
        validate_root(&build_root)?;
        Ok(Self {
            scratch_root: host_root.join("scratch"),
            developer_root: Some(host_root.join("developer")),
            simulator_runtime_root: host_root.join("system-runtimes"),
            host_root,
            build_root,
            config,
            process,
            available_sequence: RefCell::new(VecDeque::new()),
        })
    }

    #[cfg(test)]
    fn set_available_sequence(&mut self, sequence: impl IntoIterator<Item = u64>) {
        self.available_sequence = RefCell::new(sequence.into_iter().collect());
    }

    /// Reclaims what it can and checks job directories, leaving room admission
    /// to the job gate. That gate waits for peer cleanup and reclaims caches.
    /// Refusing here failed jobs while a peer held the lock and freed space.
    pub(in crate::ci::host::mac) fn preflight(&self) -> Result<()> {
        admit_clone_path(self.process)?;
        let _checkout = checkouts::hold_for_job(self.config, self.process)?;
        if let Err(error) = self.cleanup() {
            warn!(%error, "pre-job cleanup failed; the job's room gate decides admission");
        }
        let free = self.free_bytes()?;
        let (pressure, volume) = self.worst_pressure()?;
        if pressure != Pressure::Normal {
            warn!(volume = %volume.path.display(), ?pressure, "CI volume is under pressure");
        }

        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            let directory = self.host_root.join(name);
            if !directory.is_dir() {
                bail!("missing CI directory: {}", directory.display());
            }
            writable_probe(&directory)?;
        }
        let workspaces = self.build_root.join("workspaces");
        if !workspaces.is_dir() {
            bail!("missing CI directory: {}", workspaces.display());
        }
        writable_probe(&workspaces)?;
        self.process
            .require_tools(&["git", "kache", "rustup", "sccache"])?;
        let requested_toolchain = self
            .process
            .environment_var("RUSTUP_TOOLCHAIN")
            .and_then(|value| value.into_string().ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let is_provision = self
            .process
            .environment_var("KITHARA_PIPELINE_KIND")
            .is_some_and(|kind| kind == "provision");
        if let Err(error) = toolchain::ToolchainInstaller::new(self.config, self.process)
            .verify_rust(requested_toolchain.as_deref())
        {
            if is_provision {
                warn!(
                    %error,
                    "host toolchain does not match pins; continuing because this is a provision run"
                );
            } else {
                return Err(error);
            }
        }
        info!(free_bytes = free, ?pressure, "host preflight passed");
        Ok(())
    }

    pub(in crate::ci::host::mac) fn cleanup(&self) -> Result<()> {
        #[cfg(unix)]
        let _cleanup = match FileLock::try_exclusive(
            fs::File::open(&self.host_root).context("opening the host cleanup root")?,
        ) {
            Ok(lock) => lock,
            Err(fs4::TryLockError::WouldBlock) => {
                info!("another host cleanup is running; leaving it owned by its caller");
                return Ok(());
            }
            Err(fs4::TryLockError::Error(error)) => return Err(error.into()),
        };
        // The worst single volume, not the sum: adding a second volume's bytes
        // to the first and comparing that against thresholds calibrated for the
        // first reads every machine with a guest volume as full, and the branch
        // it reaches for throws away the compiler caches that were never the
        // problem. `preflight` already decides this way.
        //
        // Free space is read off that same volume rather than measured again:
        // the volume with the worst pressure is the one with the least left, so
        // a second reading can only disagree with the verdict it annotates.
        let (pressure, volume) = self.worst_pressure()?;
        let initial = volume.available;
        info!(free_bytes = initial, ?pressure, volume = %volume.path.display(), "cleanup started");

        self.prune_stale_state(pressure)?;
        let rotation = self.rotate_logs().inspect_err(|error| {
            warn!(error = %format_args!("{error:#}"), "continuing CI storage cleanup after log rotation failed");
        });
        self.prune_retired_caches(7 * Self::DAY)?;
        #[cfg(unix)]
        self.prune_cargo_git(Self::CARGO_LOCK, 7 * Self::DAY)?;
        let (build_roots, measured) = self.prune_build_caches()?;

        // Cargo targets are the largest reproducible caches and already have a
        // bounded owner. Re-read pressure after enforcing that budget so a
        // successful trim does not throw away review compiler artifacts too.
        let (cache_pressure, cache_volume) = self.worst_pressure()?;
        self.record_capacity(&measured, &cache_volume);
        self.prune_pressure_caches(cache_pressure)?;
        let (final_pressure, final_volume) = self.reclaim_build_headroom(&build_roots)?;
        self.report_cleanup(pressure, &volume, final_pressure, &final_volume)?;
        rotation
    }

    fn prune_stale_state(&self, pressure: Pressure) -> Result<()> {
        self.prune_host_trees("workspaces/tmp", Self::DAY)?;
        self.prune_scratch_trees(Self::DAY)?;
        if let Some(developer_root) = &self.developer_root
            && let Err(error) = external::cleanup(self, developer_root)
        {
            warn!(%error, "external state retained; continuing storage cleanup");
        }
        self.prune_pipeline_checkouts(pressure);
        self.prune_host_trees("workspaces/builds", Self::DAY)?;
        self.prune_host_trees("vm/overlays", Self::DAY)?;
        self.prune_host_trees("vm/android/avd", Self::DAY)?;
        self.prune_abandoned_job_vms(Self::DAY);
        self.prune_host_files("logs", 14 * Self::DAY)?;
        Ok(())
    }

    fn prune_pressure_caches(&self, pressure: Pressure) -> Result<()> {
        match pressure {
            Pressure::Soft => {
                self.prune_host_trees("cache/quarantine", 7 * Self::DAY)?;
                self.prune_host_trees("cache/review", 30 * Self::DAY)?;
            }
            Pressure::Aggressive | Pressure::Reject => {
                self.prune_host_trees("cache/quarantine", Duration::ZERO)?;
                self.prune_host_trees("cache/review", Duration::ZERO)?;
                self.prune_host_trees("cache/trusted", 7 * Self::DAY)?;
                self.prune_host_trees("vm/tart/cache", 7 * Self::DAY)?;
            }
            Pressure::Normal => {}
        }

        Ok(())
    }

    fn reclaim_build_headroom(&self, build_roots: &[PathBuf]) -> Result<(Pressure, Volume)> {
        // The warm builds go last. Every step above takes stale state, a
        // compiler cache; an evicted build costs the next job of
        // its lane a cold build of the workspace. Spent first, they went on every
        // pressured pass while the steps after them would have covered the
        // shortfall alone.
        let (mut final_pressure, mut final_volume) = self.worst_pressure()?;
        if final_pressure >= Pressure::Soft {
            build_cache::reclaim_at_least(build_roots, self.shortfall_to_the_floor(&final_volume))?;
            (final_pressure, final_volume) = self.worst_pressure()?;
        }
        if final_pressure == Pressure::Reject {
            self.prune_host_trees("cache/trusted", Duration::ZERO)?;
            self.prune_retired_caches(Duration::ZERO)?;
            (final_pressure, final_volume) = self.worst_pressure()?;
        }
        Ok((final_pressure, final_volume))
    }

    fn report_cleanup(
        &self,
        pressure: Pressure,
        volume: &Volume,
        final_pressure: Pressure,
        final_volume: &Volume,
    ) -> Result<()> {
        let free = final_volume.available;
        info!(
            free_bytes = free,
            freed_bytes = free.saturating_sub(volume.available),
            ?final_pressure,
            "cleanup completed"
        );
        if final_pressure == Pressure::Soft {
            warn!(
                free_bytes = free,
                soft_floor_bytes = self.floor(self.config.host.soft_cleanup_bytes),
                shortfall_bytes = self.shortfall_to_the_floor(final_volume),
                "safe cleanup did not reach the soft floor; protected state stays retained"
            );
        }
        // A pass that cannot reach the threshold has to say what is holding the
        // space. Saying only that every step reached its floor is what made this
        // recur: the message rules out the caches and names nothing, so each
        // recurrence starts from nothing and the trees no step owns are never
        // even looked at. Measured only on the way to a failure, so a healthy
        // pass pays nothing for it.
        let holders = if final_pressure >= Pressure::Aggressive {
            let holders = self.largest_trees(10);
            for (path, bytes) in &holders {
                info!(path = %path.display(), apparent_bytes = bytes, "CI space holder");
            }
            holders
        } else {
            Vec::new()
        };
        if final_pressure == Pressure::Reject {
            bail!(
                "CI volume remains above the new-job threshold after cleanup; largest trees: {}",
                name_holders(&holders)
            );
        }
        // A pass that runs every step and moves nothing is the failure this
        // host spent hours in: `Aggressive` in, `Aggressive` out, `bytes_freed=0`
        // from each budget, and `cleanup completed` in the log every hour while
        // jobs were already being refused. Reporting success there is what made
        // it invisible - the steps ran, so nothing looked broken, and the space
        // was held by things no step owns. Relief is the result this is for;
        // performing the steps is not.
        if final_pressure >= Pressure::Aggressive && final_pressure >= pressure {
            bail!(
                "cleanup left {} at {final_pressure:?} with {free} bytes free, unchanged from \
                 {pressure:?}: every step this owns is already at its floor, so the space is held \
                 by {}",
                volume.path.display(),
                name_holders(&holders)
            );
        }
        Ok(())
    }

    fn prune_build_caches(&self) -> Result<(Vec<PathBuf>, Measured)> {
        let stores = match kache::reclaim_local_stores(self.config, self.process) {
            Ok(stores) => stores,
            Err(error) => {
                warn!(%error, "local compiler stores could not be collected");
                Vec::new()
            }
        };
        let roots = build_cache::budget_roots(
            &self.build_root.join("workspaces/gitlab"),
            &self.host_root.join("cache"),
        )?;
        let budget =
            build_cache::enforce_budget(&roots, self.config.host.build_cache_budget_bytes()?)?;
        Ok((roots, Measured { budget, stores }))
    }

    fn prune_pipeline_checkouts(&self, pressure: Pressure) {
        if self.config.host.pipeline_checkout_cleanup.is_some() {
            if let Err(error) =
                checkouts::prune(self.config, self.process, pressure >= Pressure::Soft)
            {
                warn!(%error, "pipeline checkouts retained; continuing ordinary storage cleanup");
            }
            return;
        }
        if pressure >= Pressure::Aggressive {
            warn!(
                path = %self.build_root.join("workspaces/gitlab").display(),
                ?pressure,
                "GitLab API pipeline checkout cleanup is disabled; using age-based retirement; configure pipeline_checkout_cleanup to reclaim completed pipeline checkouts"
            );
        }
        if let Err(error) = self.prune_stale_pipeline_checkouts(Self::DAY) {
            warn!(%error, "stale pipeline checkouts retained; continuing ordinary storage cleanup");
        }
    }

    /// Fallback age-based retirement for custom GitLab pipeline checkouts
    /// (`workspaces/gitlab/<group>/<project>/<pipeline_id>`) when
    /// `pipeline_checkout_cleanup` is unset. Runner slots use
    /// `workspaces/gitlab/<short_token>/<concurrent_id>/...` where the second
    /// component is numeric, so skipping numeric second-level directories
    /// leaves runner-managed workspaces untouched.
    ///
    /// Fails closed on uncertainty. Active leases, recent writes,
    /// `.kithara-ios-build-retained` markers, symlinks, or `lsof` errors all
    /// retain the tree.
    fn prune_stale_pipeline_checkouts(&self, age: Duration) -> Result<()> {
        self.prune_stale_pipeline_checkouts_with(age, &|path, deadline| {
            checkouts::tree_is_idle(self.process, path, deadline)
        })
    }

    fn prune_stale_pipeline_checkouts_with(
        &self,
        age: Duration,
        is_idle: &dyn Fn(&Path, Instant) -> bool,
    ) -> Result<()> {
        let gitlab_root = self.build_root.join("workspaces/gitlab");
        checkouts::reject_symlinks_under(&self.build_root, &gitlab_root)?;
        if !is_unlinked_dir(&gitlab_root)? {
            return Ok(());
        }
        for group in fs::read_dir(&gitlab_root)
            .with_context(|| format!("reading {}", gitlab_root.display()))?
        {
            let group_path = group?.path();
            if !is_unlinked_dir(&group_path)? {
                continue;
            }
            for project in fs::read_dir(&group_path)
                .with_context(|| format!("reading {}", group_path.display()))?
            {
                let project_path = project?.path();
                if !is_unlinked_dir(&project_path)? || is_numeric_dir_name(&project_path) {
                    continue;
                }
                self.prune_project_pipeline_checkouts(&project_path, age, is_idle)?;
            }
        }
        Ok(())
    }

    fn prune_project_pipeline_checkouts(
        &self,
        project_path: &Path,
        age: Duration,
        is_idle: &dyn Fn(&Path, Instant) -> bool,
    ) -> Result<()> {
        for pipeline in fs::read_dir(project_path)
            .with_context(|| format!("reading {}", project_path.display()))?
        {
            let pipeline_path = pipeline?.path();
            if !is_unlinked_dir(&pipeline_path)? || !is_numeric_dir_name(&pipeline_path) {
                continue;
            }
            self.retire_stale_tree(project_path, &pipeline_path, age, is_idle, &|path| {
                self.remove_path(path)
            })?;
        }
        Ok(())
    }

    pub(super) fn retire_stale_tree(
        &self,
        parent: &Path,
        path: &Path,
        age: Duration,
        is_idle: &dyn Fn(&Path, Instant) -> bool,
        remove: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        if self.stale_tree_is_protected(path, age, true) {
            info!(path = %path.display(), "keeping active or retained CI tree");
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        if !is_idle(path, deadline) {
            return Ok(());
        }
        let Ok(Some(eviction)) = kithara_devtools::lease::evict(path) else {
            info!(path = %path.display(), "keeping leased or unfenced CI tree");
            return Ok(());
        };
        if self.stale_tree_is_protected(path, age, false) {
            info!(path = %path.display(), "keeping CI tree published during liveness check");
            return Ok(());
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Ok(());
        };
        let retired = if name.starts_with(".retiring-") {
            path.to_path_buf()
        } else {
            parent.join(format!(".retiring-{name}"))
        };
        if retired != path && (retired.exists() || fs::rename(path, &retired).is_err()) {
            return Ok(());
        }
        if !is_idle(&retired, Instant::now() + Duration::from_secs(15))
            || self.stale_tree_is_protected(&retired, age, false)
        {
            let _ = fs::rename(&retired, path);
            return Ok(());
        }
        info!(path = %path.display(), "removing stale CI tree");
        remove(&retired)?;
        drop(eviction);
        Ok(())
    }

    fn stale_tree_is_protected(&self, path: &Path, age: Duration, check_root_mtime: bool) -> bool {
        self.lease_directory_active(&path.join(".kithara-ci-leases"))
            || self.legacy_marker_active(&path.join(".kithara-ci-active"))
            || !subtree_is_stale_and_unretained(path, age, check_root_mtime)
    }

    /// Records what configured targets cost against the volume floor. Logical
    /// targets hide physical free space, so both physical and logical bytes are
    /// logged. Active work is marked protected, and missing reads stay unknown.
    fn record_capacity(&self, measured: &Measured, volume: &Volume) {
        let free_bytes = volume.available;
        let soft_floor_bytes = self.floor(self.config.host.soft_cleanup_bytes);
        let floor_shortfall_bytes = self.shortfall_to_the_floor(volume);
        let record = |name: &str, accounting: &Accounting| {
            info!(
                name,
                configured_target_bytes = ?accounting.configured_target_bytes,
                physical_bytes = ?accounting.physical_bytes,
                logical_bytes = ?accounting.logical_bytes,
                protected_bytes = ?accounting.protected_bytes,
                reclaimable_bytes = ?accounting.reclaimable_bytes,
                free_bytes,
                soft_floor_bytes,
                floor_shortfall_bytes,
                "capacity accounted"
            );
        };
        record("build-cache", &measured.budget);
        for store in &measured.stores {
            record(&store.scope, &store.accounting);
        }
        for footprint in self.storage_footprints() {
            info!(path = %footprint.path.display(), owner = footprint.owner,
                allocated_bytes = ?footprint.allocated_bytes, free_bytes,
                soft_floor_bytes, floor_shortfall_bytes, "external storage accounted");
        }
    }

    fn storage_footprints(&self) -> Vec<Footprint> {
        let mut paths = vec![(self.host_root.join("services/ci-cache"), "cache-service")];
        if let Some(developer) = &self.developer_root {
            paths.extend([
                (developer.join("Xcode/DerivedData"), "xcode"),
                (developer.join("CoreSimulator/Devices"), "simulator-devices"),
            ]);
        }
        paths.push((self.simulator_runtime_root.clone(), "system-runtimes"));
        paths
            .into_iter()
            .map(|(path, owner)| {
                let allocated_bytes = match path.try_exists() {
                    Ok(true) => self
                        .process
                        .capture_bounded_command(
                            self.process.command("du").arg("-sk").arg(&path),
                            "measure external storage",
                            Duration::from_secs(15),
                            4096,
                        )
                        .inspect_err(|error| {
                            warn!(path = %path.display(), %error, "external storage size is unknown");
                        })
                        .ok()
                        .and_then(|output| output.split_whitespace().next()?.parse::<u64>().ok())
                        .and_then(|kib| kib.checked_mul(1024)),
                    Ok(false) => Some(0),
                    Err(_) => None,
                };
                Footprint { path, owner, allocated_bytes }
            })
            .collect()
    }

    pub(in crate::ci::host::mac) fn health(&self) -> Result<()> {
        let free = self.free_bytes()?;
        let volumes: Vec<VolumeHealth> = self
            .volumes()?
            .into_iter()
            .map(|volume| VolumeHealth {
                path: volume.path.display().to_string(),
                free_bytes: volume.available,
                total_bytes: volume.total,
                pressure: self.pressure_of(&volume),
            })
            .collect();
        let (pressure, worst) = self.worst_pressure()?;
        let agents = self.agent_states();
        let down: Vec<&str> = agents
            .iter()
            .filter(|(_, state)| ![consts::AGENT_RUNNING, consts::AGENT_ABSENT].contains(*state))
            .map(|(name, _)| *name)
            .collect();
        serde_json::to_writer(
            io::stdout().lock(),
            &Health {
                free_bytes: free,
                pressure,
                volumes,
                footprints: self.storage_footprints(),
                agents,
                host_pressure: "unavailable",
                timestamp: unix_time_secs()?,
            },
        )
        .context("writing host health JSON")?;
        io::stdout()
            .write_all(b"\n")
            .context("terminating host health JSON")?;
        if pressure == Pressure::Reject {
            bail!("{} is above the new-job threshold", worst.path.display());
        }
        if !down.is_empty() {
            bail!("CI agents are not running: {}", down.join(", "));
        }
        Ok(())
    }

    /// What launchd says about each agent work depends on.
    ///
    /// On a host with no launchd there is nothing to say, and this must not
    /// invent a fault: the Linux executor runs the same command.
    fn agent_states(&self) -> BTreeMap<&'a str, &'static str> {
        if !Path::new(consts::LAUNCHCTL).is_file() {
            return self
                .config
                .host
                .always_on_agents
                .iter()
                .map(|name| (name.as_str(), consts::AGENT_ABSENT))
                .collect();
        }
        let listing = self
            .process
            .capture(consts::LAUNCHCTL, &["list"], "launchd agent listing")
            .unwrap_or_default();
        agent_states_from(&listing, &self.config.host.always_on_agents)
    }

    /// Free space on the tightest volume, which determines the pressure verdict
    /// because every volume shares the same floors.
    ///
    /// Summing used bytes fails on shared APFS containers because volumes count
    /// neighbour blocks. This host once reported 470 GB used on a 300 GB quota
    /// with 44 GB free.
    fn free_bytes(&self) -> Result<u64> {
        Ok(least_free_volume(self.volumes()?)?.available)
    }

    /// Every volume CI storage sits on, in the order they must be reported.
    ///
    /// Guest images can live on a separate volume so one guest cannot block
    /// other lanes. `df` on the checkout root then misses them, so any other
    /// filesystem reached through `vm` is measured too.
    fn volumes(&self) -> Result<Vec<Volume>> {
        let mut volumes = vec![Volume::read(&self.host_root)?];
        if self.build_root != self.host_root
            && let Ok(build_root) = self.build_root.canonicalize()
            && !build_root.starts_with(&self.host_root)
        {
            volumes.push(Volume::read(&build_root)?);
        }
        let guests = self.host_root.join("vm");
        if guests.is_dir()
            && let Ok(guests) = guests.canonicalize()
            && !guests.starts_with(&self.host_root)
            && !volumes
                .iter()
                .any(|volume| guests.starts_with(&volume.path))
        {
            volumes.push(Volume::read(&guests)?);
        }
        Ok(volumes)
    }

    /// The worst any single volume is doing, and which one that is.
    ///
    /// Summing them would let a roomy volume hide a full one, which is the
    /// failure this split exists to prevent.
    fn worst_pressure(&self) -> Result<(Pressure, Volume)> {
        #[cfg(test)]
        if let Some(available) = self.available_sequence.borrow_mut().pop_front() {
            let volume = Volume {
                available,
                path: self.host_root.clone(),
                total: self.config.host.quota_bytes,
            };
            return Ok((self.pressure_of(&volume), volume));
        }
        let volume = least_free_volume(self.volumes()?)?;
        Ok((self.pressure_of(&volume), volume))
    }

    /// Pressure is what is left, not what was spent.
    ///
    /// Thresholds are written against `quota_bytes`, so this converts each to
    /// intended free space (`quota - reject`). On shared APFS, used bytes
    /// mislead: 170 GB used on 279 GB stayed `Normal` despite only 10 GB free.
    /// Jobs were already failing preflight for wanting 15 GB.
    ///
    /// This aligns the ladder with refusal: `quota - reject` equals required
    /// free space.
    fn pressure_of(&self, volume: &Volume) -> Pressure {
        pressure_for(
            volume.available,
            self.floor(self.config.host.soft_cleanup_bytes),
            self.floor(self.config.host.aggressive_cleanup_bytes),
            self.floor(self.config.host.reject_bytes),
        )
    }

    /// The free space a used-bytes threshold was asking for.
    fn floor(&self, threshold: u64) -> u64 {
        self.config.host.quota_bytes.saturating_sub(threshold)
    }

    /// What a volume is short of the floor the soft threshold asks for.
    ///
    /// The build-cache budget caps one cache without checking volume space.
    /// Two checkouts at 88 GB and 95 GB stayed under a 100 GB ceiling. Hourly
    /// passes freed nothing while jobs failed for low space.
    fn shortfall_to_the_floor(&self, volume: &Volume) -> u64 {
        self.floor(self.config.host.soft_cleanup_bytes)
            .saturating_sub(volume.available)
    }

    /// Cache namespaces nothing writes to any more, once they have gone quiet
    /// for a week.
    fn prune_retired_caches(&self, age: Duration) -> Result<()> {
        let directory = self.host_root.join("cache");
        if !directory.is_dir() {
            return Ok(());
        }
        for entry in fs::read_dir(&directory)
            .with_context(|| format!("reading cache directory {}", directory.display()))?
        {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if self
                .config
                .host
                .cache_namespaces
                .iter()
                .map(String::as_str)
                .chain(consts::PREVIOUS_CACHE_NAMESPACES)
                .any(|namespace| namespace == name.as_ref())
            {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.file_type().is_dir() || !older_than(&metadata, age)? {
                continue;
            }
            if self.active(&path) {
                info!(path = %path.display(), "keeping active CI path");
                continue;
            }
            info!(path = %path.display(), "removing retired cache namespace");
            self.remove_path(&path)?;
        }
        Ok(())
    }

    fn prune_host_trees(&self, relative: &str, age: Duration) -> Result<()> {
        self.prune_old_trees(&self.host_root, relative, age, Liveness::Ask)
    }

    /// Prune what the lanes leave behind in their scratch root.
    ///
    /// `CiEnvironment` points `TMPDIR` under [`scratch_root`], outside both CI
    /// roots, so earlier steps missed it. Cancelled jobs leak temporaries
    /// there steadily. On 2026-08-22, 68k directories held 3.5 `GiB`
    /// across three namespaces, growing about 660 `MiB` per day on the shared
    /// APFS container.
    ///
    /// Age alone decides eviction because entries belong to one job. One day is
    /// over ten times the longest lane. `prune_old_trees` visits children only,
    /// keeping the namespaces intact.
    fn prune_scratch_trees(&self, age: Duration) -> Result<()> {
        for trust in CacheTrust::ALL {
            self.prune_old_entries(&self.scratch_root, trust.as_str(), age, Liveness::Age, true)?;
        }
        self.prune_scratch_kache_with(age, &|path, deadline| {
            checkouts::tree_is_idle(self.process, path, deadline)
        })?;
        Ok(())
    }

    fn prune_scratch_kache_with(
        &self,
        age: Duration,
        is_idle: &dyn Fn(&Path, Instant) -> bool,
    ) -> Result<()> {
        let directory = self.scratch_root.join("kache");
        checkouts::reject_symlinks_under(&self.scratch_root, &directory)?;
        if !is_unlinked_dir(&directory)? {
            return Ok(());
        }
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if is_unlinked_dir(&path)? {
                self.retire_stale_tree(&directory, &path, age, is_idle, &|path| {
                    self.remove_path(path)
                })?;
            }
        }
        Ok(())
    }

    fn prune_old_trees(
        &self,
        root: &Path,
        relative: &str,
        age: Duration,
        liveness: Liveness,
    ) -> Result<()> {
        self.prune_old_entries(root, relative, age, liveness, false)
    }

    fn prune_old_entries(
        &self,
        root: &Path,
        relative: &str,
        age: Duration,
        liveness: Liveness,
        include_files: bool,
    ) -> Result<()> {
        let directory = root.join(relative);
        if !directory.is_dir() {
            return Ok(());
        }
        for entry in fs::read_dir(&directory)
            .with_context(|| format!("reading cleanup directory {}", directory.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if (!include_files && !metadata.file_type().is_dir()) || !older_than(&metadata, age)? {
                continue;
            }
            if liveness == Liveness::Ask && self.active(&path) {
                info!(path = %path.display(), "keeping active CI path");
                continue;
            }
            self.remove_path(&path)?;
        }
        Ok(())
    }

    fn prune_host_files(&self, relative: &str, age: Duration) -> Result<()> {
        let directory = self.host_root.join(relative);
        if !directory.is_dir() {
            return Ok(());
        }
        self.prune_old_files_recursive(&directory, age)
    }

    fn prune_old_files_recursive(&self, directory: &Path, age: Duration) -> Result<()> {
        let mut subdirectories = Vec::new();
        for entry in fs::read_dir(directory)
            .with_context(|| format!("reading cleanup directory {}", directory.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                if older_than(&metadata, age)? {
                    self.remove_path(&path)?;
                }
            } else if metadata.is_dir() {
                self.prune_old_files_recursive(&path, age)?;
                subdirectories.push(path);
            } else if metadata.is_file() && older_than(&metadata, age)? {
                self.remove_path(&path)?;
            }
        }
        for directory in subdirectories {
            if fs::read_dir(&directory)?.next().is_none() {
                self.remove_path(&directory)?;
            }
        }
        Ok(())
    }

    fn rotate_logs(&self) -> Result<()> {
        let directory = self.host_root.join("logs");
        if !directory.is_dir() {
            return Ok(());
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(&directory)
            .with_context(|| format!("reading log directory {}", directory.display()))?
        {
            let entry = entry.with_context(|| {
                format!("reading log directory entry in {}", directory.display())
            })?;
            paths.push(entry.path());
        }
        paths.sort();

        let mut first_error = None;
        for path in paths {
            if let Err(error) =
                log_rotation::rotate_log(&path, self.config.host.log_limit_bytes, |oldest| {
                    self.remove_path(oldest)
                })
            {
                if first_error.is_none() {
                    first_error = Some(error);
                } else {
                    warn!(
                        path = %path.display(),
                        error = %format_args!("{error:#}"),
                        "additional log rotation failed"
                    );
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn active(&self, path: &Path) -> bool {
        let lease_active = self.lease_directory_active(&path.join(".kithara-ci-leases"));
        let legacy_active = self.legacy_marker_active(&path.join(".kithara-ci-active"));
        if lease_active || legacy_active {
            return true;
        }
        self.process
            .command("/usr/sbin/lsof")
            .arg("-t")
            .arg("+D")
            .arg(path)
            .output()
            .as_ref()
            .is_ok_and(reports_open_files)
    }

    fn lease_directory_active(&self, leases: &Path) -> bool {
        match fs::symlink_metadata(leases) {
            Ok(metadata) if metadata.file_type().is_dir() => self.owner_lease_active(leases),
            Ok(_) => {
                warn!(path = %leases.display(), "unsupported CI cache lease directory type");
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                warn!(path = %leases.display(), %error, "could not inspect CI cache leases");
                true
            }
        }
    }

    fn legacy_marker_active(&self, legacy: &Path) -> bool {
        match fs::symlink_metadata(legacy) {
            Ok(metadata) if metadata.file_type().is_file() => {
                self.lease_is_fresh(legacy, &metadata)
            }
            Ok(_) => {
                warn!(path = %legacy.display(), "unsupported legacy CI cache lease type");
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                warn!(path = %legacy.display(), %error, "could not inspect legacy CI cache lease");
                true
            }
        }
    }

    fn owner_lease_active(&self, directory: &Path) -> bool {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => {
                warn!(path = %directory.display(), %error, "could not read CI cache leases");
                return true;
            }
        };
        let mut active = false;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    warn!(path = %directory.display(), %error, "could not read a CI cache lease");
                    active = true;
                    continue;
                }
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_file() => metadata,
                Ok(_) => {
                    warn!(path = %path.display(), "unsupported CI cache lease type");
                    active = true;
                    continue;
                }
                Err(error) => {
                    warn!(path = %path.display(), %error, "could not inspect CI cache lease");
                    active = true;
                    continue;
                }
            };
            active |= self.lease_is_fresh(&path, &metadata);
        }
        active
    }

    fn lease_is_fresh(&self, marker: &Path, metadata: &fs::Metadata) -> bool {
        let lease = Duration::from_secs(self.config.host.active_lease_hours * 60 * 60);
        match older_than(metadata, lease) {
            Ok(false) => true,
            Ok(true) => {
                warn!(path = %marker.display(), "removing stale CI cache lease");
                if let Err(error) = fs::remove_file(marker) {
                    warn!(path = %marker.display(), %error, "could not remove stale CI cache lease");
                }
                false
            }
            Err(error) => {
                warn!(path = %marker.display(), %error, "could not read CI cache lease age");
                true
            }
        }
    }

    fn remove_path(&self, path: &Path) -> Result<()> {
        if !self.is_removable(path) {
            bail!("refusing to remove unsafe CI path: {}", path.display());
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
        } else {
            fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
        }
    }

    /// Delete the macOS job VM once no runner is serving from it.
    ///
    /// The lane clones [`JOB_VM_NAME`](consts::JOB_VM_NAME) and destroys it at
    /// loop boundaries. Dead runners can orphan it, and age pruning skips the
    /// bundle directory to protect the base bundle (`tart create --from-ipsw`).
    ///
    /// On 2026-08-22, a ten-day-old stopped clone sat uncollected. Because
    /// `tart clone` copies on write, deleting it frees only diverged blocks,
    /// not the apparent 38 `GiB`. Named deletion with `tart` avoids touching
    /// the base bundle; both idle signals are required to spare booting or
    /// waiting guests.
    fn prune_abandoned_job_vms(&self, age: Duration) {
        let tart = self.config.host.brew_tool("tart");
        let Ok(Some(home)) = self.config.host.tart_home() else {
            return;
        };
        let bundle = home.join("vms").join(consts::JOB_VM_NAME);
        if !tart.is_file() || !bundle.is_dir() {
            return;
        }
        let Some(touched) = newest_part_mtime(&bundle) else {
            return;
        };
        if !older_than_time(touched, age) || self.job_vm_is_running(&tart) {
            return;
        }
        info!(vm = consts::JOB_VM_NAME, bundle = %bundle.display(), "removing abandoned macOS job VM");
        let mut command = self.process.command(&tart);
        command.args(["delete", consts::JOB_VM_NAME]);
        if let Err(error) = self
            .process
            .run_command(&mut command, "delete abandoned CI macOS VM")
        {
            warn!(%error, "abandoned macOS job VM cleanup failed");
        }
    }

    /// Whether `tart` reports the job VM as running.
    ///
    /// A question that cannot be answered answers `true`: an unreadable listing
    /// must not become permission to delete a guest that can be serving jobs.
    fn job_vm_is_running(&self, tart: &Path) -> bool {
        let Ok(output) = self
            .process
            .command(tart)
            .args(["list", "--format", "json"])
            .output()
        else {
            return true;
        };
        if !output.status.success() {
            return true;
        }
        let Ok(listed) = serde_json::from_slice::<Vec<TartVm>>(&output.stdout) else {
            return true;
        };
        listed
            .iter()
            .any(|vm| vm.name == consts::JOB_VM_NAME && vm.running)
    }

    #[cfg(unix)]
    fn prune_cargo_git(&self, lockfile: &str, age: Duration) -> Result<()> {
        let home = self.build_root.join(consts::CARGO_HOME_DIR);
        let git = home.join("git");
        let checkouts = git.join("checkouts");
        for path in [&home, &git, &checkouts] {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {}", path.display()));
                }
            }
        }
        let pinned = git_revisions(lockfile)?;
        let mut locks = Vec::new();
        for name in [".package-cache", ".package-cache-mutate"] {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(home.join(name))?;
            match FileLock::try_exclusive(file) {
                Ok(lock) => locks.push(lock),
                Err(fs4::TryLockError::WouldBlock) => {
                    info!(
                        lock = name,
                        "Cargo owns its source cache; deferring Git checkout cleanup"
                    );
                    return Ok(());
                }
                Err(fs4::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        for repository in fs::read_dir(&checkouts)? {
            let repository = repository?;
            if !repository.file_type()?.is_dir() || repository.file_type()?.is_symlink() {
                continue;
            }
            for revision in fs::read_dir(repository.path())? {
                let revision = revision?;
                let path = revision.path();
                let relative = path.strip_prefix(&checkouts)?;
                if !is_cargo_git_revision(relative) {
                    continue;
                }
                let metadata = fs::symlink_metadata(&path)?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    continue;
                }
                let name = revision.file_name();
                let Some(name) = name.to_str() else { continue };
                let name = name.to_ascii_lowercase();
                if pinned.iter().any(|pin| pin.starts_with(&name)) || !older_than(&metadata, age)? {
                    continue;
                }
                match fs::symlink_metadata(path.join(".cargo-ok")) {
                    Ok(marker) if marker.file_type().is_file() => {}
                    Ok(_) => continue,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(error).context("inspect Cargo checkout completion marker");
                    }
                }
                info!(path = %path.display(), "removing stale unreferenced Cargo Git checkout");
                crate::ci::cache::snapshot::invalidate_sources(&home)?;
                self.remove_path(&path)?;
            }
        }
        Ok(())
    }

    fn is_removable(&self, target: &Path) -> bool {
        is_removable_under(&self.host_root, target, &self.config.host.removable_roots)
            || is_removable_under(&self.build_root, target, &["workspaces"])
            || target
                .strip_prefix(
                    self.build_root
                        .join(consts::CARGO_HOME_DIR)
                        .join("git/checkouts"),
                )
                .is_ok_and(is_cargo_git_revision)
            || is_removable_under(
                &self.scratch_root,
                target,
                &CacheTrust::ALL.map(CacheTrust::as_str),
            )
            || is_removable_under(&self.scratch_root, target, &["kache"])
    }

    /// The largest trees under the CI roots, largest first.
    ///
    /// Measured two levels down to name subsystems (`vm/tart`, `cache/trusted`,
    /// or one runner workspace). Empty first-level directories stand for
    /// themselves.
    ///
    /// Runs one `du` over every root and logs duration, unlike the old
    /// in-process walk after `cleanup completed`. Sizes report allocated bytes.
    /// Unreadable paths exit non-zero and log warnings; remaining results still
    /// stand while jobs run.
    fn largest_trees(&self, count: usize) -> Vec<(PathBuf, u64)> {
        let mut roots = vec![self.host_root.clone()];
        if !self.build_root.starts_with(&self.host_root) {
            roots.push(self.build_root.clone());
        }
        let label = "measure the largest CI trees";
        info!(step = label, "starting");
        let started = Instant::now();
        let output = self.process.resolve_program("du").and_then(|du| {
            let mut command = self.process.command(du);
            command.args(["-k", "-d", "2"]).args(&roots);
            crate::child::output(&mut command, None, consts::CONTROL_TIMEOUT)
        });
        info!(
            step = label,
            seconds = started.elapsed().as_secs_f64(),
            "done"
        );
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                warn!(%error, "could not measure the CI trees");
                return Vec::new();
            }
        };
        let mut sizes = deepest_trees(&String::from_utf8_lossy(&output.stdout), &roots);
        sizes.sort_unstable_by_key(|(_, bytes)| Reverse(*bytes));
        sizes.truncate(count);
        sizes
    }
}

/// The holders as `path=bytes`, largest first, for a message that is read once
/// and acted on.
fn name_holders(holders: &[(PathBuf, u64)]) -> String {
    if holders.is_empty() {
        return "trees this pass could not measure".to_string();
    }
    holders
        .iter()
        .take(5)
        .map(|(path, bytes)| format!("{}={bytes}", path.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The second-level trees of a `du -k -d 2` listing over `roots`, and the
/// first-level ones with nothing listed below them, in bytes.
fn deepest_trees(listing: &str, roots: &[PathBuf]) -> Vec<(PathBuf, u64)> {
    let entries: Vec<(PathBuf, usize, u64)> = listing
        .lines()
        .filter_map(|line| {
            let (kib, path) = line.split_once('\t')?;
            let bytes = kib.parse::<u64>().ok()?.saturating_mul(1024);
            let path = PathBuf::from(path);
            let depth = roots
                .iter()
                .find_map(|root| path.strip_prefix(root).ok())?
                .components()
                .count();
            Some((path, depth, bytes))
        })
        .collect();
    let parents: BTreeSet<&Path> = entries
        .iter()
        .filter(|(_, depth, _)| *depth == 2)
        .filter_map(|(path, _, _)| path.parent())
        .collect();
    entries
        .iter()
        .filter(|(path, depth, _)| {
            *depth == 2 || (*depth == 1 && !parents.contains(path.as_path()))
        })
        .map(|(path, _, bytes)| (path.clone(), *bytes))
        .collect()
}

fn is_removable_under(root: &Path, target: &Path, removable_roots: &[impl AsRef<str>]) -> bool {
    if !root.is_absolute() || !target.is_absolute() {
        return false;
    }
    let Ok(relative) = target.strip_prefix(root) else {
        return false;
    };
    let mut components = relative.components();
    let Some(Component::Normal(first)) = components.next() else {
        return false;
    };
    removable_roots
        .iter()
        .any(|allowed| first == std::ffi::OsStr::new(allowed.as_ref()))
        && components.next().is_some()
        && relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn is_cargo_git_revision(relative: &Path) -> bool {
    let mut parts = relative.components();
    let (Some(Component::Normal(repository)), Some(Component::Normal(revision)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Some((name, hash)) = repository.to_str().and_then(|name| name.rsplit_once('-')) else {
        return false;
    };
    let Some(revision) = revision.to_str() else {
        return false;
    };
    !name.is_empty()
        && hash.len() == 16
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        && (7..=40).contains(&revision.len())
        && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(unix)]
fn git_revisions(lockfile: &str) -> Result<BTreeSet<String>> {
    let lock: toml::Table = toml::from_str(lockfile).context("parse installed Cargo lockfile")?;
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .context("Cargo lockfile has no package list")?;
    let mut revisions = BTreeSet::new();
    for package in packages {
        let package = package
            .as_table()
            .context("Cargo lock package is not a table")?;
        let Some(source) = package.get("source") else {
            continue;
        };
        let source = source
            .as_str()
            .context("Cargo lock source is not a string")?;
        if source.starts_with("git+") {
            let (_, revision) = source
                .rsplit_once('#')
                .context("Cargo Git source has no precise revision")?;
            ensure!(
                revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "Cargo Git source has an invalid precise revision"
            );
            revisions.insert(revision.to_ascii_lowercase());
        }
    }
    Ok(revisions)
}

/// Floors are free-space limits, so a smaller number is a tighter one: at or
/// below `reject` the volume refuses work.
pub(super) fn pressure_for(available: u64, soft: u64, aggressive: u64, reject: u64) -> Pressure {
    if available <= reject {
        Pressure::Reject
    } else if available <= aggressive {
        Pressure::Aggressive
    } else if available <= soft {
        Pressure::Soft
    } else {
        Pressure::Normal
    }
}

/// `launchctl list` prints `PID  status  label`. A dash in the PID column marks
/// a `KeepAlive` agent that stays loaded without a process, showing a crash
/// loop.
fn agent_states_from<'a>(
    listing: &str,
    always_on: &'a [String],
) -> BTreeMap<&'a str, &'static str> {
    always_on
        .iter()
        .map(|name| {
            let label = format!("com.zvuk.kithara-ci.{name}");
            let state = listing
                .lines()
                .find_map(|line| {
                    let mut columns = line.split_whitespace();
                    let pid = columns.next()?;
                    columns.next()?;
                    (columns.next()? == label).then(|| {
                        if pid == "-" {
                            "stopped"
                        } else {
                            consts::AGENT_RUNNING
                        }
                    })
                })
                .unwrap_or("not-loaded");
            (name.as_str(), state)
        })
        .collect()
}

fn validate_root(root: &Path) -> Result<()> {
    if !root.is_absolute() || !root.is_dir() {
        bail!("CI root is not mounted: {}", root.display());
    }
    if fs::symlink_metadata(root)?.file_type().is_symlink() {
        bail!("CI root must not be a symlink: {}", root.display());
    }
    Ok(())
}

fn older_than(metadata: &fs::Metadata, age: Duration) -> Result<bool> {
    let modified = metadata.modified().context("reading modification time")?;
    Ok(older_than_time(modified, age))
}

fn older_than_time(modified: SystemTime, age: Duration) -> bool {
    SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
        > age
}

fn is_numeric_dir_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(super) fn is_unlinked_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(!meta.file_type().is_symlink() && meta.file_type().is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

fn subtree_is_stale_and_unretained(root: &Path, age: Duration, check_root_mtime: bool) -> bool {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return false;
        }
        if (check_root_mtime || dir != root) && !older_than(&meta, age).unwrap_or(false) {
            return false;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let path = entry.path();
            let Ok(entry_meta) = fs::symlink_metadata(&path) else {
                return false;
            };
            if entry_meta.file_type().is_symlink() {
                return false;
            }
            if !check_root_mtime
                && dir == root
                && path
                    .file_name()
                    .is_some_and(|name| name == kithara_devtools::lease::FILE)
            {
                continue;
            }
            if path
                .file_name()
                .is_some_and(|name| name == consts::IOS_BUILD_RETENTION_MARKER)
                && !older_than(&entry_meta, consts::IOS_BUILD_RETENTION).unwrap_or(false)
            {
                return false;
            }
            if !older_than(&entry_meta, age).unwrap_or(false) {
                return false;
            }
            if entry_meta.file_type().is_dir() {
                stack.push(path);
            }
        }
    }
    true
}

/// When the parts of a VM bundle were last written, newest first.
///
/// The bundle directory mtime changes only when `tart` adds or removes parts
/// during cloning. It stays old while gigabytes write to the disk image. The
/// newest part shows last guest activity. Empty directories return `None`.
fn newest_part_mtime(bundle: &Path) -> Option<SystemTime> {
    fs::read_dir(bundle)
        .ok()?
        .filter_map(|entry| entry.ok()?.metadata().ok()?.modified().ok())
        .max()
}

fn writable_probe(directory: &Path) -> Result<()> {
    let path = directory.join(format!(".kithara-write-probe-{}", std::process::id()));
    let result = fs::write(&path, b"probe")
        .with_context(|| format!("CI directory is not writable: {}", directory.display()));
    let cleanup =
        fs::remove_file(&path).with_context(|| format!("removing write probe {}", path.display()));
    result.and(cleanup)
}

/// `lsof -t` can report owners and still exit with a search error. Those PIDs
/// keep the directory live regardless of the exit status.
fn reports_open_files(output: &Output) -> bool {
    !output.stdout.is_empty()
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, ffi::OsString, fs::FileTimes, time::SystemTime};

    use kithara_devtools::lock::FileLock;

    use super::*;
    #[cfg(unix)]
    use crate::testing::{install_script, install_scripted_double};
    use crate::{
        ci::{config::fixture, previous_layout::previous_layout},
        testing::install_double,
    };

    /// Lane `lint`'s build, holding one artifact, in the root an executor
    /// names beside a checkout under `build_root`.
    #[cfg(unix)]
    fn a_build_beside_a_checkout(build_root: &Path) -> PathBuf {
        let root = build_root.join("workspaces/gitlab/runner/0/disrupt/kithara.target");
        let build = root.join("lint");
        fs::create_dir_all(build.join("debug")).unwrap();
        fs::write(build.join("debug/artifact.bin"), vec![0_u8; 200]).unwrap();
        std::os::unix::fs::symlink("lint", root.join(consts::BUILD_ALIAS)).unwrap();
        build
    }

    fn config(root: &Path) -> CiConfig {
        let mut config = fixture();
        config.host.host_root = root.to_path_buf();
        config.host.cache_root_macos = root.join("cache");
        config.host.cache_root_linux = root.join("cache");
        config.host.cache_root_windows = root.join("cache");
        config.host.quota_bytes = 300;
        config.host.reject_bytes = 285;
        config.host.aggressive_cleanup_bytes = 270;
        config.host.soft_cleanup_bytes = 240;
        config
    }

    #[test]
    fn cleanup_collects_local_compiler_stores_before_budgeting_builds() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let stores = [
            format!("cache/trusted/{platform}/kache"),
            format!("cache/quarantine/{platform}/kache"),
            "cache/kache/store".to_owned(),
            "cache/trusted/another-platform/kache".to_owned(),
        ];
        for relative in &stores {
            let store = directory.path().join(relative);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), "owned by kache").unwrap();
        }
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["kache", "gc", "--json"],
                r#"{"success":true,"skipped":false,"disk":{"store_bytes":3600000000,"store_limit_bytes":4000000000}}"#,
            ),
        );
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([consts::FREE_NORMAL; 3]);

        storage.cleanup().unwrap();

        let recorded = process.recorded().unwrap();
        let collections = recorded
            .steps()
            .iter()
            .filter(|step| step.args == ["gc", "--json"])
            .collect::<Vec<_>>();
        assert_eq!(collections.len(), 2);
        assert!(
            collections
                .iter()
                .all(|step| { step.env.get("KACHE_LOCAL_ONLY").map(String::as_str) == Some("1") })
        );
        for relative in &stores {
            assert_eq!(
                fs::read_to_string(directory.path().join(relative).join("index.db")).unwrap(),
                "owned by kache"
            );
        }
    }

    #[test]
    fn service_footprint_is_reported_without_spending_service_objects() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        let service = directory.path().join("services/ci-cache");
        fs::create_dir_all(service.join("data")).unwrap();
        fs::write(service.join("data/object"), b"service owns eviction").unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_reply(&["du", "-sk"], &format!("32768\t{}\n", service.display())),
        );
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([35, 35, 35, 35]);
        fs::create_dir_all(&storage.simulator_runtime_root).unwrap();
        let runtime = storage.simulator_runtime_root.join("runtime.dmg");
        fs::write(&runtime, b"system runtime").unwrap();
        let devices = storage
            .developer_root
            .as_ref()
            .unwrap()
            .join("CoreSimulator/Devices");
        let device = devices.join("old-ci-device/data/container");
        fs::create_dir_all(device.parent().unwrap()).unwrap();
        fs::write(&device, b"simulator state").unwrap();
        age_tree(&devices, SystemTime::now() - 2 * HostStorage::DAY);
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();

        tracing::subscriber::with_default(subscriber, || storage.cleanup()).unwrap();

        let output = fs::read_to_string(log.path()).unwrap();
        assert!(output.contains("external storage accounted"));
        assert!(output.contains("cache-service"));
        assert!(output.contains("33554432"));
        let footprints = storage.storage_footprints();
        let reported = footprints.iter().find(|item| item.path == service).unwrap();
        assert_eq!(reported.allocated_bytes, Some(32768 * 1024));
        assert_eq!(reported.owner, "cache-service");
        assert!(storage.remove_path(&service).is_err());
        assert_eq!(
            fs::read(service.join("data/object")).unwrap(),
            b"service owns eviction"
        );
        assert!(storage.remove_path(&runtime).is_err());
        assert_eq!(fs::read(&runtime).unwrap(), b"system runtime");
        assert_eq!(fs::read(&device).unwrap(), b"simulator state");
        let simulator = footprints.iter().find(|item| item.path == devices).unwrap();
        assert_eq!(simulator.owner, "simulator-devices");
        assert_eq!(simulator.allocated_bytes, Some(32768 * 1024));
        assert!(
            footprints
                .iter()
                .any(|item| item.owner == "system-runtimes")
        );
        assert_eq!(
            storage.shortfall_to_the_floor(&Volume {
                path: directory.path().to_path_buf(),
                total: 300,
                available: 35,
            }),
            25,
            "report-only bytes must not be subtracted from shared free space"
        );
        assert!(
            process
                .recorded()
                .unwrap()
                .steps()
                .iter()
                .all(|step| { !step.args.iter().any(|arg| arg == "simctl") })
        );
    }

    #[test]
    fn unreadable_footprint_is_unknown_in_health() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        fs::create_dir_all(directory.path().join("services/ci-cache")).unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(&["du", "-sk"], "unreadable"),
        );
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        let value = serde_json::to_value(storage.storage_footprints()).unwrap();

        assert_eq!(value[0]["owner"], "cache-service");
        assert!(value[0]["allocated_bytes"].is_null());
    }

    #[test]
    fn cleanup_warns_about_disabled_pipeline_retirement_under_pressure() {
        for (available, warns) in [(0, true), (30, true), (60, false), (61, false)] {
            let directory = tempfile::tempdir().unwrap();
            let mut cfg = config(directory.path());
            cfg.host.build_root = Some(directory.path().join("builds"));
            assert!(cfg.host.pipeline_checkout_cleanup.is_none());
            let workspaces = cfg.host.build_root().join("workspaces/gitlab");
            let workspace = workspaces.join("group/project/99/apple-ios-test/7");
            fs::create_dir_all(&workspace).unwrap();
            fs::write(workspace.join("source.rs"), b"producer checkout").unwrap();
            let process = Process::recording(directory.path(), Recording::default());
            let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
            storage.set_available_sequence([available, 61, 61]);
            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(log.reopen().unwrap())
                .finish();

            tracing::subscriber::with_default(subscriber, || storage.cleanup()).unwrap();

            let output = fs::read_to_string(log.path()).unwrap();
            assert_eq!(
                output.contains("pipeline checkout cleanup is disabled"),
                warns
            );
            if warns {
                assert!(output.contains("configure pipeline_checkout_cleanup"));
                assert!(output.contains("using age-based retirement"));
                assert!(output.contains(&workspaces.display().to_string()));
            }
            assert!(workspace.join("source.rs").is_file());
        }
    }

    #[cfg(unix)]
    fn git_checkout(root: &Path, revision: &str, age: Duration) -> PathBuf {
        let path = root
            .join("cargo/git/checkouts/dependency-0123456789abcdef")
            .join(revision);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(".cargo-ok"), "").unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn cargo_git_cleanup_keeps_pins_fresh_unknown_and_foreign_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let cfg = config(root);
        let pins = git_revisions(HostStorage::CARGO_LOCK).unwrap();
        let pin = pins.first().expect("workspace has a pinned Git dependency");
        assert!(!pins.iter().any(|pin| pin.starts_with("bbbbbbb")));
        let pinned = git_checkout(root, &pin[..7], 8 * HostStorage::DAY);
        let uppercase = git_checkout(root, &pin.to_ascii_uppercase(), 8 * HostStorage::DAY);
        let stale = git_checkout(root, "bbbbbbb", 8 * HostStorage::DAY);
        let marker = root.join("cargo/.kithara-source-snapshot");
        fs::write(&marker, "previous-layer").unwrap();
        let fresh = git_checkout(root, "ccccccc", Duration::ZERO);
        let unknown = git_checkout(root, "unknown", 8 * HostStorage::DAY);
        let incomplete = git_checkout(root, "ddddddd", 8 * HostStorage::DAY);
        fs::remove_file(incomplete.join(".cargo-ok")).unwrap();
        let unknown_repository = root.join("cargo/git/checkouts/unrecognized");
        fs::create_dir(&unknown_repository).unwrap();
        let unknown_source = unknown_repository.join("fffffff");
        fs::rename(
            git_checkout(root, "fffffff", 8 * HostStorage::DAY),
            &unknown_source,
        )
        .unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let kept = git_checkout(foreign.path(), "eeeeeee", 8 * HostStorage::DAY);
        let checkouts = root.join("cargo/git/checkouts");
        std::os::unix::fs::symlink(
            foreign
                .path()
                .join("cargo/git/checkouts/dependency-0123456789abcdef"),
            checkouts.join("foreign"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&kept, pinned.parent().unwrap().join("eeeeeee")).unwrap();
        let process = Process::recording(root, Recording::default());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([consts::FREE_NORMAL; 3]);
        assert!(!root.join("Cargo.lock").exists());
        storage.cleanup().unwrap();
        assert!(
            !stale.exists(),
            "unreferenced stale Git sources must be reclaimed"
        );
        assert!(
            !marker.exists(),
            "pruned sources invalidate local layer presence"
        );
        for path in [
            pinned,
            uppercase,
            fresh,
            unknown,
            incomplete,
            unknown_source,
            kept,
        ] {
            assert!(path.exists(), "{} must be preserved", path.display());
        }
        assert!(
            checkouts
                .join("foreign")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cargo_git_cleanup_yields_to_downloaders_and_compiler_readers() {
        for (name, shared) in [
            (".package-cache", false),
            (".package-cache-mutate", false),
            (".package-cache-mutate", true),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let cfg = config(root);
            let stale = git_checkout(root, "bbbbbbb", 8 * HostStorage::DAY);
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(root.join("cargo").join(name))
                .unwrap();
            let held = if shared {
                FileLock::try_shared(file)
            } else {
                FileLock::try_exclusive(file)
            }
            .unwrap();
            let process = Process::recording(root, Recording::default());
            let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
            storage.set_available_sequence([consts::FREE_NORMAL; 6]);
            storage.cleanup().unwrap();
            assert!(stale.exists(), "{name} holder owns its source lifetime");
            drop(held);
            storage.cleanup().unwrap();
            assert!(!stale.exists(), "unowned stale sources must be reclaimed");
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_git_cleanup_rejects_an_unknown_installed_lock() {
        for source in [
            "not a lockfile",
            "version = 4",
            "version = 4\n[[package]]\nsource = \"git+https://example.invalid/source#short\"\n",
            "version = 4\n[[package]]\nsource = 7\n",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let cfg = config(root);
            let stale = git_checkout(root, "bbbbbbb", 8 * HostStorage::DAY);
            let process = Process::recording(root, Recording::default());
            let storage = HostStorage::for_test(&cfg, &process).unwrap();
            assert!(
                storage
                    .prune_cargo_git(source, 7 * HostStorage::DAY)
                    .is_err()
            );
            assert!(stale.exists());
        }
    }

    fn rustup_recording(cfg: &CiConfig) -> Recording {
        let stable = format!("{}-aarch64-apple-darwin", cfg.pins.stable_toolchain);
        let nightly = format!("{}-aarch64-apple-darwin", cfg.pins.nightly_toolchain);
        let components = consts::MAC_STABLE_COMPONENTS
            .iter()
            .map(|(_, prefix)| {
                if *prefix == "rust-src" {
                    (*prefix).to_owned()
                } else {
                    format!("{prefix}-aarch64-apple-darwin")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let targets = toolchain::stable_targets().join("\n");
        Recording::default()
            .with_env("RUSTUP_TOOLCHAIN", "")
            .with_env("KITHARA_PIPELINE_KIND", "")
            .with_reply(&["rustup", "default"], &format!("{stable} (default)\n"))
            .with_reply(
                &["rustup", "toolchain", "list"],
                &format!("{stable} (default)\n{nightly}\n"),
            )
            .with_reply(&["rustup", "component", "list"], &components)
            .with_reply(&["rustup", "target", "list"], &targets)
    }

    #[test]
    fn admit_clone_path_rejects_a_checkout_that_is_not_the_ios_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_env("GIT_CLONE_PATH", "/tmp/ci/group/project/side")
                .with_env("CI_BUILDS_DIR", "/tmp/ci")
                .with_env("CI_PROJECT_PATH", "group/project")
                .with_env("CI_PIPELINE_ID", "99")
                .with_env("CI_JOB_ID", "7"),
        );
        let error = admit_clone_path(&process).unwrap_err();
        assert!(error.to_string().contains("apple-ios-test"), "{error:#}");
    }

    #[test]
    fn admit_clone_path_accepts_the_ios_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_env(
                    "GIT_CLONE_PATH",
                    "/tmp/ci/group/project/99/apple-ios-test/7",
                )
                .with_env("CI_BUILDS_DIR", "/tmp/ci")
                .with_env("CI_PROJECT_PATH", "group/project")
                .with_env("CI_PIPELINE_ID", "99")
                .with_env("CI_JOB_ID", "7")
                .with_env("KITHARA_CI_PHASE", "produce"),
        );
        admit_clone_path(&process).unwrap();
    }

    #[test]
    fn admit_clone_path_accepts_native_and_safari_attempts() {
        for suite in ["apple-test", "apple-test-flash-off", "apple-safari"] {
            let directory = tempfile::tempdir().unwrap();
            let process = Process::recording(
                directory.path(),
                Recording::default()
                    .with_env(
                        "GIT_CLONE_PATH",
                        &format!("/tmp/ci/group/project/99/{suite}/7"),
                    )
                    .with_env("CI_BUILDS_DIR", "/tmp/ci")
                    .with_env("CI_PROJECT_PATH", "group/project")
                    .with_env("CI_PIPELINE_ID", "99")
                    .with_env("CI_JOB_ID", "7")
                    .with_env("KITHARA_CI_PHASE", "produce"),
            );
            admit_clone_path(&process).unwrap();
        }
    }

    #[test]
    fn admit_clone_path_keeps_the_producer_own_job_id() {
        let directory = tempfile::tempdir().unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_env("GIT_CLONE_PATH", "/tmp/ci/group/project/99/apple-test/7")
                .with_env("CI_BUILDS_DIR", "/tmp/ci")
                .with_env("CI_PROJECT_PATH", "group/project")
                .with_env("CI_PIPELINE_ID", "99")
                .with_env("CI_JOB_ID", "9")
                .with_env("KITHARA_CI_PHASE", "produce"),
        );
        assert!(
            admit_clone_path(&process)
                .unwrap_err()
                .to_string()
                .contains("CI_JOB_ID")
        );
    }

    #[test]
    fn preflight_reclaims_before_its_final_capacity_check() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let stale = scratch_entry(directory.path(), "trusted", 4 * HostStorage::DAY);
        let live = scratch_entry(directory.path(), "review", Duration::from_secs(60));
        let cfg = config(directory.path());
        let process = Process::recording(directory.path(), rustup_recording(&cfg));
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([0, 61, 61, 61]);

        storage.preflight().unwrap();

        assert!(!stale.exists(), "preflight must run the existing cleanup");
        assert!(live.exists(), "the existing retention policy still applies");
    }

    #[test]
    fn preflight_checks_the_ci_directories_after_a_cleanup_error() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let process = Process::recording(directory.path(), rustup_recording(&cfg));
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        // Cleanup cannot restore its soft floor.
        storage.set_available_sequence([30, 30, 30, 30, 61]);
        storage.preflight().unwrap();

        fs::remove_dir(directory.path().join("toolchains")).unwrap();
        storage.set_available_sequence([61; 4]);
        let error = storage.preflight().unwrap_err();
        assert!(
            error.to_string().contains("missing CI directory"),
            "{error:#}"
        );
    }

    /// A job on a full volume waits in its room gate for a neighbour to free
    /// space. Preflight refusing first bypassed that wait.
    #[test]
    fn preflight_leaves_a_full_volume_to_the_jobs_room_gate() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let process = Process::recording(directory.path(), rustup_recording(&cfg));
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([0; 6]);

        storage.preflight().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn preflight_leaves_peer_cleanup_owned_and_reclaims_after_its_release() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let stale = scratch_entry(directory.path(), "trusted", 4 * HostStorage::DAY);
        let open = || fs::File::open(directory.path()).unwrap();
        let peer = FileLock::try_exclusive(open()).unwrap();
        let cfg = config(directory.path());
        let process = Process::recording(directory.path(), rustup_recording(&cfg));
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([61; 5]);

        storage.preflight().unwrap();
        assert!(stale.exists(), "a peer owns this cleanup pass");
        assert!(matches!(
            FileLock::try_exclusive(open()),
            Err(fs4::TryLockError::WouldBlock)
        ));

        drop(peer);
        storage.preflight().unwrap();
        assert!(!stale.exists(), "a released lock must not suppress cleanup");
    }

    #[test]
    fn preflight_rejects_a_host_missing_a_pinned_target() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let targets_without_android = toolchain::stable_targets()
            .into_iter()
            .filter(|target| *target != "aarch64-linux-android")
            .collect::<Vec<_>>()
            .join("\n");
        let recording = rustup_recording(&cfg)
            .with_reply(&["rustup", "target", "list"], &targets_without_android);
        let process = Process::recording(directory.path(), recording);
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([61; 5]);

        let error = storage
            .preflight()
            .expect_err("a host missing a pinned target must fail preflight before building");
        let message = format!("{error:#}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(message.contains("aarch64-linux-android"), "{message}");
    }

    #[test]
    fn preflight_rejects_a_host_missing_a_pinned_component() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let recording = rustup_recording(&cfg).with_reply(
            &["rustup", "component", "list"],
            "llvm-tools-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\nrust-src\n",
        );
        let process = Process::recording(directory.path(), recording);
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([61; 5]);

        let error = storage
            .preflight()
            .expect_err("a host missing clippy must fail preflight");
        let message = format!("{error:#}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(message.contains("clippy"), "{message}");
    }

    #[test]
    fn preflight_rejects_a_host_with_a_different_default_toolchain() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let recording = rustup_recording(&cfg).with_reply(
            &["rustup", "default"],
            "1.99.0-aarch64-apple-darwin (default)\n",
        );
        let process = Process::recording(directory.path(), recording);
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([61; 5]);

        let error = storage
            .preflight()
            .expect_err("a drifted default toolchain must fail preflight");
        let message = format!("{error:#}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(message.contains("1.99.0-aarch64-apple-darwin"), "{message}");
    }

    #[test]
    fn preflight_rejects_an_uninstalled_rustup_toolchain_override() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let recording = rustup_recording(&cfg).with_env("RUSTUP_TOOLCHAIN", "1.101.0");
        let process = Process::recording(directory.path(), recording);
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([61; 5]);

        let error = storage.preflight().expect_err(
            "an uninstalled RUSTUP_TOOLCHAIN override must fail before rustup auto-downloads",
        );
        let message = format!("{error:#}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(message.contains("1.101.0"), "{message}");
    }

    #[test]
    fn preflight_allows_provision_runs_to_repair_a_drifted_host() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let recording = rustup_recording(&cfg)
            .with_env("KITHARA_PIPELINE_KIND", "provision")
            .with_reply(
                &["rustup", "default"],
                "1.99.0-aarch64-apple-darwin (default)\n",
            );
        let process = Process::recording(directory.path(), recording);
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([61; 5]);

        storage
            .preflight()
            .expect("host:provision must be admitted so it can repair a drifted toolchain");
    }

    #[test]
    fn reported_open_files_survive_lsof_search_errors() {
        let directory = tempfile::tempdir().unwrap();
        let lsof = install_double(directory.path(), "lsof");
        let process = Process::new(directory.path(), BTreeMap::new());
        for (stdout, active) in [("86343\n", true), ("", false)] {
            let output = process
                .command(&lsof)
                .env("KITHARA_TEST_RULES", "*:*:*=1")
                .env("KITHARA_TEST_STDOUT", stdout)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(reports_open_files(&output), active);
        }
    }

    #[test]
    fn pressure_thresholds_are_exact() {
        // 300 GB quota with 240/270/285 used-byte thresholds keeps 60/30/15
        // free.
        assert_eq!(pressure_for(61, 60, 30, 15), Pressure::Normal);
        assert_eq!(pressure_for(60, 60, 30, 15), Pressure::Soft);
        assert_eq!(pressure_for(30, 60, 30, 15), Pressure::Aggressive);
        assert_eq!(pressure_for(15, 60, 30, 15), Pressure::Reject);
    }

    #[test]
    fn shared_apfs_container_pressure_uses_real_free_space_below_quota() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.quota_bytes = 300_000_000_000;
        cfg.host.soft_cleanup_bytes = 240_000_000_000;
        cfg.host.aggressive_cleanup_bytes = 270_000_000_000;
        cfg.host.reject_bytes = 285_000_000_000;
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let volume = least_free_volume(vec![
            Volume {
                path: directory.path().join("ci"),
                total: 300_000_000_000,
                available: 25 * 1024 * 1024 * 1024,
            },
            Volume {
                path: directory.path().join("build"),
                total: 1_000_000_000_000,
                available: 19 * 1024 * 1024 * 1024,
            },
        ])
        .unwrap();
        assert_eq!(volume.path, directory.path().join("build"));
        assert_eq!(storage.pressure_of(&volume), Pressure::Aggressive);
        assert_eq!(
            storage.shortfall_to_the_floor(&volume),
            60_000_000_000 - volume.available
        );
    }

    #[test]
    fn incident_target_trims_crossed_from_aggressive_to_normal() {
        const BEFORE: u64 = 24_852_602_880;
        const FIRST_TARGET_TRIM: u64 = 21_944_082_432;
        const SECOND_TARGET_TRIM: u64 = 17_979_826_176;
        const AFTER_TARGETS: u64 = 64_776_511_488;
        const SOFT_FREE: u64 = 60_000_000_000;
        const AGGRESSIVE_FREE: u64 = 30_000_000_000;
        const REJECT_FREE: u64 = 15_000_000_000;

        assert_eq!(
            BEFORE + FIRST_TARGET_TRIM + SECOND_TARGET_TRIM,
            AFTER_TARGETS
        );
        assert_eq!(
            pressure_for(BEFORE, SOFT_FREE, AGGRESSIVE_FREE, REJECT_FREE),
            Pressure::Aggressive
        );
        assert_eq!(
            pressure_for(AFTER_TARGETS, SOFT_FREE, AGGRESSIVE_FREE, REJECT_FREE),
            Pressure::Normal
        );
    }

    #[test]
    fn a_volume_smaller_than_the_quota_still_reaches_reject() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        // The volume this replaces a proportional rule for: 279 GB total with
        // 170 used never came within a hundred of a 285 reject threshold, so
        // cleanup stayed `Normal`, while jobs were
        // already being refused for free space. Judged by what is left, a
        // volume half the quota's size reaches every step.
        let half = |available| Volume {
            available,
            path: PathBuf::from("/elsewhere"),
            total: 150,
        };

        assert_eq!(storage.pressure_of(&half(61)), Pressure::Normal);
        assert_eq!(storage.pressure_of(&half(60)), Pressure::Soft);
        assert_eq!(storage.pressure_of(&half(30)), Pressure::Aggressive);
        assert_eq!(storage.pressure_of(&half(15)), Pressure::Reject);
    }

    #[cfg(unix)]
    #[test]
    fn reject_cleanup_preserves_shared_runtime() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        let bin = cfg.host.brew_root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let runtime = directory.path().join("shared-runtime");
        fs::write(&runtime, b"cache service and CI images").unwrap();
        for tool in ["colima", "limactl"] {
            install_script(
                &bin.join(tool),
                "#!/bin/sh\ncase \" $* \" in *\" delete \"*) rm -- \"$RUNTIME_MARKER\";; esac\n",
            );
        }
        let process = Process::new(
            directory.path(),
            BTreeMap::from([(
                OsString::from("RUNTIME_MARKER"),
                runtime.as_os_str().to_owned(),
            )]),
        );
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([0; 8]);

        let result = storage.cleanup();

        assert_eq!(
            fs::read(&runtime).unwrap(),
            b"cache service and CI images",
            "disk pressure must not destroy the shared runtime"
        );
        assert!(result.is_err(), "unresolved disk pressure must be reported");
    }

    #[test]
    fn mac_health_reports_host_pressure_as_unavailable_explicitly() {
        let value = serde_json::to_value(Health {
            free_bytes: 1,
            pressure: Pressure::Normal,
            volumes: Vec::new(),
            footprints: Vec::new(),
            agents: BTreeMap::new(),
            host_pressure: "unavailable",
            timestamp: 0,
        })
        .expect("serialize mac health");
        assert_eq!(value["host_pressure"], "unavailable");
    }

    #[test]
    fn legacy_macos_runner_is_not_health_owned() {
        let host = fixture().host;

        assert!(
            !agent_states_from(consts::CRASH_LOOP_LISTING, &host.always_on_agents)
                .contains_key("macos-runner")
        );
    }

    #[test]
    fn the_agents_still_holding_a_process_read_as_running() {
        let host = fixture().host;

        let states = agent_states_from(consts::CRASH_LOOP_LISTING, &host.always_on_agents);

        assert_eq!(states.get("gitlab-runner"), Some(&"running"));
        assert!(!states.contains_key("colima"));
    }

    /// An unloaded agent cannot take work, just like a crashing one. It reports
    /// differently so operators know what to fix.
    #[test]
    fn an_agent_missing_from_the_listing_reads_as_not_loaded() {
        let host = fixture().host;
        let states = agent_states_from("", &host.always_on_agents);
        assert_eq!(
            states,
            BTreeMap::from([
                ("gitlab-runner", "not-loaded"),
                ("gitlab-runner-control", "not-loaded"),
                ("gitlab-runner-device", "not-loaded"),
                ("gitlab-runner-measured", "not-loaded"),
            ])
        );
    }

    #[test]
    fn a_full_volume_is_not_hidden_by_a_roomy_one() {
        assert!(Pressure::Reject > Pressure::Normal);
        assert!(Pressure::Aggressive > Pressure::Soft);
    }

    #[test]
    fn a_distinct_checkout_volume_is_monitored() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        let volumes = storage.volumes().unwrap();

        assert!(volumes.iter().any(|volume| volume.path == host_root));
        assert!(
            volumes
                .iter()
                .any(|volume| volume.path == build_root.canonicalize().unwrap())
        );
    }

    #[test]
    fn a_namespace_nothing_writes_to_is_pruned_and_the_live_ones_are_not() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        for name in [
            "trusted",
            "review",
            "gitlab-runner",
            "reapi",
            "reapi-sccache",
        ] {
            fs::create_dir_all(cache.join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_retired_caches(Duration::ZERO).unwrap();

        for name in ["trusted", "review", "gitlab-runner"] {
            assert!(cache.join(name).is_dir(), "{name} is still written to");
        }
        for name in ["reapi", "reapi-sccache"] {
            assert!(!cache.join(name).exists(), "{name} is retired");
        }
    }

    /// A branch-deployed host serves `production/main` until merge. Main keeps
    /// its builds and cache locks in separate namespaces; deleting them forces
    /// cold builds.
    #[test]
    fn a_namespace_the_previous_layout_keeps_survives_whatever_the_profile_lists() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        let namespaces = previous_layout().mac.cache_namespaces;
        for name in &namespaces {
            fs::create_dir_all(cache.join(name)).unwrap();
        }
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_retired_caches(Duration::ZERO).unwrap();

        for name in &namespaces {
            assert!(cache.join(name).is_dir(), "main still writes to {name}");
        }
    }

    /// The container's Cargo home sits on the cache share. Taking it whole as
    /// a retired namespace sends every Linux job back to the registry.
    #[test]
    fn zero_age_prune_preserves_the_containers_cargo_home() {
        let directory = tempfile::tempdir().unwrap();
        let registry = directory
            .path()
            .join("cache")
            .join(consts::CARGO_HOME_DIR)
            .join("registry");
        fs::create_dir_all(&registry).unwrap();
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_retired_caches(Duration::ZERO).unwrap();

        assert!(registry.is_dir());
    }

    #[test]
    fn a_retired_namespace_survives_until_it_has_gone_quiet() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        fs::create_dir_all(cache.join("reapi")).unwrap();
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_retired_caches(HostStorage::DAY).unwrap();

        assert!(cache.join("reapi").is_dir());
    }

    #[test]
    fn cleanup_never_leaves_the_ci_root() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        for name in &cfg.host.removable_roots {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let safe = directory.path().join("workspaces/tmp/old");
        fs::create_dir_all(&safe).unwrap();
        storage.remove_path(&safe).unwrap();
        assert!(!safe.exists());

        let outside = directory.path().parent().unwrap().join("outside");
        assert!(storage.remove_path(&outside).is_err());
    }

    #[test]
    fn cleanup_allows_only_workspace_descendants_on_the_checkout_root() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        let workspace = build_root.join("workspaces/gitlab/old");
        fs::create_dir_all(&workspace).unwrap();
        storage.remove_path(&workspace).unwrap();
        assert!(!workspace.exists());

        assert!(storage.remove_path(&build_root).is_err());
        let cache = build_root.join("cache/old");
        fs::create_dir_all(&cache).unwrap();
        assert!(storage.remove_path(&cache).is_err());
    }

    /// One entry in a scratch namespace, aged as a job that died before its
    /// temporaries dropped leaves it.
    fn scratch_entry(root: &Path, namespace: &str, age: Duration) -> PathBuf {
        let entry = root.join("scratch").join(namespace).join(".tmpJ8kQ2v");
        fs::create_dir_all(entry.join("fixture")).unwrap();
        fs::File::open(&entry)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
        entry
    }

    /// On 2026-08-22, 68k directories (3.5 `GiB`) sat under lane `TMPDIR`
    /// roots. Every namespace is checked so none leaks. Driven through
    /// `cleanup` to prove the step is wired up.
    #[test]
    fn scratch_no_job_is_using_is_pruned() {
        let directory = tempfile::tempdir().unwrap();
        let stale = CacheTrust::ALL
            .map(|trust| scratch_entry(directory.path(), trust.as_str(), 4 * HostStorage::DAY));
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        for entry in &stale {
            assert!(!entry.exists(), "{} outlived the sweep", entry.display());
        }
    }

    /// A running job owns its scratch and is writing into it, so the sweep must
    /// not reach anything a lane could still be using. The day it waits is more
    /// than ten times the longest lane.
    #[test]
    fn scratch_a_running_job_owns_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let live = scratch_entry(directory.path(), "trusted", Duration::from_secs(60));
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(live.is_dir());
    }

    /// The namespace directories are what `CiEnvironment::prepare` hands out as
    /// `TMPDIR`, and the root above them is shared by every job on the machine.
    /// Only their contents are ever a candidate.
    #[test]
    fn a_scratch_namespace_is_never_removable() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let root = directory.path().join("scratch");
        fs::create_dir_all(root.join("trusted")).unwrap();

        assert!(storage.remove_path(&root.join("trusted")).is_err());
        assert!(storage.remove_path(&root).is_err());
    }

    #[test]
    fn scratch_kache_prunes_only_stale_idle_job_directories() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        let process = Process::recording(directory.path(), Recording::default());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let namespace = storage.scratch_root.join("kache");
        let stale = namespace.join("stale");
        let leased = namespace.join("leased");
        let open = namespace.join("open");
        let fresh = namespace.join("fresh");
        let retained = namespace.join("retained");
        for path in [&stale, &leased, &open, &fresh, &retained] {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join("config.toml"), b"job config").unwrap();
        }
        let _lease = kithara_devtools::lease::hold(&leased).unwrap();
        for path in [&stale, &leased, &open, &retained] {
            age_tree(path, SystemTime::now() - 2 * HostStorage::DAY);
        }
        fs::write(retained.join(consts::IOS_BUILD_RETENTION_MARKER), b"").unwrap();

        storage
            .prune_scratch_kache_with(HostStorage::DAY, &|path, _| {
                path.file_name().is_none_or(|name| name != "open")
            })
            .unwrap();

        assert!(!stale.exists());
        for path in [&leased, &open, &fresh, &retained] {
            assert!(path.is_dir(), "{} must be kept", path.display());
        }
        assert!(storage.remove_path(&namespace).is_err());
    }

    #[test]
    fn cleanup_leaves_gitlab_workspaces_to_the_runner() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        let runner = build_root.join("workspaces/gitlab/runner");
        let checkout = runner.join("0/disrupt/kithara");
        fs::create_dir_all(checkout.join("xtask")).unwrap();
        fs::write(checkout.join("justfile"), "").unwrap();
        fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(
            checkout.join("xtask/Cargo.toml"),
            "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        fs::File::open(&runner)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - 2 * HostStorage::DAY))
            .unwrap();
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(checkout.join("justfile").is_file());
        assert!(checkout.join("xtask/Cargo.toml").is_file());
    }

    #[cfg(unix)]
    fn write_lsof_stub(directory: &Path, name: &str, exit_code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = directory.join(name);
        fs::write(&script, format!("#!/bin/sh\nexit {exit_code}\n")).unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        script
    }

    #[cfg(unix)]
    fn age_tree(root: &Path, modified: SystemTime) {
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path.clone());
                }
                fs::File::open(&path)
                    .unwrap()
                    .set_times(FileTimes::new().set_modified(modified))
                    .unwrap();
            }
            fs::File::open(&dir)
                .unwrap()
                .set_times(FileTimes::new().set_modified(modified))
                .unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_prunes_stale_pipeline_checkouts_when_api_cleanup_is_unset() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        cfg.host.pipeline_checkout_cleanup = None;

        let stale_pipeline = build_root.join("workspaces/gitlab/disrupt/kithara/2382115");
        let fresh_pipeline = build_root.join("workspaces/gitlab/disrupt/kithara/2382590");
        let runner_slot = build_root.join("workspaces/gitlab/runner/0/disrupt/kithara");
        fs::create_dir_all(stale_pipeline.join("apple-ios-test/1")).unwrap();
        fs::create_dir_all(fresh_pipeline.join("apple-ios-test/2")).unwrap();
        fs::create_dir_all(&runner_slot).unwrap();
        let two_days_ago = SystemTime::now() - 2 * HostStorage::DAY;
        age_tree(&stale_pipeline, two_days_ago);
        fs::File::open(build_root.join("workspaces/gitlab/runner/0"))
            .unwrap()
            .set_times(FileTimes::new().set_modified(two_days_ago))
            .unwrap();

        let idle_lsof = write_lsof_stub(directory.path(), "lsof-idle", 1);
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage
            .prune_stale_pipeline_checkouts_with(HostStorage::DAY, &|path, deadline| {
                checkouts::tree_is_idle_with(&process, &idle_lsof, path, deadline)
            })
            .unwrap();

        assert!(!stale_pipeline.exists());
        assert!(fresh_pipeline.exists());
        assert!(runner_slot.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_retains_pipeline_checkout_when_lsof_fails() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        cfg.host.pipeline_checkout_cleanup = None;

        let stale_pipeline = build_root.join("workspaces/gitlab/disrupt/kithara/2382115");
        fs::create_dir_all(stale_pipeline.join("apple-ios-test/1")).unwrap();
        age_tree(&stale_pipeline, SystemTime::now() - 2 * HostStorage::DAY);

        let failing_lsof = write_lsof_stub(directory.path(), "lsof-fail", 2);
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage
            .prune_stale_pipeline_checkouts_with(HostStorage::DAY, &|path, deadline| {
                checkouts::tree_is_idle_with(&process, &failing_lsof, path, deadline)
            })
            .unwrap();

        assert!(stale_pipeline.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_retains_pipeline_checkout_with_pending_handoff() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        cfg.host.pipeline_checkout_cleanup = None;

        let pipeline = build_root.join("workspaces/gitlab/disrupt/kithara/2382115");
        let job_dir = pipeline.join("apple-ios-test/1");
        fs::create_dir_all(&job_dir).unwrap();
        let marker = job_dir.join(consts::IOS_BUILD_RETENTION_MARKER);
        fs::write(&marker, "").unwrap();
        let two_days_ago = SystemTime::now() - 2 * HostStorage::DAY;
        age_tree(&pipeline, two_days_ago);
        let one_hour_ago = SystemTime::now() - Duration::from_secs(60 * 60);
        fs::File::open(&marker)
            .unwrap()
            .set_times(FileTimes::new().set_modified(one_hour_ago))
            .unwrap();

        let idle_lsof = write_lsof_stub(directory.path(), "lsof-idle", 1);
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage
            .prune_stale_pipeline_checkouts_with(Duration::from_secs(30 * 60), &|path, deadline| {
                checkouts::tree_is_idle_with(&process, &idle_lsof, path, deadline)
            })
            .unwrap();

        assert!(pipeline.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_retains_pipeline_checkout_published_during_second_lsof_probe() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        cfg.host.pipeline_checkout_cleanup = None;

        let pipeline = build_root.join("workspaces/gitlab/disrupt/kithara/2382115");
        let job_dir = pipeline.join("apple-ios-test/1");
        fs::create_dir_all(&job_dir).unwrap();
        age_tree(&pipeline, SystemTime::now() - 2 * HostStorage::DAY);

        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let probes = std::cell::Cell::new(0_usize);

        storage
            .prune_stale_pipeline_checkouts_with(HostStorage::DAY, &|path, _| {
                let count = probes.get() + 1;
                probes.set(count);
                if count == 2 {
                    fs::write(
                        path.join("apple-ios-test/1")
                            .join(consts::IOS_BUILD_RETENTION_MARKER),
                        "",
                    )
                    .unwrap();
                }
                true
            })
            .unwrap();

        assert_eq!(probes.get(), 2);
        assert!(pipeline.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_rejects_symlinked_workspaces_ancestor() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        let outside = directory.path().join("outside");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let external_pipeline = outside.join("gitlab/disrupt/kithara/2382115");
        fs::create_dir_all(external_pipeline.join("apple-ios-test/1")).unwrap();
        age_tree(&external_pipeline, SystemTime::now() - 2 * HostStorage::DAY);
        symlink(&outside, build_root.join("workspaces")).unwrap();

        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root);
        cfg.host.pipeline_checkout_cleanup = None;

        let idle_lsof = write_lsof_stub(directory.path(), "lsof-idle", 1);
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        let err = storage
            .prune_stale_pipeline_checkouts_with(HostStorage::DAY, &|path, deadline| {
                checkouts::tree_is_idle_with(&process, &idle_lsof, path, deadline)
            })
            .expect_err("symlinked workspaces ancestor must be rejected");
        assert!(err.to_string().contains("symlink"), "{err:#}");
        assert!(external_pipeline.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_retains_pipeline_checkout_published_during_lsof_probe() {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("builds");
        fs::create_dir_all(&host_root).unwrap();
        fs::create_dir_all(&build_root).unwrap();
        let mut cfg = config(&host_root);
        cfg.host.build_root = Some(build_root.clone());
        cfg.host.pipeline_checkout_cleanup = None;

        let pipeline = build_root.join("workspaces/gitlab/disrupt/kithara/2382115");
        let job_dir = pipeline.join("apple-ios-test/1");
        fs::create_dir_all(&job_dir).unwrap();
        age_tree(&pipeline, SystemTime::now() - 2 * HostStorage::DAY);

        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage
            .prune_stale_pipeline_checkouts_with(HostStorage::DAY, &|path, _| {
                let leases = path.join(".kithara-ci-leases");
                fs::create_dir_all(&leases).unwrap();
                fs::write(leases.join("producer"), "").unwrap();
                true
            })
            .unwrap();

        assert!(pipeline.exists());
    }

    #[test]
    fn cleanup_prunes_stale_scratch_files_and_dirs() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        let quarantine_scratch = storage.scratch_root.join("quarantine");
        fs::create_dir_all(&quarantine_scratch).unwrap();

        let stale_file = quarantine_scratch.join("stale.lock");
        let fresh_file = quarantine_scratch.join("fresh.lock");
        let stale_dir = quarantine_scratch.join("stale-dir");
        fs::write(&stale_file, "").unwrap();
        fs::write(&fresh_file, "").unwrap();
        fs::create_dir_all(&stale_dir).unwrap();
        let two_days_ago = SystemTime::now() - 2 * HostStorage::DAY;
        fs::File::open(&stale_file)
            .unwrap()
            .set_times(FileTimes::new().set_modified(two_days_ago))
            .unwrap();
        fs::File::open(&stale_dir)
            .unwrap()
            .set_times(FileTimes::new().set_modified(two_days_ago))
            .unwrap();

        storage.set_available_sequence([
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(!stale_file.exists());
        assert!(!stale_dir.exists());
        assert!(fresh_file.exists());
    }

    #[test]
    fn active_marker_pins_a_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = config(directory.path());
        for name in &cfg.host.removable_roots {
            fs::create_dir_all(directory.path().join(name)).unwrap();
        }
        let process = Process::new(directory.path(), BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let workspace = directory.path().join("workspaces/tmp/current");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".kithara-ci-active"), b"").unwrap();
        assert!(storage.active(&workspace));
    }

    #[test]
    fn aggressive_cleanup_keeps_any_fresh_job_lease_and_removes_stale_peers() {
        let directory = tempfile::tempdir().unwrap();
        let namespace = directory.path().join("cache/review/macos-aarch64");
        let leases = namespace.join(".kithara-ci-leases");
        fs::create_dir_all(&leases).unwrap();
        let fresh = leases.join("job-29");
        let stale = leases.join("job-28");
        fs::write(&fresh, b"").unwrap();
        fs::write(&stale, b"").unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        let lease = Duration::from_secs(cfg.host.active_lease_hours * 60 * 60);
        let stale_time = SystemTime::now() - lease - Duration::from_secs(1);
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_times(FileTimes::new().set_modified(stale_time))
            .unwrap();
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(namespace.is_dir());
        assert!(fresh.is_file());
        assert!(!stale.exists());
    }

    #[test]
    fn target_budget_relieving_pressure_preserves_the_review_compiler_cache() {
        let directory = tempfile::tempdir().unwrap();
        let review = directory.path().join("cache/review/macos-aarch64");
        fs::create_dir_all(review.join("sccache")).unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(review.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_rotation_error_preserves_log_history_and_still_reclaims_idle_builds() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.build_root = Some(directory.path().join("builds"));
        cfg.host.log_limit_bytes = 0;
        let build = a_build_beside_a_checkout(cfg.host.build_root());
        let logs = directory.path().join("logs");
        fs::create_dir_all(logs.join("bridge.log")).unwrap();
        fs::write(logs.join("bridge.log/current"), b"current log").unwrap();
        fs::write(logs.join("bridge.log.1"), b"previous log").unwrap();
        let process = Process::recording(directory.path(), Recording::default());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_NORMAL,
        ]);

        let error = storage.cleanup().unwrap_err();

        assert!(!build.join("debug").exists());
        assert_eq!(
            fs::read(logs.join("bridge.log.1")).unwrap(),
            b"previous log"
        );
        assert!(error.to_string().contains("opening log for rotation"));
    }

    #[cfg(unix)]
    #[test]
    fn a_rotation_error_on_one_log_still_rotates_other_logs() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.log_limit_bytes = 0;
        let logs = directory.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let first_log = logs.join("a-first.log");
        let broken_log = logs.join("b-broken.log");
        let last_log = logs.join("c-last.log");
        fs::write(&first_log, b"first ci log").unwrap();
        fs::create_dir_all(&broken_log).unwrap();
        fs::write(broken_log.join("current"), b"current log").unwrap();
        fs::write(&last_log, b"last ci log").unwrap();
        let process = Process::recording(directory.path(), Recording::default());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([consts::FREE_NORMAL, consts::FREE_NORMAL]);

        let error = storage.cleanup().unwrap_err();

        assert!(error.to_string().contains("opening log for rotation"));
        for (path, expected) in [
            (first_log, b"first ci log".as_slice()),
            (last_log, b"last ci log".as_slice()),
        ] {
            assert_eq!(fs::read(&path).unwrap(), b"");
            assert_eq!(fs::read(format!("{}.1", path.display())).unwrap(), expected);
        }
    }

    /// Two checkouts at 88 GB and 95 GB stayed under a 100 GB ceiling. Hourly
    /// passes freed nothing while the shared volume fell below its floor and
    /// jobs failed.
    ///
    /// A ceiling checks one cache; the volume checks free room. Jobs wait only
    /// on the second.
    #[cfg(unix)]
    #[test]
    fn a_volume_under_the_floor_reclaims_past_the_build_cache_ceiling() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        cfg.host.build_root = Some(directory.path().join("builds"));
        let build = a_build_beside_a_checkout(cfg.host.build_root());
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(
            !build.join("debug").exists(),
            "the pass stopped at the build cache ceiling the caches were already under"
        );
    }

    /// A host deployed from a branch serves `production/main` until the branch
    /// merges, and main builds in lane slots and xtask bootstraps under the
    /// cache root. Out of the budget's sight, they grow without bound. When
    /// weighed, idle ones are reclaimed; slots locked by main stay protected.
    #[test]
    fn a_volume_under_the_floor_reclaims_the_builds_the_previous_layout_keeps() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        // A floor past both idle builds, so the pass has to reach each of them.
        cfg.host.quota_bytes = 1 << 30;
        cfg.host.reject_bytes = cfg.host.quota_bytes - 15;
        cfg.host.aggressive_cleanup_bytes = cfg.host.quota_bytes - 30;
        cfg.host.soft_cleanup_bytes = 0;
        let cache = directory.path().join("cache");
        let slots = cache.join(consts::PREVIOUS_TARGET_SLOTS);
        let idle = slots.join("macos-aarch64-lane-lint-0");
        let taken = slots.join("macos-aarch64-lane-lint-1");
        let bootstrap = cache
            .join(consts::PREVIOUS_BOOTSTRAP)
            .join("review/target-macos-aarch64-0");
        for build in [idle.join("cargo"), taken.join("cargo"), bootstrap.clone()] {
            fs::create_dir_all(build.join("debug")).unwrap();
            fs::write(build.join("debug/artifact.bin"), vec![0_u8; 200]).unwrap();
        }
        let lock = fs::File::create(slots.join("macos-aarch64-lane-lint-1.lock")).unwrap();
        let _claim = FileLock::try_exclusive(lock).unwrap();
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(!idle.join("cargo/debug").exists(), "an idle slot is kept");
        assert!(
            !bootstrap.join("debug").exists(),
            "an idle bootstrap is kept"
        );
        assert!(
            taken.join("cargo/debug/artifact.bin").is_file(),
            "the pass evicted a slot main has taken"
        );
    }

    #[test]
    fn soft_pressure_reclaims_idle_builds_but_keeps_live_and_retained_handoffs() {
        for (with_idle, remaining) in [(false, 35), (true, 35), (true, 61)] {
            let directory = tempfile::tempdir().unwrap();
            let cfg = config(directory.path());
            let slots = directory
                .path()
                .join("cache")
                .join(consts::PREVIOUS_TARGET_SLOTS);
            let idle = slots.join("idle-a");
            let warm = slots.join("idle-b");
            let active = slots.join("active");
            let retained = slots.join("retained");
            let mut builds = vec![&active, &retained];
            if with_idle {
                builds.extend([&idle, &warm]);
            }
            for build in builds {
                fs::create_dir_all(build.join("debug")).unwrap();
                fs::write(build.join("debug/artifact"), vec![0_u8; 8192]).unwrap();
            }
            let _active = kithara_devtools::lease::hold(&active).unwrap();
            build_cache::retain_ios_build(&retained).unwrap();
            let derived = build_cache::apple_derived_data_beside(&retained).unwrap();
            fs::create_dir_all(&derived).unwrap();
            fs::write(derived.join("suite.xctestrun"), b"retained Swift tests").unwrap();
            let process = Process::recording(directory.path(), Recording::default());
            let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
            storage.set_available_sequence([35, 35, 35, remaining]);

            storage.cleanup().unwrap();

            assert!(!idle.join("debug/artifact").exists());
            if with_idle {
                assert!(
                    warm.join("debug/artifact").is_file(),
                    "protected bytes must not be added to the 25-byte shortfall"
                );
            }
            assert!(active.join("debug/artifact").is_file());
            assert!(retained.join("debug/artifact").is_file());
            assert!(derived.join("suite.xctestrun").is_file());
        }
    }

    /// Warm builds are the last rung: a pass whose cheaper steps lift the volume
    /// out of `Aggressive` evicts none of them.
    ///
    /// Spent first, they disappeared on every `Aggressive` pass and forced cold
    /// builds. Reclaiming stale trees, Docker cache, and guest blocks first
    /// covers the shortfall alone.
    #[cfg(unix)]
    #[test]
    fn an_aggressive_pass_the_cheaper_steps_relieve_keeps_every_build() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        let build = a_build_beside_a_checkout(cfg.host.build_root());
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(
            build.join("debug/artifact.bin").is_file(),
            "the pass evicted a warm build before the steps that relieved the volume"
        );
    }

    /// The hourly pass this host ran: in at `Aggressive`, every step ran, out
    /// at `Aggressive`, logged as completed. Reported as success, it hid a
    /// machine that was already refusing jobs.
    #[test]
    fn a_pass_that_leaves_the_pressure_where_it_found_it_is_a_failure() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
        ]);

        assert!(storage.cleanup().is_err());
    }

    /// A pass that cannot reach the threshold names the tree holding the space.
    ///
    /// Reporting only that owned steps reached their floor hid this bug. It
    /// ruled out caches without naming unowned trees holding space.
    #[cfg(unix)]
    #[test]
    fn a_pass_that_cannot_reach_the_threshold_names_what_holds_the_space() {
        let directory = tempfile::tempdir().unwrap();
        let heavy = directory.path().join("vm/tart/vms");
        fs::create_dir_all(&heavy).unwrap();
        fs::write(heavy.join("disk.img"), vec![0_u8; 400_000]).unwrap();
        let light = directory.path().join("logs/bridge");
        fs::create_dir_all(&light).unwrap();
        fs::write(light.join("bridge.log"), b"quiet").unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
        ]);

        let error = storage.cleanup().unwrap_err().to_string();

        let heavy = error
            .find("vm/tart=")
            .unwrap_or_else(|| panic!("the failure must name the tree holding the space: {error}"));
        assert!(
            error.find("logs/bridge=").is_none_or(|light| heavy < light),
            "the tree holding the space must come first: {error}"
        );
        assert!(
            !error.contains("not build caches"),
            "the old message ruled the caches out and named nothing: {error}"
        );
    }

    /// The holders are one `du` over the CI roots, in the allocated bytes the
    /// volume pays. A first-level tree stands for itself only with nothing
    /// measured below it, and a walk that hit a vanished file still answers.
    #[cfg(unix)]
    #[test]
    fn the_holders_come_from_one_du_over_the_ci_roots() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let bin = root.join("bin");
        let asked = root.join("du-asked");
        let listing = format!(
            "1\t{r}/logs/bridge\n4\t{r}/logs\n500\t{r}/home/kithara-ci\n502\t{r}/home\n7\t{r}/vm\n\
             513\t{r}\n",
            r = root.display()
        );
        install_scripted_double(
            &bin,
            "du",
            &format!(
                "printf '%s\\n' \"$@\" > '{asked}'\nprintf '%s' '{listing}'\n\
                 echo 'du: gone: No such file or directory' >&2\nexit 1\n",
                asked = asked.display()
            ),
        );
        let mut cfg = config(root);
        cfg.host.brew_root = root.join("brew");
        let mut search = OsString::from(&bin);
        search.push(":");
        search.push(std::env::var_os("PATH").unwrap_or_default());
        let process = Process::new(root, BTreeMap::from([(OsString::from("PATH"), search)]));
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([consts::FREE_AGGRESSIVE; 4]);

        let error = storage.cleanup().unwrap_err().to_string();

        let named = |tree: &str, kib: u64| format!("{}={}", root.join(tree).display(), kib * 1024);
        let holders = [
            named("home/kithara-ci", 500),
            named("vm", 7),
            named("logs/bridge", 1),
        ];
        let at: Vec<usize> = holders
            .iter()
            .map(|holder| {
                error
                    .find(holder.as_str())
                    .unwrap_or_else(|| panic!("{holder} is missing from: {error}"))
            })
            .collect();
        assert!(at.is_sorted(), "holders must come largest first: {error}");
        for summed in [named("home", 502), named("logs", 4)] {
            assert!(
                !error.contains(&summed),
                "{summed} sums trees already named: {error}"
            );
        }
        assert_eq!(
            fs::read_to_string(&asked).unwrap(),
            format!("-k\n-d\n2\n{}\n", root.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_blocked_holder_diagnostic_is_reaped_and_allows_the_next_cleanup() {
        use nix::{
            errno::Errno,
            sys::wait::{WaitPidFlag, waitpid},
            unistd::Pid,
        };

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let bin = root.join("bin");
        let pid_file = root.join("du.pid");
        install_scripted_double(
            &bin,
            "du",
            &format!(
                "if [ ! -f '{pid}' ]; then\n  echo $$ > '{pid}'\n  exec sleep 30\nfi\n\
                 printf '1\\t{root}/logs/bridge\\n'\n",
                pid = pid_file.display(),
                root = root.display(),
            ),
        );
        let mut cfg = config(root);
        cfg.host.brew_root = root.join("brew");
        let mut search = OsString::from(&bin);
        search.push(":");
        search.push(std::env::var_os("PATH").unwrap_or_default());
        let process = Process::new(root, BTreeMap::from([(OsString::from("PATH"), search)]));
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([consts::FREE_AGGRESSIVE; 4]);

        let started = Instant::now();
        let error = storage.cleanup().unwrap_err().to_string();
        assert!(started.elapsed() < consts::CONTROL_TIMEOUT + Duration::from_secs(5));
        assert!(
            error.contains("trees this pass could not measure"),
            "{error}"
        );
        let pid = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        assert_eq!(
            waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)),
            Err(Errno::ECHILD)
        );

        storage.set_available_sequence([consts::FREE_AGGRESSIVE; 4]);
        let error = storage.cleanup().unwrap_err().to_string();
        assert!(
            error.contains(&format!("{}=1024", root.join("logs/bridge").display())),
            "{error}"
        );
    }

    #[test]
    fn review_compiler_cache_is_pruned_when_pressure_stays_aggressive() {
        let directory = tempfile::tempdir().unwrap();
        let review = directory.path().join("cache/review/macos-aarch64");
        fs::create_dir_all(review.join("sccache")).unwrap();
        let mut cfg = config(directory.path());
        cfg.host.brew_root = directory.path().join("brew");
        let process = Process::new(directory.path(), BTreeMap::new());
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_AGGRESSIVE,
            consts::FREE_AGGRESSIVE,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert!(!review.exists());
    }

    /// A `tart` that records what it was asked for.
    fn fake_tart(cfg: &mut CiConfig, root: &Path) -> PathBuf {
        cfg.host.brew_root = root.join("brew");
        install_double(&cfg.host.brew_root.join("bin"), "tart");
        root.join("asked")
    }

    /// The environment a `tart` double answers a listing from.
    fn tart_vars(asked: &Path, running: bool) -> BTreeMap<OsString, OsString> {
        BTreeMap::from([
            (
                OsString::from("KITHARA_TEST_TRACE"),
                asked.to_path_buf().into_os_string(),
            ),
            (
                OsString::from("KITHARA_TEST_STDOUT"),
                OsString::from(format!(
                    "[{{\"Name\":\"kithara-ci-job\",\"Running\":{running},\"State\":\"stopped\"}},\
                     {{\"Name\":\"kithara-macos-base\",\"Running\":false,\"State\":\"stopped\"}}]"
                )),
            ),
        ])
    }

    /// What `tart` was asked for other than the listing every run begins with.
    ///
    /// The listing is how the code under test decides, so its presence in the
    /// trace carries no verdict; what follows it does.
    fn asked_beyond_listing(asked: &Path) -> Vec<String> {
        fs::read_to_string(asked)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.starts_with("list"))
            .map(str::to_owned)
            .collect()
    }

    /// Lay out `<TART_HOME>/vms` with a base bundle and, optionally, a clone
    /// whose parts were last written `since` ago.
    fn tart_vms(cfg: &mut CiConfig, root: &Path, clone_age: Option<Duration>) {
        let vms = root.join("vm/tart/vms");
        let base_bundle = vms.join("kithara-macos-base");
        cfg.host.macos_guest = Some(crate::ci::config::MacosGuest {
            shared_root: PathBuf::from("/Volumes/My Shared Files"),
            user: "admin".to_owned(),
            vm_bundle: base_bundle.clone(),
            xcode_developer_dir: PathBuf::from("/Volumes/kithara/Xcode.app/Contents/Developer"),
        });
        fs::create_dir_all(&base_bundle).unwrap();
        fs::write(base_bundle.join("disk.img"), b"base").unwrap();
        let Some(age) = clone_age else {
            return;
        };
        let clone = vms.join("kithara-ci-job");
        fs::create_dir_all(&clone).unwrap();
        let part = clone.join("disk.img");
        fs::write(&part, b"clone").unwrap();
        fs::File::options()
            .write(true)
            .open(&part)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
    }

    /// Reproduces the 2026-08-22 orphaned clone left under `Normal` pressure.
    /// Deletion frees copy-on-write divergence, not apparent bundle size.
    /// Driven through `cleanup` to confirm the step is wired up.
    #[test]
    fn an_abandoned_job_vm_is_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        let asked = fake_tart(&mut cfg, directory.path());
        tart_vms(&mut cfg, directory.path(), Some(10 * HostStorage::DAY));
        let process = Process::new(directory.path(), tart_vars(&asked, false));
        let mut storage = HostStorage::for_test(&cfg, &process).unwrap();
        storage.set_available_sequence([
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
            consts::FREE_NORMAL,
        ]);

        storage.cleanup().unwrap();

        assert_eq!(
            asked_beyond_listing(&asked),
            ["delete kithara-ci-job"],
            "an abandoned clone must be handed back to tart"
        );
    }

    /// Rebuilding the base bundle needs a person and an IPSW. It is excluded by
    /// name; without a clone present, cleanup calls `tart` for nothing.
    #[test]
    fn the_base_bundle_is_never_a_delete_candidate() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        let asked = fake_tart(&mut cfg, directory.path());
        tart_vms(&mut cfg, directory.path(), None);
        let process = Process::new(directory.path(), tart_vars(&asked, false));
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_abandoned_job_vms(HostStorage::DAY);

        assert!(
            !asked.exists(),
            "the base bundle must never be offered for deletion"
        );
        assert!(
            cfg.host
                .macos_guest
                .as_ref()
                .expect("guest configured")
                .vm_bundle
                .is_dir()
        );
    }

    /// A native-only profile carries no `[macos_guest]` section, so cleanup
    /// must not run `tart` or delete unrelated VM bundles on disk.
    #[test]
    fn native_only_profile_leaves_foreign_vm_bundles_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        cfg.host.macos_guest = None;
        let asked = fake_tart(&mut cfg, directory.path());
        let foreign = directory.path().join("vm/tart/vms/kithara-ci-job");
        fs::create_dir_all(&foreign).unwrap();
        let part = foreign.join("disk.img");
        fs::write(&part, b"foreign").unwrap();
        fs::File::options()
            .write(true)
            .open(&part)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - 10 * HostStorage::DAY))
            .unwrap();
        let process = Process::new(directory.path(), tart_vars(&asked, false));
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_abandoned_job_vms(HostStorage::DAY);

        assert!(
            !asked.exists(),
            "native-only cleanup must not invoke tart when [macos_guest] is absent"
        );
        assert!(foreign.is_dir(), "unrelated VM bundles must stay intact");
    }

    /// A waiting guest writes nothing to its bundle, so an idle runner looks as
    /// stale as a dead one. Liveness separates them.
    #[test]
    fn a_job_vm_a_runner_serves_from_survives() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        let asked = fake_tart(&mut cfg, directory.path());
        tart_vms(&mut cfg, directory.path(), Some(10 * HostStorage::DAY));
        let process = Process::new(directory.path(), tart_vars(&asked, true));
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_abandoned_job_vms(HostStorage::DAY);

        assert!(
            asked_beyond_listing(&asked).is_empty(),
            "a running guest must not be taken from the runner serving jobs on it"
        );
    }

    /// The runner loop leaves the clone stopped for up to 200 s during boot.
    /// That exceeds the five-minute cleanup interval; deleting it breaks boot
    /// and stops the runner.
    #[test]
    fn a_freshly_cloned_job_vm_survives() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = config(directory.path());
        let asked = fake_tart(&mut cfg, directory.path());
        tart_vms(&mut cfg, directory.path(), Some(Duration::ZERO));
        let process = Process::new(directory.path(), tart_vars(&asked, false));
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        storage.prune_abandoned_job_vms(HostStorage::DAY);

        assert!(
            !asked.exists(),
            "a clone still booting must survive the interval it boots across"
        );
    }
}
