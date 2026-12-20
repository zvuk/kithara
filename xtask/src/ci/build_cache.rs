use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    process, thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use fs4::TryLockError;
use kithara_devtools::{lease, lock::FileLock};
use tracing::{info, warn};

use super::{
    build_dir::{Claim, claim_beside_alias, path_evicting},
    capacity::Accounting,
    environment::CacheTrust,
};
use crate::consts;

type MountProbe<'a> = dyn Fn(&Path) -> io::Result<Vec<u8>> + 'a;

#[derive(Clone, Debug, Eq, PartialEq)]
struct MountBoundary {
    root: PathBuf,
    identity: Vec<u8>,
}

impl MountBoundary {
    fn capture(root: &Path, probe: &MountProbe<'_>) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        let identity = probe(&root)?;
        Ok(Self { root, identity })
    }

    fn contains(&self, path: &Path, probe: &MountProbe<'_>) -> io::Result<bool> {
        let Some(path_identity) = still_there(probe(path))? else {
            return Ok(false);
        };
        let Some(root_identity) = still_there(probe(&self.root))? else {
            return Ok(false);
        };
        let Some(path) = still_there(fs::canonicalize(path))? else {
            return Ok(false);
        };
        Ok(path.starts_with(&self.root)
            && root_identity == self.identity
            && path_identity == self.identity)
    }

    fn tree(&self, path: &Path, probe: &MountProbe<'_>) -> Result<bool> {
        tree_matches(path, &|entry| self.contains(entry, probe))
    }
}

/// A discovered cache keeps the authorization of its original search root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BuildRoot {
    path: PathBuf,
    boundary: MountBoundary,
}

impl BuildRoot {
    fn child(&self, name: &str, probe: &MountProbe<'_>) -> Result<Option<Self>> {
        let path = self.path.join(name);
        let Some(metadata) = still_there(fs::symlink_metadata(&path))? else {
            return Ok(None);
        };
        if !metadata.file_type().is_dir() || !self.boundary.contains(&path, probe)? {
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            boundary: self.boundary.clone(),
        }))
    }
}

impl AsRef<Path> for BuildRoot {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// Configured paths authorize a root; discoveries retain its captured boundary.
pub(crate) trait ReclaimRoot: AsRef<Path> {
    fn resolve(&self, probe: &MountProbe<'_>) -> Result<Option<BuildRoot>>;
}

impl ReclaimRoot for PathBuf {
    fn resolve(&self, probe: &MountProbe<'_>) -> Result<Option<BuildRoot>> {
        if still_there(fs::symlink_metadata(self))?.is_none() {
            return Ok(None);
        }
        Ok(Some(BuildRoot {
            path: self.clone(),
            boundary: MountBoundary::capture(self, probe)?,
        }))
    }
}

impl ReclaimRoot for BuildRoot {
    fn resolve(&self, _probe: &MountProbe<'_>) -> Result<Option<BuildRoot>> {
        Ok(Some(self.clone()))
    }
}

pub(crate) fn explicit_roots(paths: &[PathBuf]) -> Result<Vec<BuildRoot>> {
    paths
        .iter()
        .filter_map(|path| path.resolve(&filesystem::mount_identity).transpose())
        .collect()
}

/// One build directory in a build root: a lane's, a stress run's, xtask's own.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CacheEntry {
    path: PathBuf,
    boundary: MountBoundary,
    size_bytes: u64,
    /// Bytes files claim before holes and shared blocks `size_bytes` skips.
    /// They answer different questions. Reclaim frees allocated bytes, and
    /// sparse or cloned builds can claim far more than they pay.
    logical_bytes: u64,
    /// When a job last used the lease. Unleased directories come from old
    /// layouts and use the epoch, sorting before any used lane directory.
    used: SystemTime,
}

struct CacheContents {
    entries: Vec<CacheEntry>,
    /// Entries protected from the normal budget by live jobs or retention.
    /// Emergency reclamation can invalidate retention after checking live guards.
    held: Vec<CacheEntry>,
}

/// The least recently used entries, oldest first, breaking ties by path.
fn eviction_order(mut entries: Vec<CacheEntry>) -> Vec<CacheEntry> {
    entries.sort_by(|left, right| {
        left.used
            .cmp(&right.used)
            .then_with(|| left.path.cmp(&right.path))
    });
    entries
}

/// The budget is what the host can afford in total, not what one checkout can
/// keep.
///
/// Applied per directory, three checkouts under 25 GB skipped eviction while
/// the shared volume hit `Aggressive`. Active directories cannot be evicted,
/// but their room is charged against the ceiling instead of excused.
pub(crate) fn enforce_budget(
    target_dirs: &[impl ReclaimRoot],
    budget_bytes: u64,
) -> Result<Accounting> {
    enforce_budget_preserving(target_dirs, budget_bytes, &[])
}

/// Reclaim builds while retaining the owner's configured mount directories,
/// and account for what the budget owns as the pass found it.
///
/// Accounting runs before reclaim and records configured target, physical, and
/// logical bytes. Live-job bytes count against the ceiling as protected, not
/// reclaimable, so readers never mistake active data for free room.
pub(crate) fn enforce_budget_preserving(
    target_dirs: &[impl ReclaimRoot],
    budget_bytes: u64,
    preserved_roots: &[PathBuf],
) -> Result<Accounting> {
    let (candidates, held) = collect(target_dirs, preserved_roots, None)?;
    let accounting = Accounting {
        configured_target_bytes: Some(budget_bytes),
        physical_bytes: Some(total_bytes(&candidates).saturating_add(total_bytes(&held))),
        logical_bytes: Some(
            total_logical_bytes(&candidates).saturating_add(total_logical_bytes(&held)),
        ),
        protected_bytes: Some(total_bytes(&held)),
        reclaimable_bytes: Some(total_bytes(&candidates)),
    };
    evict_to_budget(candidates, total_bytes(&held), budget_bytes);
    Ok(accounting)
}

/// Evict until at least `bytes_needed` is gone, ignoring the ceiling.
///
/// The ceiling leaves caches below it alone. A job needing 1 GB fails on a
/// full volume with 15.7 GB below a 25 GB ceiling. Here the shortfall is the
/// budget: oldest entries go until covered or nothing evictable remains.
///
/// Published iOS builds stay protected across the queue gap until released or
/// expired. If reclaim cannot cover the shortfall, admission waits or fails
/// without destroying that handoff.
pub(crate) fn reclaim_at_least(target_dirs: &[impl ReclaimRoot], bytes_needed: u64) -> Result<()> {
    let (candidates, held) = collect(target_dirs, &[], None)?;
    reclaim_entries(candidates, held, bytes_needed);
    Ok(())
}

fn reclaim_entries(candidates: Vec<CacheEntry>, held: Vec<CacheEntry>, bytes_needed: u64) {
    let held_bytes = total_bytes(&held);
    let keep = total_bytes(&candidates).saturating_sub(bytes_needed);
    let freed = evict_to_budget(candidates, held_bytes, keep.saturating_add(held_bytes));
    let shortfall = bytes_needed.saturating_sub(freed);
    if shortfall > 0 {
        let keep = held_bytes.saturating_sub(shortfall);
        evict_to_budget(held, 0, keep);
    }
}

/// Admit a job once `volume` has `required` bytes free. Refuse only when
/// nothing remains to reclaim or wait for.
///
/// Cleanup ran on a timer, so busy hosts spent space between passes and
/// refused jobs beside evictable caches. Asking on admission closes that gap.
/// Active leased builds stay skipped, so full hosts report "no room" when
/// space is only held. Re-asking until space frees or `wait` expires avoids
/// manual retries.
///
/// `searched` names executor build directories for refusals. `roots` re-lists
/// build roots each pass as jobs finish.
pub(crate) fn admit(
    volume: &Path,
    searched: &[&Path],
    roots: &dyn Fn() -> Result<Vec<BuildRoot>>,
    required: u64,
    wait: Duration,
) -> Result<()> {
    if free_bytes(volume)? >= required {
        return Ok(());
    }
    let deadline = Instant::now() + wait;
    loop {
        let free = free_bytes(volume)?;
        let scanned_roots = reclaim_shortfall(volume, &roots()?, searched, free, required)?;
        let free = free_bytes(volume)?;
        if free >= required {
            return Ok(());
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            bail!(
                "{}",
                refusal(volume, free, required, searched, scanned_roots)
            );
        };
        warn!(
            free_bytes = free,
            required_bytes = required,
            shortfall_bytes = required.saturating_sub(free),
            seconds_left = left.as_secs(),
            "waiting for the CI volume to give the job room"
        );
        thread::sleep(consts::JOB_ROOM_POLL.min(left));
    }
}

/// Applies the room and wait policy supplied by the CI executor.
pub(crate) fn admit_for_job(
    volume: &Path,
    searched: &[&Path],
    roots: &dyn Fn() -> Result<Vec<BuildRoot>>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<()> {
    let told = |name: &str| {
        var(name)
            .and_then(|value| value.into_string().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .with_context(|| {
                format!("a CI job told its build root must be told {name} as a whole number")
            })
    };
    admit(
        volume,
        searched,
        roots,
        told(consts::JOB_ROOM_BYTES_ENV)?,
        Duration::from_secs(told(consts::JOB_ROOM_WAIT_ENV)?),
    )
}

/// Waits for room before a lane takes a slot. Taking the slot first pins its
/// old artifacts while admission needs to reclaim them. Live jobs keep their
/// locks; waiting jobs leave idle slots available to the shared budget.
pub(crate) fn admit_lane(var: &dyn Fn(&str) -> Option<OsString>) -> Result<()> {
    if !super::environment::ci_in(var) {
        return Ok(());
    }
    let Some(root) = var("CARGO_TARGET_DIR").map(PathBuf::from) else {
        return Ok(());
    };
    let slots = var(consts::BUILD_SLOTS_ENV).map_or_else(|| root.clone(), PathBuf::from);
    let mut roots = vec![root, slots.clone()];
    roots.sort();
    roots.dedup();
    for directory in &roots {
        fs::create_dir_all(directory)
            .with_context(|| format!("create CI build root {}", directory.display()))?;
    }
    let extra = configured_reclaim_dirs(var, &roots)?;
    let mut directories = roots.clone();
    directories.extend(extra.iter().cloned());
    let searched: Vec<&Path> = directories.iter().map(PathBuf::as_path).collect();
    admit_for_job(
        &slots,
        &searched,
        &|| {
            let mut targets = explicit_roots(&roots)?;
            targets.extend(search_build_roots(&extra)?);
            Ok(targets)
        },
        var,
    )
}

/// Admits a leased build selected outside the declared Linux lane adapter.
pub(crate) fn admit_linux_build(
    build: &Path,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<()> {
    if !cfg!(target_os = "linux") || !super::environment::ci_in(var) {
        return Ok(());
    }
    admit_named_build(build, var)
}

fn admit_named_build(build: &Path, var: &dyn Fn(&str) -> Option<OsString>) -> Result<()> {
    let mut searched: Vec<PathBuf> = ["CARGO_TARGET_DIR", consts::BUILD_SLOTS_ENV]
        .into_iter()
        .filter_map(var)
        .map(PathBuf::from)
        .collect();
    searched.extend(configured_reclaim_dirs(var, &searched)?);
    searched.sort();
    searched.dedup();
    let paths: Vec<&Path> = searched.iter().map(PathBuf::as_path).collect();
    admit_for_job(build, &paths, &|| search_build_roots(&searched), var)
}

/// Reads other search directories in the platform's PATH format. Explicit
/// directories must exist and stay separate from the executor's build roots.
/// The build walker identifies outputs; this list gives no right to remove
/// arbitrary files in these directories.
fn configured_reclaim_dirs(
    var: &dyn Fn(&str) -> Option<OsString>,
    executor_roots: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let Some(value) = var(consts::RECLAIM_DIRS_ENV) else {
        return Ok(Vec::new());
    };
    let mut directories = Vec::new();
    for path in std::env::split_paths(&value) {
        ensure!(
            path.is_absolute()
                && !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)),
            "{} requires absolute directories without parent traversal: {}",
            consts::RECLAIM_DIRS_ENV,
            path.display()
        );
        let path = fs::canonicalize(&path).with_context(|| {
            format!(
                "read {} directory {}",
                consts::RECLAIM_DIRS_ENV,
                path.display()
            )
        })?;
        ensure!(
            path.parent().is_some() && path.is_dir(),
            "{} requires directories below a filesystem root: {}",
            consts::RECLAIM_DIRS_ENV,
            path.display()
        );
        directories.push(path);
    }
    directories.sort();
    directories.dedup();
    let executor_roots: Vec<PathBuf> = executor_roots
        .iter()
        .map(|path| {
            Ok(still_there(fs::canonicalize(path))
                .with_context(|| format!("read executor build root {}", path.display()))?
                .unwrap_or_else(|| path.clone()))
        })
        .collect::<Result<_>>()?;
    for (index, directory) in directories.iter().enumerate() {
        for other in executor_roots.iter().chain(&directories[..index]) {
            ensure!(
                !directory.starts_with(other) && !other.starts_with(directory),
                "{} search directories overlap: {} and {}",
                consts::RECLAIM_DIRS_ENV,
                directory.display(),
                other.display()
            );
        }
    }
    Ok(directories)
}

fn search_build_roots(directories: &[PathBuf]) -> Result<Vec<BuildRoot>> {
    let mut roots = Vec::new();
    for directory in directories {
        let found = discover_build_roots(directory, false)?;
        if found.is_empty() {
            warn!(path = %directory.display(), "no recognized build caches in admission search directory");
        }
        roots.extend(found);
    }
    roots.sort_by(|left, right| left.path.cmp(&right.path));
    roots.dedup_by(|left, right| left.path == right.path && left.boundary == right.boundary);
    Ok(roots)
}

/// Reclaim host space before deciding no room exists, and report the number of
/// build roots.
///
/// Reclaim uses the shortfall, not the host ceiling. The ceiling skips caches
/// under it even when other files fill the volume.
///
/// Failing to reclaim is not a refusal. The gate re-reads free space to decide.
fn reclaim_shortfall(
    volume: &Path,
    roots: &[BuildRoot],
    searched: &[&Path],
    free: u64,
    required: u64,
) -> Result<usize> {
    if roots.is_empty() {
        warn!(
            free_bytes = free,
            required_bytes = required,
            searched = %listed(searched),
            "no reclaimable build cache to free before refusing the job"
        );
        return Ok(0);
    }
    let shortfall = required.saturating_sub(free);
    warn!(
        free_bytes = free,
        required_bytes = required,
        shortfall_bytes = shortfall,
        targets = roots.len(),
        "reclaiming build caches before refusing the job"
    );
    let (candidates, held) = collect(roots, &[], Some(volume))?;
    reclaim_entries(candidates, held, shortfall);
    Ok(roots.len())
}

/// Why the job is refused, in terms of what reclaim could touch.
///
/// Saying "after reclaiming build caches" misled readers when nothing was
/// evictable because live jobs held every build. Operators need to know that
/// space sits outside this gate's view.
fn refusal(
    volume: &Path,
    free: u64,
    required: u64,
    searched: &[&Path],
    scanned_roots: usize,
) -> String {
    let message = if scanned_roots == 0 {
        format!(
            "the volume holding {} has {free} bytes free and a job needs {required}; no \
             reclaimable build cache sits under {}, so the space is held by live work or by \
             trees the build-cache budget does not own",
            volume.display(),
            listed(searched)
        )
    } else {
        format!(
            "the volume holding {} has {free} bytes free after scanning {scanned_roots} \
             build root(s); a job needs {required} bytes; searched {}",
            volume.display(),
            listed(searched)
        )
    };
    format!(
        "{message}; top-level cache usage (allocated bytes): {}",
        cache_usage(searched)
    )
}

/// Measures siblings of build mounts such as `/cache/builds` and
/// `/cache/target`. Other layouts report their declared roots. Symlinks are
/// measured without following them, and read errors stay in the diagnosis.
fn cache_usage(searched: &[&Path]) -> String {
    let mut roots: Vec<&Path> = searched
        .iter()
        .map(|directory| {
            directory
                .parent()
                .filter(|parent| {
                    parent.parent().is_some()
                        && searched
                            .iter()
                            .filter(|path| path.parent() == Some(*parent))
                            .count()
                            > 1
                })
                .unwrap_or(directory)
        })
        .collect();
    roots.sort();
    roots.dedup();
    let mut usage = Vec::new();
    for root in roots {
        match fs::read_dir(root) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            let path = entry.path();
                            match directory_sizes(&path) {
                                Ok((bytes, _)) => usage.push(format!("{}={bytes}", path.display())),
                                Err(error) => usage.push(format!("{}: {error:#}", path.display())),
                            }
                        }
                        Err(error) => usage.push(format!("{}: {error}", root.display())),
                    }
                }
            }
            Err(error) => usage.push(format!("{}: {error}", root.display())),
        }
    }
    usage.sort();
    usage.join(", ")
}

fn listed(paths: &[&Path]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(" or ")
}

/// Free space on the volume holding `path`. Virtiofs shares and bind mounts
/// report the host disk instead of the CI volume. Free space stays valid
/// through that translation, while occupancy does not. Using host occupancy
/// rejected macOS jobs while the CI volume was half full.
fn free_bytes(path: &Path) -> Result<u64> {
    fs4::available_space(path)
        .with_context(|| format!("reading available space for {}", path.display()))
}

fn collect(
    target_dirs: &[impl ReclaimRoot],
    preserved_roots: &[PathBuf],
    volume: Option<&Path>,
) -> Result<(Vec<CacheEntry>, Vec<CacheEntry>)> {
    collect_using(
        target_dirs,
        preserved_roots,
        volume,
        &filesystem::mount_identity,
    )
}

fn collect_using(
    target_dirs: &[impl ReclaimRoot],
    preserved_roots: &[PathBuf],
    volume: Option<&Path>,
    probe: &MountProbe<'_>,
) -> Result<(Vec<CacheEntry>, Vec<CacheEntry>)> {
    let mut roots = target_dirs.iter().collect::<Vec<_>>();
    roots.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
    let mut candidates = Vec::new();
    let mut held = Vec::new();
    for root in roots {
        let Some(root) = root.resolve(probe)? else {
            continue;
        };
        let contents =
            candidate_entries(&root.path, preserved_roots, volume, &root.boundary, probe)?;
        candidates.extend(contents.entries);
        held.extend(contents.held);
    }
    Ok((candidates, held))
}

fn sum_entry_u64(entries: &[CacheEntry], field: fn(&CacheEntry) -> u64) -> u64 {
    entries.iter().map(field).fold(0_u64, u64::saturating_add)
}

fn total_bytes(entries: &[CacheEntry]) -> u64 {
    sum_entry_u64(entries, |entry| entry.size_bytes)
}

fn total_logical_bytes(entries: &[CacheEntry]) -> u64 {
    sum_entry_u64(entries, |entry| entry.logical_bytes)
}

/// Evicts the oldest candidates until what is left fits `budget_bytes`.
///
/// A directory that cannot be removed is that directory's problem: it is
/// reported and the others still go. Stopping on it left the host's budget
/// unenforced and refused every job its room for as long as it stood.
fn evict_to_budget(candidates: Vec<CacheEntry>, held_bytes: u64, budget_bytes: u64) -> u64 {
    let candidate_bytes = total_bytes(&candidates);
    let bytes_before = candidate_bytes.saturating_add(held_bytes);
    let bytes_needed = candidate_bytes.saturating_sub(budget_bytes.saturating_sub(held_bytes));
    let mut bytes_freed = 0_u64;
    for entry in eviction_order(candidates) {
        if bytes_freed >= bytes_needed {
            break;
        }
        match evict(&entry) {
            Ok(bytes) => bytes_freed = bytes_freed.saturating_add(bytes),
            Err(error) => warn!(
                path = %entry.path.display(),
                "{error:#}; the build directory waits for a later pass"
            ),
        }
    }
    info!(
        bytes_before,
        bytes_freed, held_bytes, budget_bytes, "build cache budget enforced"
    );
    bytes_freed
}

/// Removes one entry and returns the bytes it held, or nothing when a job took
/// it after the scan.
///
/// Eviction moves the entry aside under an exclusive lease before deletion. A
/// job arriving meanwhile sees a free path and builds in a new directory.
fn evict(entry: &CacheEntry) -> Result<u64> {
    evict_using(entry, &filesystem::mount_identity)
}

fn evict_using(entry: &CacheEntry, probe: &MountProbe<'_>) -> Result<u64> {
    if fs::canonicalize(&entry.path).is_ok_and(|path| path == entry.boundary.root) {
        return Ok(0);
    }
    if !entry.boundary.tree(&entry.path, probe)? {
        warn!(path = %entry.path.display(), "keeping a build cache that contains a mount boundary");
        return Ok(0);
    }
    let Some(_idle) = fence_idle_build(&entry.path)? else {
        return Ok(0);
    };
    if !entry.boundary.tree(&entry.path, probe)? {
        return Ok(0);
    }
    let aside = aside(&entry.path)?;
    fs::rename(&entry.path, &aside).with_context(|| {
        format!(
            "moving build directory {} aside to {}",
            entry.path.display(),
            aside.display()
        )
    })?;
    info!(path = %entry.path.display(), bytes = entry.size_bytes, "evicting build cache");
    remove_aside(&aside, &entry.boundary, probe)?;
    Ok(entry.size_bytes)
}

struct IdleBuild {
    _cargo: Vec<FileLock>,
    _lease: lease::Eviction,
    _slot: Option<FileLock>,
}

fn fence_idle_build(path: &Path) -> Result<Option<IdleBuild>> {
    let slot = cargo_slot(path);
    let _slot = match try_hold(&lock_beside(&slot))? {
        Hold::Busy => {
            info!(
                path = %path.display(),
                "keeping the lane slot a job took after the scan"
            );
            return Ok(None);
        }
        Hold::Absent => None,
        Hold::Taken(lock) => Some(lock),
    };
    regular_lease(path, true)?;
    let Some(eviction) = fence_entry(path)? else {
        return Ok(None);
    };
    if ios_build_is_retained(&slot)? {
        info!(
            path = %path.display(),
            "keeping the published iOS build for its consumer"
        );
        return Ok(None);
    }
    let Some(cargo) = hold_cargo_locks(path)? else {
        info!(
            path = %path.display(),
            "keeping the build directory Cargo started building in after the scan"
        );
        return Ok(None);
    };
    if taken_below(path)? {
        info!(
            path = %path.display(),
            "keeping the build directory a job took after the scan"
        );
        return Ok(None);
    }
    regular_lease(path, false)?;
    Ok(Some(IdleBuild {
        _cargo: cargo,
        _lease: eviction,
        _slot,
    }))
}

fn regular_lease(path: &Path, absent: bool) -> Result<()> {
    let metadata = still_there(fs::symlink_metadata(path.join(lease::FILE)))?;
    ensure!(
        metadata
            .as_ref()
            .is_some_and(|metadata| metadata.file_type().is_file())
            || (absent && metadata.is_none()),
        "build cache lease is not a regular file: {}",
        path.display()
    );
    Ok(())
}

pub(super) fn retire_alias(alias: &Path) -> Result<()> {
    let parent = alias.parent().context("build alias has no parent")?;
    let boundary = MountBoundary::capture(parent, &filesystem::mount_identity)?;
    ensure!(
        boundary.tree(alias, &filesystem::mount_identity)?,
        "build alias crosses its authorized mount boundary"
    );
    let _idle = fence_idle_build(alias)?.context("build alias is not idle")?;
    ensure!(
        boundary.tree(alias, &filesystem::mount_identity)?,
        "build alias mount boundary changed"
    );
    fs::rename(alias, aside(alias)?)
        .with_context(|| format!("retiring build alias {}", alias.display()))
}

fn fence_entry(path: &Path) -> Result<Option<lease::Eviction>> {
    match lease::evict(path) {
        Ok(None) => {
            info!(path = %path.display(), "keeping the build directory a job took after the scan");
            Ok(None)
        }
        Ok(eviction) => Ok(eviction),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("fencing build directory {}", path.display()))
        }
    }
}

/// Holds every profile's `.cargo-lock` in `entry` so Cargo cannot build during
/// removal. Returns `None` if Cargo holds one.
pub(super) fn hold_cargo_locks(entry: &Path) -> Result<Option<Vec<FileLock>>> {
    let mut held = Vec::new();
    for dir in levels(entry, consts::CARGO_LOCK_DEPTH)? {
        match try_hold(&dir.join(consts::CARGO_LOCK))? {
            Hold::Busy => return Ok(None),
            Hold::Absent => {}
            Hold::Taken(lock) => held.push(lock),
        }
    }
    Ok(Some(held))
}

/// Whether a job took `entry` after the scan without the top-level fence
/// seeing it. Checks for a fresh heartbeat or a lower-level lease.
fn taken_below(entry: &Path) -> Result<bool> {
    let levels = levels(entry, consts::LEASE_DEPTH)?;
    Ok(levels
        .iter()
        .any(|dir| heartbeat_is_fresh(&dir.join(lease::HEARTBEAT)))
        || levels[1..]
            .iter()
            .any(|dir| lock_is_held(&dir.join(lease::FILE))))
}

/// Temporary path for `entry` before removal. Uses a unique hidden name in the
/// same root so builds ignore it. The next pass sweeps leftovers.
pub(crate) fn aside(entry: &Path) -> Result<PathBuf> {
    let (Some(root), Some(name)) = (entry.parent(), entry.file_name()) else {
        bail!("build directory {} names no root", entry.display());
    };
    let at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .context("reading the clock")?
        .as_nanos();
    let mut aside = OsString::from(consts::EVICTING_PREFIX);
    aside.push(name);
    aside.push(format!("-{}-{at}", process::id()));
    Ok(root.join(aside))
}

/// Removes a directory moved aside by eviction, deleting its lease last. A
/// later pass sees either the held lease or an empty leftover directory.
fn remove_aside(aside: &Path, boundary: &MountBoundary, probe: &MountProbe<'_>) -> Result<()> {
    ensure!(
        boundary.tree(aside, probe)?,
        "refusing to remove build cache with a mount boundary: {}",
        aside.display()
    );
    regular_lease(aside, false)?;
    let listing =
        fs::read_dir(aside).with_context(|| format!("reading build cache {}", aside.display()))?;
    for child in listing {
        let child = child
            .with_context(|| format!("reading an entry in build cache {}", aside.display()))?;
        if child.file_name() == lease::FILE {
            continue;
        }
        let path = child.path();
        let removed = if child.file_type()?.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.with_context(|| format!("removing build cache {}", path.display()))?;
    }
    still_there(fs::remove_file(aside.join(lease::FILE)))
        .with_context(|| format!("removing the lease of {}", aside.display()))?;
    still_there(fs::remove_dir(aside))
        .with_context(|| format!("removing build cache {}", aside.display()))?;
    Ok(())
}

/// Removes what an eviction that died midway moved aside, unless the eviction
/// is still running and holds its lease.
fn remove_leftover(aside: &Path, boundary: &MountBoundary, probe: &MountProbe<'_>) -> Result<()> {
    ensure!(
        boundary.tree(aside, probe)?,
        "leftover crosses its authorized mount boundary"
    );
    regular_lease(aside, true)?;
    let lease_file = aside.join(lease::FILE);
    let file = match OpenOptions::new().read(true).write(true).open(&lease_file) {
        Ok(file) => file,
        // The lease goes last, so what is left is the empty directory, which
        // an eviction may be removing right now.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            still_there(fs::remove_dir(aside))
                .with_context(|| format!("removing build cache {}", aside.display()))?;
            return Ok(());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("opening {}", lease_file.display()));
        }
    };
    match FileLock::try_exclusive(file) {
        Ok(_eviction) => remove_aside(aside, boundary, probe),
        Err(TryLockError::WouldBlock) => Ok(()),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {}", lease_file.display()))
        }
    }
}

/// What a listed path still is, or nothing when it is already gone.
///
/// A job can build in the measured cache and remove temporary files mid-scan.
/// Missing entries after listing are that race, not corruption. Other errors
/// are real and stopped sweeps from enforcing budgets.
fn still_there<T>(found: io::Result<T>) -> io::Result<Option<T>> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn candidate_entries(
    target_dir: &Path,
    preserved_roots: &[PathBuf],
    volume: Option<&Path>,
    boundary: &MountBoundary,
    probe: &MountProbe<'_>,
) -> Result<CacheContents> {
    if target_dir.parent().is_none() || !target_dir.is_absolute() {
        bail!(
            "refusing to inspect unsafe build cache path {}",
            target_dir.display()
        );
    }
    let mut contents = CacheContents {
        entries: Vec::new(),
        held: Vec::new(),
    };
    let Some(metadata) = still_there(fs::symlink_metadata(target_dir))
        .with_context(|| format!("reading build cache metadata for {}", target_dir.display()))?
    else {
        return Ok(contents);
    };
    if !metadata.file_type().is_dir() {
        bail!(
            "build cache path is not a directory: {}",
            target_dir.display()
        );
    }
    if let Some(volume) = volume
        && !filesystem::same_filesystem(target_dir, volume)?
    {
        return Ok(contents);
    }
    if !boundary.contains(target_dir, probe)? {
        return Ok(contents);
    }
    let preserves = |directory: &Path| {
        if fs::canonicalize(directory).is_ok_and(|path| path == boundary.root) {
            return true;
        }
        preserved_roots
            .iter()
            .any(|root| root.starts_with(directory))
    };
    if preserves(target_dir)
        && (lock_is_held(&target_dir.join(lease::FILE))
            || heartbeat_is_fresh(&target_dir.join(lease::HEARTBEAT)))
    {
        if !boundary.tree(target_dir, probe)? {
            return Ok(contents);
        }
        let (entry, _) = inspect_entry(target_dir.to_path_buf(), boundary)?;
        return Ok(CacheContents {
            entries: Vec::new(),
            held: vec![entry],
        });
    }
    if !preserves(target_dir) && is_leased_cargo_target(target_dir) {
        if !boundary.tree(target_dir, probe)? || !tree_on_volume(target_dir, volume)? {
            return Ok(contents);
        }
        let (entry, held) = inspect_entry(target_dir.to_path_buf(), boundary)?;
        return Ok(if held {
            CacheContents {
                entries: Vec::new(),
                held: vec![entry],
            }
        } else {
            CacheContents {
                entries: vec![entry],
                held: Vec::new(),
            }
        });
    }
    let Some(listing) = still_there(fs::read_dir(target_dir))
        .with_context(|| format!("reading build cache {}", target_dir.display()))?
    else {
        return Ok(contents);
    };
    for entry in listing {
        let entry = entry
            .with_context(|| format!("reading an entry in build cache {}", target_dir.display()))?;
        let path = entry.path();
        let Some(metadata) = still_there(fs::symlink_metadata(&path))
            .with_context(|| format!("reading build cache metadata for {}", path.display()))?
        else {
            continue;
        };
        // The build alias is a link to an entry listed beside it.
        if !metadata.file_type().is_dir() {
            continue;
        }
        if !boundary.contains(&path, probe)? {
            continue;
        }
        if preserves(&path) {
            let nested = candidate_entries(&path, preserved_roots, volume, boundary, probe)?;
            contents.entries.extend(nested.entries);
            contents.held.extend(nested.held);
            continue;
        }
        let evicting = path_evicting(&path);
        if is_hidden(&path) && !evicting {
            continue;
        }
        if !boundary.tree(&path, probe)? || !tree_on_volume(&path, volume)? {
            continue;
        }
        if evicting {
            // A leftover that cannot be removed is its own problem, as an
            // entry that cannot be evicted is.
            if let Err(error) = remove_leftover(&path, boundary, probe) {
                warn!(path = %path.display(), "{error:#}; it waits for a later pass");
            }
            continue;
        }
        let (entry, held) = inspect_entry(path, boundary)?;
        if held {
            contents.held.push(entry);
        } else {
            contents.entries.push(entry);
        }
    }
    Ok(contents)
}

/// Keep the whole candidate if a nested mount belongs to another volume.
fn tree_on_volume(path: &Path, volume: Option<&Path>) -> Result<bool> {
    let Some(volume) = volume else {
        return Ok(true);
    };
    tree_matches(path, &|entry| filesystem::same_filesystem(entry, volume))
}

fn tree_matches(path: &Path, accepts: &dyn Fn(&Path) -> io::Result<bool>) -> Result<bool> {
    let mut pending = vec![path.to_path_buf()];
    while let Some(entry) = pending.pop() {
        let Some(metadata) = still_there(fs::symlink_metadata(&entry))? else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            if entry == path {
                return Ok(false);
            }
            continue;
        }
        if !still_there(accepts(&entry))?.unwrap_or(false) {
            return Ok(false);
        }
        if metadata.is_dir() {
            let Some(entries) = still_there(fs::read_dir(&entry))? else {
                continue;
            };
            for entry in entries {
                pending.push(entry?.path());
            }
        }
    }
    Ok(true)
}

#[cfg(unix)]
mod filesystem {
    use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

    pub(super) fn same_filesystem(left: &Path, right: &Path) -> io::Result<bool> {
        Ok(fs::metadata(left)?.dev() == fs::metadata(right)?.dev())
    }

    pub(super) fn mount_identity(path: &Path) -> io::Result<Vec<u8>> {
        mount::identity(path)
    }

    #[cfg(target_os = "linux")]
    mod mount {
        use std::{ffi::CString, io, mem::MaybeUninit, os::unix::ffi::OsStrExt, path::Path};

        use nix::libc::{self, AT_FDCWD, AT_NO_AUTOMOUNT, AT_SYMLINK_NOFOLLOW, STATX_MNT_ID};

        pub(super) fn identity(path: &Path) -> io::Result<Vec<u8>> {
            let path = CString::new(path.as_os_str().as_bytes())?;
            let mut metadata = MaybeUninit::<libc::statx>::uninit();
            // SAFETY: The path is terminated and metadata points to writable
            // storage for the result. No buffer is read before success.
            let result = unsafe {
                libc::statx(
                    AT_FDCWD,
                    path.as_ptr(),
                    AT_NO_AUTOMOUNT | AT_SYMLINK_NOFOLLOW,
                    STATX_MNT_ID,
                    metadata.as_mut_ptr(),
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: A successful statx call initialized the output.
            let metadata = unsafe { metadata.assume_init() };
            if metadata.stx_mask & STATX_MNT_ID == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the kernel did not report a mount ID",
                ));
            }
            Ok(metadata.stx_mnt_id.to_ne_bytes().to_vec())
        }
    }

    #[cfg(target_os = "macos")]
    mod mount {
        use std::{
            ffi::{CStr, CString},
            io,
            mem::MaybeUninit,
            os::unix::ffi::OsStrExt,
            path::Path,
        };

        use nix::libc;

        pub(super) fn identity(path: &Path) -> io::Result<Vec<u8>> {
            let path = CString::new(path.as_os_str().as_bytes())?;
            let mut metadata = MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: The path is terminated and metadata points to writable
            // storage for the result. No buffer is read before success.
            if unsafe { libc::statfs(path.as_ptr(), metadata.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: A successful statfs call initialized the output.
            let metadata = unsafe { metadata.assume_init() };
            // SAFETY: statfs returns a terminated mount path in f_mntonname.
            let mount = unsafe { CStr::from_ptr(metadata.f_mntonname.as_ptr()) };
            Ok(mount.to_bytes().to_vec())
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    mod mount {
        use std::{io, path::Path};

        pub(super) fn identity(_path: &Path) -> io::Result<Vec<u8>> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "mount identity is not available on this platform",
            ))
        }
    }
}

#[cfg(windows)]
mod filesystem {
    use std::{io, os::windows::ffi::OsStrExt, path::Path};

    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    pub(super) fn same_filesystem(left: &Path, right: &Path) -> io::Result<bool> {
        Ok(volume_root(left)? == volume_root(right)?)
    }

    pub(super) fn mount_identity(path: &Path) -> io::Result<Vec<u8>> {
        Ok(volume_root(path)?
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect())
    }

    fn volume_root(path: &Path) -> io::Result<Vec<u16>> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut root = vec![0_u16; 32768];
        // SAFETY: Both buffers are valid, the input is terminated, and the
        // output size matches the allocation.
        if unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), 32768) } == 0 {
            return Err(io::Error::last_os_error());
        }
        root.truncate(
            root.iter()
                .position(|unit| *unit == 0)
                .unwrap_or(root.len()),
        );
        Ok(root)
    }
}

fn inspect_entry(path: PathBuf, boundary: &MountBoundary) -> Result<(CacheEntry, bool)> {
    let mut used = SystemTime::UNIX_EPOCH;
    let slot = cargo_slot(&path);
    let retained = match ios_build_is_retained(&slot) {
        Ok(retained) => retained,
        Err(error) => {
            warn!(
                path = %path.display(),
                "{error:#}; keeping the build and continuing with unrelated roots"
            );
            true
        }
    };
    let mut held = lock_is_held(&lock_beside(&slot)) || retained;
    for dir in levels(&path, consts::LEASE_DEPTH)? {
        for mark in [lease::FILE, lease::HEARTBEAT] {
            let mark = dir.join(mark);
            if let Some(found) = still_there(fs::metadata(&mark))
                .with_context(|| format!("reading {}", mark.display()))?
            {
                let date = found
                    .modified()
                    .with_context(|| format!("reading the date of {}", mark.display()))?;
                used = used.max(date);
            }
        }
        held = held
            || lock_is_held(&dir.join(lease::FILE))
            || heartbeat_is_fresh(&dir.join(lease::HEARTBEAT));
    }
    held = held
        || levels(&path, consts::CARGO_LOCK_DEPTH)?
            .iter()
            .any(|dir| lock_is_held(&dir.join(consts::CARGO_LOCK)));
    let (size_bytes, logical_bytes) = directory_sizes(&path)?;
    let entry = CacheEntry {
        path,
        boundary: boundary.clone(),
        size_bytes,
        logical_bytes,
        used,
    };
    Ok((entry, held))
}

/// Cargo writes no hidden directory at the top of a build directory, so one
/// there belongs to something else. On Linux runners, that is the CI cache root
/// and Cargo home. Evicting it deleted running jobs' registry sources and git
/// checkouts every two hours.
fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}

/// Path size in two forms: allocated volume bytes and logical bytes including
/// holes and shared blocks. Reclaim and capacity use allocated bytes. Sparse
/// or cloned trees can claim more than they pay, so never infer one from the
/// other.
fn directory_sizes(path: &Path) -> Result<(u64, u64)> {
    let Some(metadata) = still_there(fs::symlink_metadata(path))
        .with_context(|| format!("reading build cache metadata for {}", path.display()))?
    else {
        return Ok((0, 0));
    };
    let mut physical = allocated::bytes(&metadata);
    let mut logical = metadata.len();
    if !metadata.file_type().is_dir() {
        return Ok((physical, logical));
    }
    let Some(listing) = still_there(fs::read_dir(path))
        .with_context(|| format!("reading build cache directory {}", path.display()))?
    else {
        return Ok((physical, logical));
    };
    for entry in listing {
        let entry =
            entry.with_context(|| format!("reading an entry in build cache {}", path.display()))?;
        let (entry_physical, entry_logical) = directory_sizes(&entry.path())?;
        physical = physical.saturating_add(entry_physical);
        logical = logical.saturating_add(entry_logical);
    }
    Ok((physical, logical))
}

#[cfg(unix)]
mod allocated {
    use std::{fs, os::unix::fs::MetadataExt};

    pub(super) fn bytes(metadata: &fs::Metadata) -> u64 {
        metadata.blocks().saturating_mul(512)
    }
}

#[cfg(not(unix))]
mod allocated {
    use std::fs;

    pub(super) fn bytes(metadata: &fs::Metadata) -> u64 {
        metadata.len()
    }
}

/// Whether a live job holds the lock file at `path`: a lease, a lane slot's
/// lock, or Cargo's.
///
/// `.cargo-lock` only protects compilation, so running tests look idle. A
/// reclaim deleted a live `target`, causing 1869 test exec failures. It only
/// covers unleased builds. Shared leases coexist, so only an exclusive request
/// detects them. Opening never creates the file, so scans do not claim
/// directories.
fn lock_is_held(path: &Path) -> bool {
    // Held by a live job, or unreadable - either way, not ours to remove.
    !matches!(try_hold(path), Ok(Hold::Absent | Hold::Taken(_)))
}

/// A lock file a job can hold its build by, as an eviction finds it.
enum Hold {
    /// There is no such file, so nothing holds the build by it.
    Absent,
    /// A job holds it.
    Busy,
    /// The eviction holds it, until it drops this.
    Taken(FileLock),
}

/// Takes the lock file at `path` when it exists and no job holds it.
fn try_hold(path: &Path) -> Result<Hold> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Hold::Absent),
        Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
    };
    match FileLock::try_exclusive(file) {
        Ok(lock) => Ok(Hold::Taken(lock)),
        Err(TryLockError::WouldBlock) => Ok(Hold::Busy),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// The lock a job takes a lane slot by: a file beside the slot, named after
/// it. `production/main` takes its own slots the same way.
pub(crate) fn lock_beside(entry: &Path) -> PathBuf {
    let mut lock = entry.as_os_str().to_owned();
    lock.push(".lock");
    PathBuf::from(lock)
}

/// Sibling Xcode `DerivedData` directory paired with a Cargo build slot.
pub(crate) fn apple_derived_data_beside(entry: &Path) -> Option<PathBuf> {
    let parent = entry.parent()?;
    let name = entry.file_name()?;
    let mut sibling = name.to_os_string();
    sibling.push(".");
    sibling.push(consts::APPLE_DERIVED_DATA_DIR);
    Some(parent.join(sibling))
}

/// A sibling `DerivedData` tree belongs to the Cargo slot whose job creates it.
/// The slot lock protects it even when Xcode creates it after the job entered
/// the slot, and after the Swift child releases its shorter-lived lease.
fn cargo_slot(entry: &Path) -> PathBuf {
    let suffix = format!(".{}", consts::APPLE_DERIVED_DATA_DIR);
    entry
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_suffix(&suffix))
        .filter(|name| !name.is_empty())
        .map_or_else(|| entry.to_path_buf(), |name| entry.with_file_name(name))
}

/// Retain a published iOS build across the producer-to-consumer queue gap.
/// The caller holds the slot while publishing; the atomic marker survives
/// that process and protects both Cargo outputs and their paired `DerivedData`.
pub(crate) fn retain_ios_build(target: &Path) -> Result<()> {
    let slot = fs::canonicalize(target)
        .with_context(|| format!("resolve published iOS build {}", target.display()))?;
    let marker = slot.join(consts::IOS_BUILD_RETENTION_MARKER);
    tempfile::NamedTempFile::new_in(&slot)
        .with_context(|| format!("stage iOS build retention in {}", slot.display()))?
        .persist(&marker)
        .with_context(|| format!("publish iOS build retention {}", marker.display()))?;
    Ok(())
}

/// A successful consumer releases its published build to normal reclamation.
/// Failed or cancelled consumers leave it retained until expiry or emergency reclaim.
pub(crate) fn release_ios_build(target: &Path) -> Result<()> {
    let slot = fs::canonicalize(target)
        .with_context(|| format!("resolve consumed iOS build {}", target.display()))?;
    let marker = slot.join(consts::IOS_BUILD_RETENTION_MARKER);
    still_there(fs::remove_file(&marker))
        .with_context(|| format!("release iOS build retention {}", marker.display()))?;
    Ok(())
}

fn ios_build_is_retained(slot: &Path) -> Result<bool> {
    let marker = slot.join(consts::IOS_BUILD_RETENTION_MARKER);
    let Some(metadata) = still_there(fs::symlink_metadata(&marker))
        .with_context(|| format!("inspect iOS build retention {}", marker.display()))?
    else {
        return Ok(false);
    };
    ensure!(
        metadata.file_type().is_file(),
        "iOS build retention is not a regular file: {}",
        marker.display()
    );
    let published = metadata
        .modified()
        .with_context(|| format!("read iOS build retention time {}", marker.display()))?;
    Ok(SystemTime::now()
        .duration_since(published)
        .map_or(true, |age| age <= consts::IOS_BUILD_RETENTION))
}

/// `entry` and every directory below it down to `depth` levels, nearest
/// first. A directory gone before it is read was a build's temporary one.
fn levels(entry: &Path, depth: usize) -> Result<Vec<PathBuf>> {
    let mut found = vec![entry.to_path_buf()];
    let mut level = 0..1;
    for _ in 0..depth {
        let start = found.len();
        for index in level {
            let dir = found[index].clone();
            let Some(listing) = still_there(fs::read_dir(&dir))
                .with_context(|| format!("reading build cache {}", dir.display()))?
            else {
                continue;
            };
            for child in listing {
                let child = child.with_context(|| {
                    format!("reading an entry in build cache {}", dir.display())
                })?;
                if child
                    .file_type()
                    .with_context(|| format!("reading the type of {}", child.path().display()))?
                    .is_dir()
                {
                    found.push(child.path());
                }
            }
        }
        level = start..found.len();
    }
    Ok(found)
}

fn heartbeat_is_fresh(path: &Path) -> bool {
    let Ok(modified) = fs::metadata(path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map_or(true, |age| age <= consts::HEARTBEAT_MAX_AGE)
}

/// The directory `CARGO_TARGET_DIR` names, held for the life of this process.
/// The claim is settled before the lease lets the directory go.
#[derive(Debug)]
pub(crate) struct HeldTarget {
    _sources: Option<Claim>,
    _lease: lease::Lease,
}

/// Holds the `CARGO_TARGET_DIR` named by `var` for `checkout`'s builds.
///
/// Linux targets live outside the checkout lease on per-runner Docker volumes.
/// Each lane claims its own directory through [`lease`] and [`lock_is_held`],
/// and CI jobs claim theirs as [`claim_beside_alias`] describes.
///
/// Idle CI targets collect superseded Cargo units before taking the shared
/// lease. Active holders keep all units so nested commands stay safe. Build
/// aliases are skipped; `ci lane` holds their target directories directly.
pub(crate) fn hold_target(
    checkout: &Path,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<HeldTarget>> {
    var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .filter(|target| target.file_name() != Some(OsStr::new(consts::BUILD_ALIAS)))
        .map(|target| {
            if super::ci_in(var) {
                let directory = collection_directory(&target)?;
                if let Some(_idle) = lease::evict(&directory)
                    .with_context(|| format!("fence idle CI target {}", target.display()))?
                {
                    super::build_dir::collect_garbage(&directory, consts::GARBAGE_WINDOW)?;
                } else {
                    info!(path = %target.display(), "keeping build units while a job holds the target");
                }
            }
            let lease =
                lease::hold(&target).with_context(|| format!("lease {}", target.display()))?;
            Ok(HeldTarget {
                _sources: claim_beside_alias(checkout, &target, var)?,
                _lease: lease,
            })
        })
        .transpose()
}

fn collection_directory(target: &Path) -> Result<PathBuf> {
    fs::create_dir_all(target).with_context(|| format!("create CI target {}", target.display()))?;
    let directory = fs::canonicalize(target)
        .with_context(|| format!("resolve CI target {}", target.display()))?;
    ensure!(
        directory.parent().is_some(),
        "CI target collection cannot use a filesystem root"
    );
    Ok(directory)
}

/// Every build root under `root` for [`enforce_budget`]: directories holding
/// the build alias or xtask's own build beside checkouts. Shared with the
/// environment gate: refusing a job is only honest once these have been
/// reclaimed.
///
/// The walk checks only direct checkout children for leased Cargo targets,
/// stopping at each root. Active roots are listed too. Their leases keep them
/// and charge their bytes against the ceiling, leaving idle builds payable.
pub(crate) fn build_roots(root: &Path) -> Result<Vec<BuildRoot>> {
    discover_build_roots(root, true)
}

fn discover_build_roots(root: &Path, include_build_groups: bool) -> Result<Vec<BuildRoot>> {
    discover_build_roots_using(root, include_build_groups, &filesystem::mount_identity)
}

fn discover_build_roots_using(
    root: &Path,
    include_build_groups: bool,
    probe: &MountProbe<'_>,
) -> Result<Vec<BuildRoot>> {
    let metadata = still_there(fs::symlink_metadata(root))
        .with_context(|| format!("reading CI workspace metadata for {}", root.display()))?;
    if !metadata.is_some_and(|metadata| metadata.file_type().is_dir()) {
        return Ok(Vec::new());
    }

    let boundary = MountBoundary::capture(root, probe)?;
    let mut pending = vec![root.to_path_buf()];
    let mut roots = Vec::new();
    while let Some(directory) = pending.pop() {
        if !boundary.contains(&directory, probe)? {
            continue;
        }
        if is_leased_cargo_target(&directory) {
            roots.push(BuildRoot {
                path: directory,
                boundary: boundary.clone(),
            });
            continue;
        }
        let checkout = directory.join("Cargo.toml").is_file();
        if include_build_groups && !checkout && holds_a_build(&directory) {
            roots.push(BuildRoot {
                path: directory,
                boundary: boundary.clone(),
            });
            continue;
        }
        let entries = fs::read_dir(&directory)
            .with_context(|| format!("reading CI workspace directory {}", directory.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| {
                format!(
                    "reading an entry in CI workspace directory {}",
                    directory.display()
                )
            })?;
            let path = entry.path();
            if !entry.file_type()?.is_dir() || !boundary.contains(&path, probe)? {
                continue;
            }
            if checkout && !is_leased_cargo_target(&path) {
                continue;
            }
            // A hidden directory is walked only as the root an executor
            // names: anything else hidden there is not this walk's.
            if is_hidden(&path) && !holds_a_build(&path) {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("reading CI workspace metadata for {}", path.display()))?;
            if metadata.file_type().is_dir() {
                pending.push(path);
            }
        }
    }
    roots.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(roots)
}

/// Only a leased Cargo output directory can be reclaimed as a whole.
fn is_leased_cargo_target(directory: &Path) -> bool {
    fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_dir())
        && !directory.join("Cargo.toml").exists()
        && !holds_a_build(directory)
        && [".rustc_info.json", lease::FILE].iter().all(|name| {
            fs::symlink_metadata(directory.join(name))
                .is_ok_and(|metadata| metadata.file_type().is_file())
        })
}

/// Every build root a host's budget weighs: those beside the checkouts under
/// `workspaces`, and those `production/main` keeps under `cache`, the root its
/// jobs are told.
pub(crate) fn budget_roots(workspaces: &Path, cache: &Path) -> Result<Vec<BuildRoot>> {
    let mut roots = build_roots(workspaces)?;
    roots.extend(previous_build_roots(cache)?);
    Ok(roots)
}

/// Build roots `production/main` keeps under its cache root while this host
/// serves it. Includes lane slots and one directory per xtask bootstrap trust.
pub(crate) fn previous_build_roots(cache: &Path) -> Result<Vec<BuildRoot>> {
    previous_build_roots_using(cache, &filesystem::mount_identity)
}

fn previous_build_roots_using(cache: &Path, probe: &MountProbe<'_>) -> Result<Vec<BuildRoot>> {
    let Some(cache) = cache.to_path_buf().resolve(probe)? else {
        return Ok(Vec::new());
    };
    previous_build_roots_in(cache, probe)
}

pub(crate) fn previous_lane_build_roots(lanes: &Path) -> Result<Vec<BuildRoot>> {
    previous_lane_build_roots_using(lanes, &filesystem::mount_identity)
}

fn previous_lane_build_roots_using(lanes: &Path, probe: &MountProbe<'_>) -> Result<Vec<BuildRoot>> {
    let Some(lanes) = lanes.to_path_buf().resolve(probe)? else {
        return Ok(Vec::new());
    };
    let Some(cache) = lanes.child(consts::PREVIOUS_CACHE_ROOT, probe)? else {
        return Ok(Vec::new());
    };
    previous_build_roots_in(cache, probe)
}

fn previous_build_roots_in(cache: BuildRoot, probe: &MountProbe<'_>) -> Result<Vec<BuildRoot>> {
    let mut roots = Vec::new();
    if let Some(slots) = cache.child(consts::PREVIOUS_TARGET_SLOTS, probe)? {
        roots.push(slots);
    }
    let Some(bootstrap) = cache.child(consts::PREVIOUS_BOOTSTRAP, probe)? else {
        return Ok(roots);
    };
    for trust in CacheTrust::ALL {
        if let Some(root) = bootstrap.child(trust.as_str(), probe)? {
            roots.push(root);
        }
    }
    Ok(roots)
}

/// Whether `directory` is a build root: it holds the build alias or xtask's
/// own build.
fn holds_a_build(directory: &Path) -> bool {
    [consts::BUILD_ALIAS, consts::XTASK_BUILD]
        .iter()
        .any(|name| fs::symlink_metadata(directory.join(name)).is_ok())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::{
        fs::{File, FileTimes},
        time::UNIX_EPOCH,
    };

    use super::*;
    use crate::ci::build_dir::fixture::git_checkout;

    fn inspect_entry(path: PathBuf) -> Result<(CacheEntry, bool)> {
        let boundary = MountBoundary::capture(path.parent().unwrap(), &filesystem::mount_identity)?;
        super::inspect_entry(path, &boundary)
    }

    fn candidate_entries(
        path: &Path,
        preserved: &[PathBuf],
        volume: Option<&Path>,
    ) -> Result<CacheContents> {
        let boundary = MountBoundary::capture(path, &filesystem::mount_identity)?;
        super::candidate_entries(
            path,
            preserved,
            volume,
            &boundary,
            &filesystem::mount_identity,
        )
    }

    fn remove_leftover(path: &Path) -> Result<()> {
        let boundary = MountBoundary::capture(path.parent().unwrap(), &filesystem::mount_identity)?;
        super::remove_leftover(path, &boundary, &filesystem::mount_identity)
    }

    fn tree_without_mounts(path: &Path) -> Result<bool> {
        MountBoundary::capture(path.parent().unwrap(), &filesystem::mount_identity)?
            .tree(path, &filesystem::mount_identity)
    }

    #[test]
    fn a_refusal_with_nothing_to_reclaim_does_not_claim_it_reclaimed() {
        let message = refusal(
            Path::new("/ci/builds/kithara.target/lint"),
            10,
            20,
            &[Path::new("/ci/workspaces/gitlab")],
            0,
        );

        assert!(
            !message.contains("after reclaiming"),
            "a reclaim that never had a candidate must not be reported as done: {message}"
        );
        assert!(
            message.contains("no reclaimable build cache sits under /ci/workspaces/gitlab"),
            "the refusal must name the root it found nothing under: {message}"
        );
    }

    #[test]
    fn a_refusal_names_every_directory_it_searched() {
        let message = refusal(
            Path::new("/cache/builds/lint-0"),
            10,
            20,
            &[Path::new("/cache/target"), Path::new("/cache/builds")],
            0,
        );

        assert!(
            message.contains("sits under /cache/target or /cache/builds"),
            "the refusal must name each directory it found nothing under: {message}"
        );
    }

    #[test]
    fn a_refusal_that_scanned_says_how_many_roots_it_searched() {
        let message = refusal(
            Path::new("/ci/builds/kithara.target/lint"),
            10,
            20,
            &[Path::new("/ci/workspaces/gitlab")],
            3,
        );

        assert!(
            message.contains("after scanning 3 build root(s)"),
            "the refusal must say how many roots it scanned: {message}"
        );
    }

    #[test]
    fn build_cache_refusal_reports_top_level_cache_usage() {
        let cache = tempfile::tempdir().unwrap();
        let builds = cache.path().join("builds");
        let target = cache.path().join("target");
        for path in [&builds, &target] {
            fs::create_dir(path).unwrap();
        }
        let kache = cache.path().join("kache");
        fs::create_dir(&kache).unwrap();
        fs::write(kache.join("blob"), [0_u8; 4096]).unwrap();
        let (bytes, _) = directory_sizes(&kache).unwrap();

        let message = refusal(&builds, 10, 20, &[&builds, &target], 2);

        assert!(
            message.contains("after scanning 2 build root(s)"),
            "{message}"
        );
        assert!(
            message.contains("top-level cache usage (allocated bytes)"),
            "{message}"
        );
        for path in [&builds, &target] {
            assert!(
                message.contains(&format!("{}=", path.display())),
                "{message}"
            );
        }
        assert!(
            message.contains(&format!("{}={bytes}", kache.display())),
            "{message}"
        );
    }

    fn entry(path: &str, size_bytes: u64, age: u64) -> CacheEntry {
        CacheEntry {
            path: PathBuf::from(path),
            boundary: MountBoundary::capture(
                Path::new(path)
                    .parent()
                    .filter(|path| path.is_absolute())
                    .unwrap_or(&std::env::temp_dir()),
                &filesystem::mount_identity,
            )
            .unwrap(),
            size_bytes,
            logical_bytes: size_bytes,
            used: UNIX_EPOCH + Duration::from_secs(age),
        }
    }

    fn evicted(evictions: Vec<CacheEntry>) -> Vec<PathBuf> {
        evictions.into_iter().map(|entry| entry.path).collect()
    }

    /// A build directory with `bytes` of artifacts in it, named `id` in
    /// `root`.
    fn build_dir(root: &Path, id: &str, bytes: usize) -> PathBuf {
        let dir = root.join(id);
        let profile = dir.join("debug");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("artifact"), vec![0_u8; bytes]).unwrap();
        dir
    }

    /// Logical totals are not capacity. Sparse files claim bytes no volume pays
    /// for, so a logical target says nothing about physical room. Accounting
    /// keeps both views separate.
    #[cfg(unix)]
    #[test]
    fn budget_accounting_measures_physical_apart_from_logical() {
        let root = tempfile::tempdir().unwrap();
        let build = build_dir(root.path(), "lint-0", 128);
        File::create(build.join("debug/sparse"))
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();

        let accounting = enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();

        let physical = accounting.physical_bytes.unwrap();
        let logical = accounting.logical_bytes.unwrap();
        assert!(
            logical >= 8 * 1024 * 1024,
            "the sparse file claims its full size: {logical}"
        );
        assert!(
            logical > physical,
            "the volume pays less than the entries claim: logical {logical}, physical {physical}"
        );
    }

    /// Active data stays: live-job bytes count against the budget outside the
    /// reclaimable share. They are never treated as room another job can spend.
    #[test]
    fn held_builds_are_protected_and_charged_against_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let held = build_dir(root.path(), "lint-0", 256);
        let idle = build_dir(root.path(), "lint-1", 512);
        let held_lease = lease::hold(&held).unwrap();

        let accounting = enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();

        let protected = accounting.protected_bytes.unwrap();
        let reclaimable = accounting.reclaimable_bytes.unwrap();
        assert!(protected >= 256, "the held build is charged: {protected}");
        assert!(reclaimable >= 512, "the idle build stays reclaimable");
        assert_eq!(
            accounting.physical_bytes.unwrap(),
            protected.saturating_add(reclaimable),
            "every measured byte is either protected or reclaimable"
        );
        assert!(held.join("debug/artifact").is_file());
        assert!(idle.join("debug/artifact").is_file());
        drop(held_lease);
    }

    #[test]
    fn a_lease_on_a_preserved_mount_root_keeps_its_contents() {
        for with_xtask in [false, true] {
            let root = tempfile::tempdir().unwrap();
            fs::write(root.path().join(".rustc_info.json"), "{}").unwrap();
            let profile = root.path().join("debug");
            fs::create_dir(&profile).unwrap();
            fs::write(profile.join("artifact"), [0_u8; 128]).unwrap();
            if with_xtask {
                build_dir(root.path(), consts::XTASK_BUILD, 64);
            }
            let held = lease::hold(root.path()).unwrap();
            let roots = [root.path().to_path_buf()];

            enforce_budget_preserving(&roots, 0, &roots).unwrap();
            assert!(profile.join("artifact").is_file());
            drop(held);
            enforce_budget_preserving(&roots, 0, &roots).unwrap();
            assert!(!profile.exists());
            assert!(root.path().is_dir());
        }
    }

    #[test]
    fn a_preserved_mount_root_survives_its_last_build() {
        for (scan_parent, name) in [
            (false, "mounted".to_owned()),
            (true, "mounted".to_owned()),
            (true, format!("{}mounted", consts::EVICTING_PREFIX)),
        ] {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join(name);
            fs::create_dir(&root).unwrap();
            fs::write(root.join(".rustc_info.json"), "{}").unwrap();
            fs::write(root.join(lease::FILE), "").unwrap();
            let build = build_dir(&root, consts::XTASK_BUILD, 128);
            let held = lease::hold(&build).unwrap();
            let roots = [if scan_parent {
                parent.path().to_path_buf()
            } else {
                root.clone()
            }];
            let preserved = [root.clone()];
            #[cfg(unix)]
            let identity = {
                let metadata = fs::metadata(&root).unwrap();
                (metadata.dev(), metadata.ino())
            };

            enforce_budget_preserving(&roots, 0, &preserved).unwrap();
            assert!(build.join("debug/artifact").is_file());
            drop(held);
            enforce_budget_preserving(&roots, 0, &preserved).unwrap();
            assert!(!build.exists());
            enforce_budget_preserving(&roots, 0, &preserved).unwrap();
            assert!(root.is_dir(), "cleanup must preserve the mount root");
            assert!(root.join(".rustc_info.json").is_file());
            assert!(root.join(lease::FILE).is_file());
            #[cfg(unix)]
            {
                let metadata = fs::metadata(&root).unwrap();
                assert_eq!((metadata.dev(), metadata.ino()), identity);
            }
        }
    }

    #[test]
    fn checkout_builds_share_the_host_budget_without_removing_sources_or_reports() {
        let workspace = tempfile::tempdir().unwrap();
        let checkout = workspace.path().join("runner/repository/subject");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(checkout.join("source.rs"), "source").unwrap();
        let reports = checkout.join("target/nextest");
        fs::create_dir_all(&reports).unwrap();
        fs::write(reports.join("junit.xml"), "report").unwrap();
        let nested_source = checkout.join("nested-source");
        fs::create_dir_all(&nested_source).unwrap();
        for name in ["Cargo.toml", ".rustc_info.json", lease::FILE] {
            fs::write(nested_source.join(name), "source metadata").unwrap();
        }
        let build = build_dir(&checkout, "target-stress", 100);
        fs::write(build.join(".rustc_info.json"), "{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&build, checkout.join("target-link")).unwrap();
        let held = lease::hold(&build).unwrap();

        let roots = build_roots(workspace.path()).unwrap();
        assert_eq!(
            roots.iter().map(AsRef::as_ref).collect::<Vec<&Path>>(),
            [build.as_path()]
        );
        enforce_budget(&roots, 0).unwrap();
        assert!(build.join("debug/artifact").is_file());
        drop(held);
        enforce_budget(&roots, 0).unwrap();

        assert!(!build.exists());
        assert!(checkout.join("Cargo.toml").is_file());
        assert!(nested_source.join("Cargo.toml").is_file());
        assert_eq!(
            fs::read_to_string(checkout.join("source.rs")).unwrap(),
            "source"
        );
        assert_eq!(
            fs::read_to_string(reports.join("junit.xml")).unwrap(),
            "report"
        );
    }

    #[test]
    fn an_absent_configured_root_does_not_block_the_shared_budget() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("absent-runner");
        let idle = build_dir(root.path(), "idle", 4096);
        let held = build_dir(root.path(), "held", 4096);
        let _lease = lease::hold(&held).unwrap();

        enforce_budget(&[missing.clone(), root.path().to_path_buf()], 0).unwrap();

        assert!(!idle.exists());
        assert!(held.join("debug/artifact").is_file());
        assert!(!missing.exists());
    }

    fn occupied(root: &Path) -> u64 {
        total_bytes(&candidate_entries(root, &[], None).unwrap().entries)
    }

    #[test]
    fn named_build_admission_reclaims_only_idle_outputs_and_preserves_sources() {
        let checkout = git_checkout(&[("Cargo.toml", "[workspace]\n")]);
        let build = build_dir(checkout.path(), "target-stress", 4096);
        let idle = build_dir(checkout.path(), "target-old", 4096);
        for path in [&build, &idle] {
            fs::write(path.join(".rustc_info.json"), "{}").unwrap();
        }
        drop(lease::hold(&idle).unwrap());
        let held = lease::hold(&build).unwrap();
        let source = checkout.path().join("source/preserved.rs");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "source bytes").unwrap();

        let error = admit_named_build(&build, &|name| match name {
            "CARGO_TARGET_DIR" => Some(checkout.path().as_os_str().to_owned()),
            consts::JOB_ROOM_BYTES_ENV => Some(u64::MAX.to_string().into()),
            consts::JOB_ROOM_WAIT_ENV => Some("0".into()),
            _ => None,
        })
        .expect_err("the volume cannot provide u64::MAX free bytes");

        assert!(format!("{error:#}").contains("job needs"), "{error:#}");
        assert!(!idle.exists(), "idle Cargo output must be reclaimed");
        assert!(build.join("debug/artifact").exists());
        assert_eq!(fs::read_to_string(source).unwrap(), "source bytes");
        assert!(checkout.path().join("Cargo.toml").is_file());
        drop(held);
    }

    #[cfg(unix)]
    #[test]
    fn a_build_alias_is_not_walked_as_an_unleased_profile_root() {
        let root = tempfile::tempdir().unwrap();
        let build = build_dir(root.path(), "target", 4096);
        fs::create_dir_all(build.join("debug/build")).unwrap();
        fs::write(build.join(".rustc_info.json"), "{}").unwrap();
        let held = lease::hold(&build).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&build, &alias).unwrap();

        let roots = build_roots(&alias).unwrap();
        enforce_budget(&roots, 0).unwrap();

        assert!(roots.is_empty(), "aliases are not independent build roots");
        assert!(build.join("debug/artifact").exists());
        drop(held);
    }

    #[test]
    fn cargo_budget_preserves_the_bootstrap_compiler_store() {
        let cache = tempfile::tempdir().unwrap();
        let bootstrap = cache.path().join(consts::PREVIOUS_BOOTSTRAP);
        let store = bootstrap.join("macos-aarch64/kache/store");
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index"), b"compiler index").unwrap();
        fs::write(store.join("blob"), b"compiler artifact").unwrap();
        let build = build_dir(&bootstrap.join("review"), "target-macos-aarch64-0", 4096);
        let slot = build_dir(
            &cache.path().join(consts::PREVIOUS_TARGET_SLOTS),
            "lint-0",
            4096,
        );

        let roots = previous_build_roots(cache.path()).unwrap();
        enforce_budget(&roots, 0).unwrap();

        assert_eq!(fs::read(store.join("index")).unwrap(), b"compiler index");
        assert_eq!(fs::read(store.join("blob")).unwrap(), b"compiler artifact");
        assert!(!build.exists(), "idle bootstrap build was retained");
        assert!(!slot.exists(), "idle lane build was retained");
    }

    /// Runners always have active work, so holding whole roots locked 1.4 TB
    /// and evicted warm lanes. Scans check the lane's lease and charge only
    /// that directory. The alias link is neither followed nor counted.
    #[cfg(unix)]
    #[test]
    fn a_lease_held_in_an_entry_keeps_that_entry_and_not_its_siblings() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("lint");
        let idle = root.path().join("usdt");
        fs::create_dir_all(&idle).unwrap();
        let lease = lease::hold(&build).expect("claim the directory the lane builds into");
        std::os::unix::fs::symlink("lint", root.path().join(consts::BUILD_ALIAS)).unwrap();

        let contents = candidate_entries(root.path(), &[], None).unwrap();

        let paths = |entries: &[CacheEntry]| -> Vec<PathBuf> {
            entries.iter().map(|entry| entry.path.clone()).collect()
        };
        assert_eq!(paths(&contents.held), [build]);
        assert_eq!(paths(&contents.entries), [idle]);
        drop(lease);
    }

    /// Holds `path`'s lock the way the job that owns it does, creating it.
    fn locked(path: &Path) -> FileLock {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        FileLock::try_exclusive(file).unwrap()
    }

    /// `production/main` takes a lane slot by locking the file beside it, and
    /// builds in the slot before it leases it. This host serves main too, so it
    /// skips taken slots, evicts idle ones, and preserves both locks.
    #[test]
    fn a_slot_whose_lock_is_held_beside_it_survives_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let taken = build_dir(root.path(), "review-lane-lint-0", 4096);
        let idle = build_dir(root.path(), "review-lane-lint-1", 4096);
        let _claim = locked(&root.path().join("review-lane-lint-0.lock"));
        drop(locked(&root.path().join("review-lane-lint-1.lock")));

        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

        assert!(taken.exists(), "a taken slot was evicted");
        assert!(!idle.exists(), "an idle slot was kept");
        assert!(root.path().join("review-lane-lint-0.lock").is_file());
        assert!(root.path().join("review-lane-lint-1.lock").is_file());
    }

    #[test]
    fn ios_retention_keeps_published_builds_while_the_consumer_is_queued() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
        fs::create_dir_all(slot.join("ios-measured")).unwrap();
        fs::write(slot.join("ios-measured/rust.tar.zst"), b"Rust tests").unwrap();
        fs::write(slot.join(".kithara-ios-build-retained"), b"").unwrap();
        let idle = build_dir(root.path(), "unrelated-0", 4096);

        let accounting = enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

        assert!(slot.join("ios-measured/rust.tar.zst").is_file());
        assert!(derived.join("suite.xctestrun").is_file());
        assert!(
            !idle.exists(),
            "unrelated stale builds must remain reclaimable"
        );
        assert!(accounting.protected_bytes.unwrap() > 0);
    }

    #[test]
    fn ios_retention_rechecks_publication_after_the_eviction_scan() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        let (candidates, _) = collect(&[root.path().to_path_buf()], &[], None).unwrap();
        fs::write(slot.join(".kithara-ios-build-retained"), b"").unwrap();

        for entry in candidates {
            assert_eq!(evict(&entry).unwrap(), 0);
        }

        assert!(slot.is_dir());
        assert!(derived.is_dir());
    }

    #[test]
    fn ios_retention_expires_with_the_producer_artifacts() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
        let marker = File::create(slot.join(".kithara-ios-build-retained")).unwrap();
        marker.set_modified(UNIX_EPOCH).unwrap();

        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

        assert!(!slot.exists());
        assert!(!derived.exists());
    }

    #[test]
    fn ios_retention_releases_a_successfully_consumed_build() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
        retain_ios_build(&slot).unwrap();
        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
        assert!(slot.exists(), "unconsumed builds must survive reclamation");
        assert!(derived.exists());

        release_ios_build(&slot).unwrap();
        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

        assert!(!slot.exists());
        assert!(!derived.exists());
    }

    #[test]
    fn ios_retention_refuses_an_unsupported_marker_type() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        fs::create_dir(slot.join(".kithara-ios-build-retained")).unwrap();

        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
        assert!(
            slot.exists(),
            "a malformed retention marker is kept, and it does not fail the pass"
        );
        let entry = entry(slot.to_str().unwrap(), 4096, 0);
        assert!(evict(&entry).is_err());
        assert!(slot.exists());
    }

    fn publish_ios_build(slot: &Path, published: SystemTime) {
        File::create(slot.join(consts::IOS_BUILD_RETENTION_MARKER))
            .unwrap()
            .set_modified(published)
            .unwrap();
    }

    fn date_lease(dir: &Path, when: SystemTime) {
        File::create(dir.join(lease::FILE))
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// Idle caches are older or newer than a published build; the shortfall
    /// spends them first, and a shortfall they cover leaves the build queued.
    #[test]
    fn ordinary_reclaim_spends_stale_caches_before_a_retained_build() {
        let root = tempfile::tempdir().unwrap();
        let retained = build_dir(root.path(), "retained", 8192);
        let ordinary = build_dir(root.path(), "ordinary", 8192);
        let now = SystemTime::now();
        publish_ios_build(&retained, now - Duration::from_secs(60));
        date_lease(&retained, now - Duration::from_secs(50 * 60));
        date_lease(&ordinary, now - Duration::from_secs(60));

        reclaim_at_least(&[root.path().to_path_buf()], 1).unwrap();

        assert!(
            !ordinary.exists(),
            "an ordinary cache is spent before a retained build"
        );
        assert!(
            retained.join("debug/artifact").is_file(),
            "ordinary room that covers the shortfall leaves the queued build"
        );
    }

    #[test]
    fn emergency_reclaim_preserves_the_published_producer_to_consumer_handoff() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
        let producer = lease::hold(&slot).unwrap();
        retain_ios_build(&slot).unwrap();
        drop(producer);

        // A peer preflight reclaims after the producer exits, before the
        // consumer can acquire its preflight leases.
        reclaim_at_least(&[root.path().to_path_buf()], u64::MAX).unwrap();

        assert!(slot.join("debug/artifact").is_file());
        assert!(derived.join("suite.xctestrun").is_file());

        release_ios_build(&slot).unwrap();
        reclaim_at_least(&[root.path().to_path_buf()], u64::MAX).unwrap();
        assert!(!slot.exists());
        assert!(!derived.exists());
    }

    /// Expired handoffs are reclaimable; valid publications stay protected
    /// even when the ordinary caches leave the requested room uncovered.
    #[test]
    fn emergency_reclaim_removes_expired_handoffs_and_keeps_valid_ones() {
        let root = tempfile::tempdir().unwrap();
        let ordinary = build_dir(root.path(), "ordinary", 1024);
        let older = build_dir(root.path(), "z-older", 8192);
        let newer = build_dir(root.path(), "a-newer", 8192);
        let now = SystemTime::now();
        publish_ios_build(&older, now - consts::IOS_BUILD_RETENTION - consts::DAY);
        publish_ios_build(&newer, now - Duration::from_secs(60));
        date_lease(&older, now - Duration::from_secs(50 * 60));
        date_lease(&newer, now - Duration::from_secs(5 * 60));
        date_lease(&ordinary, now - Duration::from_secs(60 * 60));
        let ordinary_bytes = inspect_entry(ordinary.clone()).unwrap().0.size_bytes;
        assert!(ordinary_bytes > 1);

        reclaim_at_least(&[root.path().to_path_buf()], ordinary_bytes + 1).unwrap();

        assert!(!ordinary.exists(), "older idle caches are reclaimed first");
        assert!(
            !older.exists(),
            "the uncovered shortfall takes an expired handoff"
        );
        assert!(
            newer.join("debug/artifact").is_file(),
            "a valid handoff is never spent to cover the shortfall"
        );
    }

    #[test]
    fn emergency_reclaim_keeps_live_slot_locks_leases_heartbeats_and_cargo() {
        let root = tempfile::tempdir().unwrap();
        let slot_locked = build_dir(root.path(), "slot-locked", 4096);
        let leased = build_dir(root.path(), "leased", 4096);
        let beating = build_dir(root.path(), "beating", 4096);
        let cargo = build_dir(root.path(), "cargo", 4096);
        let victim = build_dir(root.path(), "victim", 4096);
        let published = SystemTime::now() - consts::IOS_BUILD_RETENTION - consts::DAY;
        for slot in [&slot_locked, &leased, &beating, &cargo, &victim] {
            publish_ios_build(slot, published);
        }
        let _slot = locked(&lock_beside(&slot_locked));
        let _lease = lease::hold(&leased).unwrap();
        fs::write(beating.join(lease::HEARTBEAT), b"").unwrap();
        let _cargo = locked(&cargo.join("debug").join(consts::CARGO_LOCK));

        reclaim_at_least(&[root.path().to_path_buf()], u64::MAX).unwrap();

        assert!(slot_locked.join("debug/artifact").is_file());
        assert!(leased.join("debug/artifact").is_file());
        assert!(beating.join("debug/artifact").is_file());
        assert!(cargo.join("debug/artifact").is_file());
        assert!(
            !victim.exists(),
            "an expired handoff nobody holds is reclaimable"
        );
    }

    #[test]
    fn emergency_reclaim_rechecks_live_protections_after_the_scan() {
        let published = SystemTime::now() - consts::IOS_BUILD_RETENTION - consts::DAY;
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, held) = inspect_entry(slot.clone()).unwrap();
        assert!(!held);
        let _owner = locked(&lock_beside(&slot));
        assert_eq!(evict(&entry).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, _) = inspect_entry(slot.clone()).unwrap();
        let _lease = lease::hold(&slot).unwrap();
        assert_eq!(evict(&entry).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, _) = inspect_entry(slot.clone()).unwrap();
        fs::write(slot.join(lease::HEARTBEAT), b"").unwrap();
        assert_eq!(evict(&entry).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, _) = inspect_entry(slot.clone()).unwrap();
        let _cargo = locked(&slot.join("debug").join(consts::CARGO_LOCK));
        assert_eq!(evict(&entry).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
        publish_ios_build(&slot, published);
        let (entry, held) = inspect_entry(derived.clone()).unwrap();
        assert!(!held);
        let _owner = locked(&lock_beside(&slot));
        assert_eq!(evict(&entry).unwrap(), 0);
        assert!(derived.join("suite.xctestrun").is_file());
    }

    #[test]
    fn a_malformed_retention_marker_does_not_block_unrelated_roots() {
        let parent = tempfile::tempdir().unwrap();
        let bad = parent.path().join("bad-root");
        let idle_root = parent.path().join("idle-root");
        let slot = build_dir(&bad, "apple-ios-test-0", 4096);
        fs::create_dir(slot.join(consts::IOS_BUILD_RETENTION_MARKER)).unwrap();
        let idle = build_dir(&idle_root, "idle-0", 4096);
        let roots = [bad, idle_root.clone()];

        let (found, held) = inspect_entry(slot.clone()).unwrap();
        assert_eq!(found.path, slot);
        assert!(held, "an unreadable retention marker stays protected");

        enforce_budget(&roots, 0).unwrap();
        assert!(slot.exists(), "a malformed marker cannot be evicted");
        assert!(!idle.exists(), "an unrelated idle build is still cleaned");

        let idle = build_dir(&idle_root, "idle-1", 4096);
        reclaim_at_least(&roots, u64::MAX).unwrap();
        assert!(
            slot.exists(),
            "emergency reclaim cannot evict a malformed marker"
        );
        assert!(
            !idle.exists(),
            "emergency reclaim still cleans an unrelated idle build"
        );

        let entry = entry(slot.to_str().unwrap(), 4096, 0);
        assert!(evict(&entry).is_err());
        assert!(slot.exists());
    }

    #[test]
    fn ios_retention_expires_at_two_hours_by_marker_mtime() {
        let window = Duration::from_secs(2 * 60 * 60);
        assert_eq!(consts::IOS_BUILD_RETENTION, window);
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
        let now = SystemTime::now();
        publish_ios_build(&slot, now - window + Duration::from_secs(120));

        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
        assert!(
            slot.join("debug/artifact").is_file(),
            "a marker inside two hours keeps the published build"
        );
        assert!(derived.join("suite.xctestrun").is_file());

        publish_ios_build(&slot, now - window - Duration::from_secs(120));
        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
        assert!(!slot.exists(), "a marker past two hours is reclaimable");
        assert!(!derived.exists());
    }

    #[test]
    fn ios_retention_keeps_derived_data_created_after_the_slot_was_taken() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let _owner = locked(&lock_beside(&slot));
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();

        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

        assert!(derived.join("suite.xctestrun").is_file());
    }

    #[test]
    fn ios_retention_rechecks_the_slot_lock_before_removing_derived_data() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        let (entry, held) = inspect_entry(derived.clone()).unwrap();
        assert!(!held);
        let _owner = locked(&lock_beside(&slot));

        assert_eq!(evict(&entry).unwrap(), 0);
        assert!(derived.is_dir());
    }

    /// Unleased builds (unleased lanes or xtask bootstraps) are held by Cargo
    /// while running. Cargo's lock sits in each built profile, with or without
    /// a target triple.
    #[test]
    fn a_build_cargo_is_running_in_survives_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let unleased = build_dir(root.path(), "lane-unleased", 4096);
        let bootstrap = root.path().join("target-macos-aarch64-local");
        let triple = bootstrap.join("aarch64-apple-darwin/debug");
        fs::create_dir_all(&triple).unwrap();
        let idle = build_dir(root.path(), "lane-idle", 4096);
        let _unleased = locked(&unleased.join("debug/.cargo-lock"));
        let _bootstrap = locked(&triple.join(".cargo-lock"));
        drop(locked(&idle.join("debug/.cargo-lock")));

        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

        assert!(unleased.exists(), "a build Cargo runs in was evicted");
        assert!(
            bootstrap.exists(),
            "a triple build Cargo runs in was evicted"
        );
        assert!(!idle.exists(), "a build Cargo left was kept");
    }

    /// `production/main`'s executor slots lease the build inside them, one
    /// level down. That lease dates the slot, so the slot used last goes last.
    #[cfg(unix)]
    #[test]
    fn a_lease_one_level_down_dates_its_entry() {
        let root = tempfile::tempdir().unwrap();
        let recent = build_dir(root.path(), "a-recent", 4096);
        let stale = build_dir(root.path(), "b-stale", 4096);
        for (slot, age) in [(&recent, 20), (&stale, 10)] {
            drop(lease::hold(&slot.join("cargo")).unwrap());
            File::options()
                .write(true)
                .open(slot.join("cargo").join(lease::FILE))
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(age))
                .unwrap();
        }

        enforce_budget(&[root.path().to_path_buf()], occupied(root.path()) - 1).unwrap();

        assert!(recent.exists(), "the slot used last was evicted");
        assert!(!stale.exists(), "the slot used first was kept");
    }

    /// A lease one level down that a job holds keeps its entry.
    #[test]
    fn a_lease_held_one_level_down_keeps_its_entry() {
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "review-lane-lint-0", 4096);
        let _lease = lease::hold(&slot.join("cargo")).unwrap();

        enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

        assert!(slot.exists(), "a slot a job builds in was evicted");
    }

    /// The same tree without a holder. The guard must not treat a leftover
    /// directory as held, or nothing is ever reclaimed.
    #[test]
    fn an_unheld_lease_leaves_its_entry_evictable() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("lint");
        drop(lease::hold(&build).expect("claim and release"));

        let contents = candidate_entries(root.path(), &[], None).unwrap();

        assert!(
            contents.held.is_empty(),
            "an abandoned lease kept its entry"
        );
        assert!(contents.entries.iter().any(|entry| entry.path == build));
    }

    #[cfg(unix)]
    #[test]
    fn using_an_old_cache_refreshes_its_eviction_order() {
        let root = tempfile::tempdir().unwrap();
        let used = root.path().join("old-but-used");
        let idle = root.path().join("newer-but-idle");
        fs::create_dir_all(&idle).unwrap();
        drop(lease::hold(&idle).unwrap());
        drop(lease::hold(&used).unwrap());
        for (dir, age) in [(&used, 10), (&idle, 20)] {
            File::options()
                .write(true)
                .open(dir.join(lease::FILE))
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(age))
                .unwrap();
        }

        drop(lease::hold(&used).unwrap());

        let contents = candidate_entries(root.path(), &[], None).unwrap();
        let date = |path: &Path| {
            contents
                .entries
                .iter()
                .find(|entry| entry.path == path)
                .map(|entry| entry.used)
                .unwrap()
        };
        assert!(date(&used) > date(&idle));
    }

    #[test]
    fn a_long_job_finishing_last_keeps_its_cache_over_a_later_short_job() {
        for lease_dir in [".", "cargo"] {
            let root = tempfile::tempdir().unwrap();
            let long = build_dir(root.path(), "long", 4096);
            let short = build_dir(root.path(), "short", 4096);
            let running = lease::hold(&long.join(lease_dir)).unwrap();
            let long_mark = File::options()
                .write(true)
                .open(long.join(lease_dir).join(lease::FILE))
                .unwrap();
            let long_started = UNIX_EPOCH + Duration::from_secs(10);
            long_mark.set_modified(long_started).unwrap();
            drop(lease::hold(&short.join(lease_dir)).unwrap());
            let short_mark = File::options()
                .write(true)
                .open(short.join(lease_dir).join(lease::FILE))
                .unwrap();
            let short_finished = UNIX_EPOCH + Duration::from_secs(20);
            short_mark.set_modified(short_finished).unwrap();
            assert_eq!(
                long_mark.metadata().unwrap().modified().unwrap(),
                long_started
            );
            assert_eq!(
                short_mark.metadata().unwrap().modified().unwrap(),
                short_finished
            );
            assert!(lease::evict(&long.join(lease_dir)).unwrap().is_none());

            drop(running);

            let contents = candidate_entries(root.path(), &[], None).unwrap();
            assert!(contents.held.is_empty());
            assert_eq!(contents.entries.len(), 2);
            assert_eq!(
                fs::metadata(long.join("debug/artifact")).unwrap().len(),
                fs::metadata(short.join("debug/artifact")).unwrap().len()
            );
            enforce_budget(&[root.path().to_path_buf()], occupied(root.path()) - 1).unwrap();

            assert!(long.exists(), "the job finishing last lost its cache");
            assert!(!short.exists(), "the earlier completed cache survived");
        }
    }

    /// Only a job's lease dates an entry. Unleased directories come from old
    /// layouts, so they evict before any used lane directory despite recent
    /// writes.
    #[test]
    fn an_entry_no_job_ever_leased_goes_before_any_leased_one() {
        let root = tempfile::tempdir().unwrap();
        let leased = root.path().join("lint");
        let legacy = root.path().join("debug");
        drop(lease::hold(&leased).unwrap());
        File::options()
            .write(true)
            .open(leased.join(lease::FILE))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(10))
            .unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("artifact"), b"built just now").unwrap();

        let contents = candidate_entries(root.path(), &[], None).unwrap();

        let date = |path: &Path| {
            contents
                .entries
                .iter()
                .find(|entry| entry.path == path)
                .map(|entry| entry.used)
                .unwrap()
        };
        assert!(date(&legacy) < date(&leased));
        assert!(
            !legacy.join(lease::FILE).exists(),
            "the scan leased a directory it only looked at"
        );
    }

    /// A job inside a VM leases its build directory where the host cannot see
    /// the lock. Its heartbeat tells the host evictor that the job is alive.
    #[test]
    fn a_fresh_heartbeat_inside_an_entry_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let lane = root.path().join("lint");
        fs::create_dir_all(&lane).unwrap();
        fs::write(lane.join(lease::HEARTBEAT), b"").unwrap();

        let contents = candidate_entries(root.path(), &[], None).unwrap();

        assert!(
            contents.held.iter().any(|entry| entry.path == lane),
            "the directory a VM job beats into was not charged as live"
        );
        assert!(
            contents.entries.is_empty(),
            "the directory a VM job beats into was offered for eviction"
        );
    }

    /// A job that died in its virtual machine stops beating.
    #[test]
    fn a_stale_heartbeat_leaves_its_entry_evictable() {
        let root = tempfile::tempdir().unwrap();
        let lane = root.path().join("lint");
        fs::create_dir_all(&lane).unwrap();
        File::create(lane.join(lease::HEARTBEAT))
            .unwrap()
            .set_times(FileTimes::new().set_modified(
                SystemTime::now() - consts::HEARTBEAT_MAX_AGE - Duration::from_secs(1),
            ))
            .unwrap();

        let contents = candidate_entries(root.path(), &[], None).unwrap();

        assert!(contents.entries.iter().any(|entry| entry.path == lane));
    }

    #[test]
    fn under_budget_deletes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let lint = build_dir(root.path(), "lint", 4096);
        let usdt = build_dir(root.path(), "usdt", 4096);

        enforce_budget(&[root.path().to_path_buf()], occupied(root.path())).unwrap();

        assert!(lint.exists());
        assert!(usdt.exists());
    }

    #[test]
    fn over_budget_deletes_oldest_first() {
        let entries = vec![
            entry("newest", 10, 3),
            entry("oldest", 10, 1),
            entry("middle", 10, 2),
        ];
        let paths = evicted(eviction_order(entries));

        assert_eq!(paths, ["oldest", "middle", "newest"].map(PathBuf::from));
    }

    #[test]
    fn deletion_stops_as_soon_as_the_budget_is_met() {
        let root = tempfile::tempdir().unwrap();
        let oldest = build_dir(root.path(), "a-oldest", 4096);
        let newest = build_dir(root.path(), "b-newest", 4096);

        enforce_budget(&[root.path().to_path_buf()], occupied(root.path()) - 1).unwrap();

        assert!(!oldest.exists());
        assert!(newest.exists());
    }

    #[test]
    fn equal_timestamps_break_ties_by_path() {
        let entries = vec![entry("b", 1, 1), entry("a", 1, 1)];
        let paths = evicted(eviction_order(entries));

        assert_eq!(paths, ["a", "b"].map(PathBuf::from));
    }

    #[test]
    fn a_cargo_home_inside_a_build_root_is_never_evicted() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let sources = target.join(".kithara-ci/review/linux-x86_64/cargo/registry/src");
        fs::create_dir_all(&sources).unwrap();
        fs::write(sources.join("lib.rs"), vec![0_u8; 100_000]).unwrap();
        let lane = build_dir(&target, "lint", 100_000);

        enforce_budget(std::slice::from_ref(&target), 0).unwrap();

        assert!(sources.join("lib.rs").is_file());
        assert!(!lane.exists());
    }

    /// Each checkout under the budget while the host they share is out of room
    /// is the state that produced `bytes_freed=0` on every pass for hours.
    #[test]
    fn the_budget_is_a_ceiling_over_every_root_together() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("one");
        let second = root.path().join("two");
        build_dir(&first, "lint", 100_000);
        build_dir(&second, "lint", 100_000);
        let budget = 150_000;
        assert!(occupied(&first) < budget, "each root is under the budget");

        enforce_budget(&[first.clone(), second.clone()], budget).unwrap();

        assert!(occupied(&first) + occupied(&second) <= budget);
    }

    /// The refused job's state, invisible to the ceiling. Caches sit under the
    /// ceiling, so `enforce_budget` frees nothing while checkouts, toolchains,
    /// and guests fill the volume. That refused a job for 1 GB beside 15.7 GB
    /// of cache.
    #[test]
    fn a_shortfall_is_reclaimed_even_though_the_caches_are_under_the_ceiling() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("one");
        let second = root.path().join("two");
        build_dir(&first, "lint", 100_000);
        build_dir(&second, "lint", 100_000);
        let roots = [first.clone(), second.clone()];
        let before = occupied(&first) + occupied(&second);
        enforce_budget(&roots, before * 2).unwrap();
        assert_eq!(
            occupied(&first) + occupied(&second),
            before,
            "under the ceiling the hourly pass has nothing to do"
        );
        let shortfall = before / 4;

        reclaim_at_least(&roots, shortfall).unwrap();

        let left = occupied(&first) + occupied(&second);
        assert!(
            before - left >= shortfall,
            "the shortfall of {shortfall} must be freed, {left} bytes left of {before}"
        );
        assert!(
            left > 0,
            "only the shortfall is owed; the rest of the cache is worth keeping"
        );
    }

    /// Ceiling behavior with one live and one idle entry: the live entry stays
    /// and counts against the budget, so the idle entry is evicted.
    #[test]
    fn the_directory_a_lane_runs_from_survives_and_the_idle_one_pays() {
        let root = tempfile::tempdir().unwrap();
        let running = build_dir(root.path(), "lint", 400_000);
        let idle = build_dir(root.path(), "usdt", 400_000);
        let lane = lease::hold(&running).expect("the lane claims what it builds");

        let budget = occupied(root.path())
            + total_bytes(&candidate_entries(root.path(), &[], None).unwrap().held);
        enforce_budget(&[root.path().to_path_buf()], budget - 1).unwrap();

        assert!(
            running.join("debug/artifact").exists(),
            "the directory a lane is executing from must survive the ceiling"
        );
        assert!(
            !idle.exists(),
            "the live directory is charged against the ceiling, so the idle one is evicted"
        );
        drop(lane);
    }

    /// The scan only reads; a job that leases an entry the scan offered keeps
    /// it.
    #[test]
    fn an_entry_a_job_leases_after_the_scan_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let lane = build_dir(root.path(), "lint", 1);
        let scanned = candidate_entries(root.path(), &[], None).unwrap().entries;

        let job = lease::hold(&lane).unwrap();

        assert_eq!(evict(&scanned[0]).unwrap(), 0);
        assert!(lane.join("debug/artifact").exists());
        drop(job);
    }

    #[test]
    fn a_late_lease_does_not_leave_the_budget_unpaid() {
        let root = tempfile::tempdir().unwrap();
        let oldest = build_dir(root.path(), "a-oldest", 4096);
        let idle = build_dir(root.path(), "b-idle", 4096);
        let (candidates, held) = collect(&[root.path().to_path_buf()], &[], None).unwrap();
        let held_bytes = total_bytes(&held);
        assert_eq!(held_bytes, 0);
        assert_eq!(candidates.len(), 2);
        assert!(
            candidates
                .iter()
                .all(|entry| entry.size_bytes > 0 && entry.used == UNIX_EPOCH)
        );
        assert!(oldest < idle);
        let budget = total_bytes(&candidates) - 1;

        let _job = lease::hold(&oldest).unwrap();
        assert!(lease::evict(&oldest).unwrap().is_none());

        evict_to_budget(candidates, held_bytes, budget);

        assert!(oldest.join("debug/artifact").is_file());
        assert!(
            !idle.exists(),
            "the next idle candidate must pay the shortfall"
        );
    }

    /// An evicted entry is moved aside before it is removed, and nothing of
    /// either is left.
    #[test]
    fn an_evicted_entry_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        build_dir(root.path(), "lint", 1);
        let scanned = candidate_entries(root.path(), &[], None).unwrap().entries;

        assert!(evict(&scanned[0]).unwrap() > 0);

        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    /// An eviction moves an entry aside before it deletes it. One that died
    /// midway leaves the moved directory behind, and no job ever builds there
    /// to make it a candidate.
    #[test]
    fn what_an_interrupted_eviction_left_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join(".evicting-lint-1");
        fs::create_dir_all(left.join("debug")).unwrap();
        fs::write(left.join("debug/artifact"), b"half removed").unwrap();
        fs::write(left.join(lease::FILE), b"").unwrap();

        enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();

        assert!(!left.exists());
    }

    /// A directory a pass cannot remove - for example, read-only files - is
    /// isolated. Later passes still evict other entries, so one stuck directory
    /// cannot block the budget or starve jobs.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_removed_holds_back_no_other() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let roots = [root.path().to_path_buf()];
        let stuck = build_dir(root.path(), "stuck", 1);
        let sealed = stuck.join("debug").join("sealed");
        fs::create_dir_all(&sealed).unwrap();
        fs::write(sealed.join("artifact"), b"kept").unwrap();
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555)).unwrap();
        // Leased, so it goes after the stuck one, which no job ever leased.
        let lint = build_dir(root.path(), "lint", 1);
        drop(lease::hold(&lint).unwrap());

        enforce_budget(&roots, 0).unwrap();
        let usdt = build_dir(root.path(), "usdt", 1);
        enforce_budget(&roots, 0).unwrap();

        assert!(!lint.exists(), "{} outlived the pass", lint.display());
        assert!(!usdt.exists(), "{} outlived the pass", usdt.display());
        for left in fs::read_dir(root.path()).unwrap() {
            let sealed = left.unwrap().path().join("debug").join("sealed");
            if sealed.exists() {
                fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    /// The eviction that moved this entry aside is still removing it.
    #[test]
    fn what_another_eviction_is_removing_is_left_to_it() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join(".evicting-lint-1");
        fs::create_dir_all(left.join("debug")).unwrap();
        let removing = lease::evict(&left).unwrap().expect("nobody holds it");

        enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();

        assert!(left.join("debug").exists());
        drop(removing);
    }

    /// The roots are what an executor names beside each checkout; the
    /// checkouts themselves, and the trees inside them, are never read.
    #[cfg(unix)]
    #[test]
    fn the_build_roots_are_the_directories_beside_the_checkouts() {
        let root = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for slot in ["runner-a/0", "runner-b/1"] {
            let checkout = root.path().join(slot).join("disrupt/kithara");
            fs::create_dir_all(checkout.join("target/debug")).unwrap();
            fs::write(checkout.join("Cargo.toml"), b"").unwrap();
            let build_root = checkout.with_file_name("kithara.target");
            build_dir(&build_root, "lint", 1);
            expected.push(build_root);
        }
        std::os::unix::fs::symlink("lint", expected[0].join(consts::BUILD_ALIAS)).unwrap();
        build_dir(&expected[1], consts::XTASK_BUILD, 1);
        fs::create_dir_all(root.path().join("runner-c/0/disrupt/unrelated/debug")).unwrap();

        assert_eq!(
            build_roots(root.path())
                .unwrap()
                .iter()
                .map(|root| root.path.clone())
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// The hidden build root beside a GitLab checkout. Until this layout
    /// merges, `production/main` walks non-hidden build dirs and can fail on
    /// vanished names mid-build. The budget still finds the hidden root.
    #[cfg(unix)]
    #[test]
    fn a_gitlab_jobs_build_root_is_hidden_beside_its_checkout_and_budgeted() {
        let workspace = crate::testing::workspace::root();
        let common: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            &fs::read_to_string(workspace.join(".gitlab/ci/common.yml")).unwrap(),
        )
        .unwrap();
        let told = common[".builds-beside-checkout"]["variables"]["CARGO_TARGET_DIR"]
            .as_str()
            .expect("a GitLab job is told a build root");
        let builds = tempfile::tempdir().unwrap();
        let checkout = builds.path().join("runner/0/disrupt/kithara");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("Cargo.toml"), b"").unwrap();
        let root = PathBuf::from(
            told.replace("${CI_PROJECT_DIR}", checkout.to_str().unwrap())
                .replace("${CI_PROJECT_NAME}", "kithara"),
        );
        build_dir(&root, "lint", 1);
        std::os::unix::fs::symlink("lint", root.join(consts::BUILD_ALIAS)).unwrap();
        let root = fs::canonicalize(&root).unwrap();

        assert_eq!(root.parent(), fs::canonicalize(&checkout).unwrap().parent());
        assert!(is_hidden(&root), "{} is not hidden", root.display());
        let found: Vec<PathBuf> = build_roots(builds.path())
            .unwrap()
            .iter()
            .map(|found| fs::canonicalize(found).unwrap())
            .collect();
        assert_eq!(found, [root]);
    }

    /// A build alias is a link `ci lane` points at the lane's own directory
    /// once it knows the lane. Leased through before that, it claimed the last
    /// lane's directory for this job, or became a directory where the link
    /// belongs.
    #[test]
    fn a_build_alias_is_not_leased_through() {
        let root = tempfile::tempdir().unwrap();
        let alias = root.path().join(consts::BUILD_ALIAS);
        let checkout = git_checkout(&[]);
        let told = alias.clone().into_os_string();

        let held = hold_target(checkout.path(), &|name| {
            (name == "CARGO_TARGET_DIR").then(|| told.clone())
        })
        .unwrap();

        assert!(held.is_none());
        assert!(
            fs::symlink_metadata(&alias).is_err(),
            "nothing stands where the alias goes"
        );
    }

    /// A job with its own build directory beside the lane alias claims it like
    /// a lane. Otherwise it builds against stale checkout stamps from the last
    /// lane.
    #[cfg(unix)]
    #[test]
    fn a_ci_job_claims_the_directory_it_names_beside_the_alias() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("lint", root.path().join(consts::BUILD_ALIAS)).unwrap();
        let named = root.path().join("network");
        let checkout = git_checkout(&[("src/lib.rs", "")]);
        let told = named.clone().into_os_string();

        let held = hold_target(checkout.path(), &|name| match name {
            "CARGO_TARGET_DIR" => Some(told.clone()),
            "CI" => Some(OsString::from("true")),
            _ => None,
        })
        .unwrap();

        assert!(held.is_some());
        assert!(
            named.join(consts::SOURCES_RECORD).is_file(),
            "the job built in its directory without claiming it"
        );
    }

    /// A sweep runs over a live cache, so listed names can vanish mid-read.
    /// Treating that as fatal aborted sweeps, skipped budget enforcement, and
    /// let the disk grow.
    #[test]
    fn an_entry_a_live_build_removed_mid_sweep_is_skipped() {
        let gone = still_there::<()>(Err(io::Error::from(io::ErrorKind::NotFound)))
            .expect("a vanished entry is not a failure");
        assert!(gone.is_none(), "a vanished entry is counted as nothing");

        let refused = still_there::<()>(Err(io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(
            refused.is_err(),
            "a cache this sweep cannot read is a real failure, not a race"
        );

        let directory = tempfile::tempdir().expect("temporary directory");
        let present = still_there(fs::symlink_metadata(directory.path()))
            .expect("reading an entry that is there")
            .expect("an entry that is there is measured");
        assert!(present.file_type().is_dir());
    }

    #[test]
    fn an_idle_ci_target_collects_superseded_cargo_units() {
        use std::process::Command;

        let checkout = git_checkout(&[
            (
                "Cargo.toml",
                "[package]\nname = \"target_gc\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n[lib]\npath = \"lib.rs\"\n",
            ),
            ("lib.rs", "pub fn value() -> u8 { 7 }\n"),
        ]);
        let target = tempfile::tempdir().unwrap();
        let compile = |debug: &str| {
            let output = Command::new("cargo")
                .args(["check", "--offline", "--lib", "--target-dir"])
                .arg(target.path())
                .current_dir(checkout.path())
                .env("RUSTC_WRAPPER", "")
                .env("RUSTC_WORKSPACE_WRAPPER", "")
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .env("RUSTFLAGS", format!("-Cdebuginfo={debug}"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        compile("0");
        let debug_dir = target.path().join("debug");
        let artifacts = || {
            let mut found = Vec::new();
            let legacy_deps = debug_dir.join("deps");
            if legacy_deps.is_dir() {
                for entry in fs::read_dir(&legacy_deps).unwrap() {
                    let path = entry.unwrap().path();
                    if path.extension() == Some(OsStr::new("rmeta")) {
                        found.push(path);
                    }
                }
            }
            let unit_pkg = debug_dir.join("build/target_gc");
            if unit_pkg.is_dir() {
                for unit in fs::read_dir(&unit_pkg).unwrap() {
                    let out = unit.unwrap().path().join("out");
                    if out.is_dir() {
                        for entry in fs::read_dir(&out).unwrap() {
                            let path = entry.unwrap().path();
                            if path.extension() == Some(OsStr::new("rmeta")) {
                                found.push(path);
                            }
                        }
                    }
                }
            }
            found
        };
        let old = artifacts();
        assert_eq!(old.len(), 1, "one fixture library was compiled");
        let old_time = SystemTime::now() - consts::GARBAGE_WINDOW * 2;
        let age_dir = |dir: &Path| {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    File::open(path).unwrap().set_modified(old_time).unwrap();
                }
            }
        };
        let legacy_fp = debug_dir.join(".fingerprint");
        if legacy_fp.is_dir() {
            for unit in fs::read_dir(&legacy_fp).unwrap() {
                age_dir(&unit.unwrap().path());
            }
        }
        let unit_pkg = debug_dir.join("build/target_gc");
        if unit_pkg.is_dir() {
            for unit in fs::read_dir(&unit_pkg).unwrap() {
                let fp = unit.unwrap().path().join("fingerprint");
                if fp.is_dir() {
                    age_dir(&fp);
                }
            }
        }
        compile("1");
        let current: Vec<_> = artifacts()
            .into_iter()
            .filter(|path| !old.contains(path))
            .collect();
        assert_eq!(
            current.len(),
            1,
            "the second configuration has its own artifact"
        );
        let _held = hold_target(checkout.path(), &|name| match name {
            "CARGO_TARGET_DIR" => Some(target.path().as_os_str().to_owned()),
            "CI" => Some(OsString::from("true")),
            _ => None,
        })
        .unwrap();
        assert!(
            old.iter().all(|path| !path.exists()),
            "superseded Cargo outputs still occupy the CI target"
        );
        assert!(
            current.iter().all(|path| path.is_file()),
            "the current build must remain reusable"
        );
    }

    #[test]
    fn a_nested_ci_target_keeps_the_active_holders_scratch() {
        let checkout = git_checkout(&[("Cargo.toml", "")]);
        let target = tempfile::tempdir().unwrap();
        let scratch = target.path().join(consts::BUILD_SCRATCH).join("in-use");
        fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        fs::write(&scratch, b"active fixture").unwrap();
        let first = lease::hold(target.path()).unwrap();
        let second = hold_target(checkout.path(), &|name| match name {
            "CARGO_TARGET_DIR" => Some(target.path().as_os_str().to_owned()),
            "CI" => Some(OsString::from("true")),
            _ => None,
        })
        .unwrap();
        assert_eq!(fs::read(&scratch).unwrap(), b"active fixture");
        assert!(lease::evict(target.path()).unwrap().is_none());
        drop((first, second));
        assert!(lease::evict(target.path()).unwrap().is_some());
    }

    #[test]
    fn a_local_target_keeps_its_scratch() {
        let checkout = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let scratch = target.path().join(consts::BUILD_SCRATCH).join("local");
        fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        fs::write(&scratch, b"local work").unwrap();
        let _held = hold_target(checkout.path(), &|name| {
            (name == "CARGO_TARGET_DIR").then(|| target.path().as_os_str().to_owned())
        })
        .unwrap();
        assert_eq!(fs::read(&scratch).unwrap(), b"local work");
    }

    #[test]
    fn ci_collection_refuses_a_filesystem_root_before_collecting() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .last()
            .unwrap();
        let error = collection_directory(root).unwrap_err();
        assert!(error.to_string().contains("filesystem root"), "{error:#}");
    }

    #[test]
    fn apple_derived_data_beside_names_slot_sibling_and_skips_roots() {
        assert_eq!(
            apple_derived_data_beside(Path::new("/cache/.kithara.target/apple-ios-0")),
            Some(PathBuf::from(
                "/cache/.kithara.target/apple-ios-0.apple-derived-data"
            ))
        );
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .last()
            .unwrap();
        assert!(apple_derived_data_beside(root).is_none());
    }

    #[test]
    fn alias_retirement_keeps_cargo_heartbeats_and_descendant_leases() {
        #[derive(Clone, Copy, Debug)]
        enum Holder {
            Cargo,
            Heartbeat,
            DescendantLease,
        }
        for holder in [Holder::Cargo, Holder::Heartbeat, Holder::DescendantLease] {
            let root = tempfile::tempdir().unwrap();
            let alias = build_dir(root.path(), consts::BUILD_ALIAS, 128);
            let (_cargo, _descendant) = match holder {
                Holder::Cargo => (
                    Some(locked(&alias.join("debug").join(consts::CARGO_LOCK))),
                    None,
                ),
                Holder::Heartbeat => {
                    fs::write(alias.join(lease::HEARTBEAT), "").unwrap();
                    (None, None)
                }
                Holder::DescendantLease => (None, Some(lease::hold(&alias.join("debug")).unwrap())),
            };

            assert!(retire_alias(&alias).is_err(), "{holder:?}");
            assert_eq!(
                fs::read(alias.join("debug/artifact")).unwrap(),
                vec![0; 128]
            );
            assert!(
                fs::read_dir(root.path())
                    .unwrap()
                    .all(|entry| !path_evicting(&entry.unwrap().path()))
            );
        }
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    mod unsupported {
        use super::*;

        #[test]
        fn native_mount_identity_is_unsupported_without_creating_a_lease() {
            let root = tempfile::tempdir().unwrap();
            let error = filesystem::mount_identity(root.path()).unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(!root.path().join(lease::FILE).exists());
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    mod mount_contracts {
        use super::*;

        struct Fixture {
            root: tempfile::TempDir,
            identity: Vec<u8>,
            foreign: Vec<PathBuf>,
        }

        impl Fixture {
            fn new() -> Self {
                let root = tempfile::tempdir().unwrap();
                let identity = filesystem::mount_identity(root.path()).unwrap();
                Self {
                    root,
                    identity,
                    foreign: Vec::new(),
                }
            }

            fn probe(&self, path: &Path) -> io::Result<Vec<u8>> {
                let path = fs::canonicalize(path)?;
                let mut identity = self.identity.clone();
                if self.foreign.iter().any(|root| path.starts_with(root)) {
                    identity.push(1);
                }
                Ok(identity)
            }

            fn target(&self, relative: &str) -> PathBuf {
                let target = build_dir(self.root.path(), relative, 128);
                fs::write(target.join(".rustc_info.json"), "{}").unwrap();
                fs::write(target.join(lease::FILE), "").unwrap();
                target
            }

            fn clean(&self, roots: &[BuildRoot], preserved: &[PathBuf]) {
                let probe = |path: &Path| self.probe(path);
                let (entries, _) = collect_using(roots, preserved, None, &probe).unwrap();
                for entry in entries {
                    evict_using(&entry, &probe).unwrap();
                }
            }
        }

        #[test]
        fn mount_contract_discovery_keeps_the_original_boundary_in_both_modes() {
            for grouped in [false, true] {
                let mut fixture = Fixture::new();
                let protected = fixture.target("bind/project/target");
                let neighbor = fixture.target("neighbor-target");
                fixture
                    .foreign
                    .push(fs::canonicalize(fixture.root.path().join("bind")).unwrap());
                let probe = |path: &Path| fixture.probe(path);

                let roots =
                    discover_build_roots_using(fixture.root.path(), grouped, &probe).unwrap();
                assert_eq!(roots.len(), 1);
                assert_eq!(roots[0].path, neighbor);
                fixture.clean(&roots, &[]);

                assert!(!neighbor.exists());
                assert_eq!(
                    fs::read(protected.join("debug/artifact")).unwrap(),
                    vec![0; 128]
                );
            }
        }

        #[test]
        fn mount_contract_candidates_skip_builds_preserved_groups_and_leftovers() {
            let mut fixture = Fixture::new();
            let ordinary = fixture.target("bound-build");
            let preserved = fixture.target("bound-preserved/target");
            let leftover = fixture.target(".evicting-bound-1");
            let neighbor = fixture.target("neighbor");
            fixture.foreign = [
                ordinary.as_path(),
                preserved.parent().unwrap(),
                leftover.as_path(),
            ]
            .into_iter()
            .map(|path| fs::canonicalize(path).unwrap())
            .collect();
            let probe = |path: &Path| fixture.probe(path);
            let roots = [fixture
                .root
                .path()
                .to_path_buf()
                .resolve(&probe)
                .unwrap()
                .unwrap()];

            fixture.clean(&roots, &[preserved.clone()]);

            assert!(!neighbor.exists());
            for path in [ordinary, preserved, leftover] {
                assert_eq!(fs::read(path.join("debug/artifact")).unwrap(), vec![0; 128]);
            }
        }

        #[test]
        fn mount_contract_legacy_roots_do_not_authorize_derived_mounts() {
            for foreign in [
                consts::PREVIOUS_TARGET_SLOTS.to_owned(),
                format!("{}/lane", consts::PREVIOUS_TARGET_SLOTS),
                consts::PREVIOUS_BOOTSTRAP.to_owned(),
                format!("{}/review", consts::PREVIOUS_BOOTSTRAP),
            ] {
                let mut fixture = Fixture::new();
                let slot = fixture.target(&format!("{}/lane", consts::PREVIOUS_TARGET_SLOTS));
                let bootstrap =
                    fixture.target(&format!("{}/review/lane", consts::PREVIOUS_BOOTSTRAP));
                fixture
                    .foreign
                    .push(fs::canonicalize(fixture.root.path().join(&foreign)).unwrap());
                let probe = |path: &Path| fixture.probe(path);

                let roots = previous_build_roots_using(fixture.root.path(), &probe).unwrap();
                fixture.clean(&roots, &[]);

                if foreign.starts_with(consts::PREVIOUS_TARGET_SLOTS) {
                    assert!(slot.join("debug/artifact").is_file());
                    assert!(!bootstrap.exists());
                } else {
                    assert!(bootstrap.join("debug/artifact").is_file());
                    assert!(!slot.exists());
                }
            }
        }

        #[test]
        fn mount_contract_lane_cache_keeps_the_lanes_authority_across_a_bind() {
            let mut fixture = Fixture::new();
            let slot = fixture.target(&format!(
                "{}/{}/lane",
                consts::PREVIOUS_CACHE_ROOT,
                consts::PREVIOUS_TARGET_SLOTS
            ));
            let bootstrap = fixture.target(&format!(
                "{}/{}/review/lane",
                consts::PREVIOUS_CACHE_ROOT,
                consts::PREVIOUS_BOOTSTRAP
            ));
            let neighbor = fixture.target("neighbor");
            let cache = fixture.root.path().join(consts::PREVIOUS_CACHE_ROOT);
            assert!(filesystem::same_filesystem(fixture.root.path(), &cache).unwrap());
            fixture.foreign.push(fs::canonicalize(&cache).unwrap());
            let probe = |path: &Path| fixture.probe(path);

            let mut roots = previous_lane_build_roots_using(fixture.root.path(), &probe).unwrap();
            assert!(roots.is_empty());
            roots.push(
                fixture
                    .root
                    .path()
                    .to_path_buf()
                    .resolve(&probe)
                    .unwrap()
                    .unwrap(),
            );
            fixture.clean(&roots, &[]);

            assert!(!neighbor.exists());
            for path in [slot, bootstrap] {
                assert_eq!(fs::read(path.join("debug/artifact")).unwrap(), vec![0; 128]);
            }
        }

        #[test]
        fn mount_contract_boundary_change_blocks_rename_and_removal() {
            let mut fixture = Fixture::new();
            let target = fixture.target("parent/target");
            let probe = |path: &Path| fixture.probe(path);
            let roots = discover_build_roots_using(fixture.root.path(), false, &probe).unwrap();
            let (entries, _) = collect_using(&roots, &[], None, &probe).unwrap();
            let [entry] = entries.as_slice() else {
                panic!("one idle target")
            };
            fixture
                .foreign
                .push(fs::canonicalize(target.parent().unwrap()).unwrap());
            let changed = |path: &Path| fixture.probe(path);

            assert_eq!(evict_using(entry, &changed).unwrap(), 0);
            assert!(target.join("debug/artifact").is_file());
            let moved = aside(&target).unwrap();
            fs::rename(&target, &moved).unwrap();
            assert!(remove_aside(&moved, &entry.boundary, &changed).is_err());
            assert_eq!(
                fs::read(moved.join("debug/artifact")).unwrap(),
                vec![0; 128]
            );
        }

        #[test]
        fn mount_contract_an_explicit_mount_root_keeps_its_identity_and_directory() {
            let mut fixture = Fixture::new();
            let target = fixture.target("target");
            fixture
                .foreign
                .push(fs::canonicalize(fixture.root.path()).unwrap());
            let probe = |path: &Path| fixture.probe(path);
            let root = fixture
                .root
                .path()
                .to_path_buf()
                .resolve(&probe)
                .unwrap()
                .unwrap();
            assert_ne!(
                probe(fixture.root.path()).unwrap(),
                probe(fixture.root.path().parent().unwrap()).unwrap()
            );

            fixture.clean(&[root], &[]);

            assert!(!target.exists());
            assert!(fixture.root.path().is_dir());
        }

        #[test]
        fn mount_contract_unsupported_identity_never_authorizes_cleanup() {
            let fixture = Fixture::new();
            let target = fixture.target("target");
            let probe = |path: &Path| fixture.probe(path);
            let roots = discover_build_roots_using(fixture.root.path(), false, &probe).unwrap();
            let (entries, _) = collect_using(&roots, &[], None, &probe).unwrap();
            let unsupported =
                |_: &Path| Err(io::Error::new(io::ErrorKind::Unsupported, "no mount ID"));
            let error =
                discover_build_roots_using(fixture.root.path(), false, &unsupported).unwrap_err();

            assert!(
                error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::Unsupported)
            );
            for entry in entries {
                assert!(evict_using(&entry, &unsupported).is_err());
            }
            assert!(target.join("debug/artifact").is_file());
        }

        #[cfg(unix)]
        mod unix {
            use super::*;

            #[test]
            fn mount_contract_lane_cache_never_authorizes_a_symlink_destination() {
                let fixture = Fixture::new();
                let external = Fixture::new();
                let slot = external.target(&format!("{}/lane", consts::PREVIOUS_TARGET_SLOTS));
                let bootstrap =
                    external.target(&format!("{}/review/lane", consts::PREVIOUS_BOOTSTRAP));
                let cache = fixture.root.path().join(consts::PREVIOUS_CACHE_ROOT);
                std::os::unix::fs::symlink(external.root.path(), &cache).unwrap();
                let probe = |path: &Path| fixture.probe(path);

                let roots = previous_lane_build_roots_using(fixture.root.path(), &probe).unwrap();
                assert!(roots.is_empty());
                fixture.clean(&roots, &[]);

                assert!(
                    fs::symlink_metadata(cache)
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
                for path in [slot, bootstrap] {
                    assert_eq!(fs::read(path.join("debug/artifact")).unwrap(), vec![0; 128]);
                }
            }

            #[test]
            fn mount_contract_a_substituted_leftover_lease_is_not_ownership() {
                let fixture = Fixture::new();
                let target = fixture.target(".evicting-spoof-1");
                let sentinel = fixture.root.path().join("sentinel");
                fs::write(&sentinel, "keep").unwrap();
                fs::remove_file(target.join(lease::FILE)).unwrap();
                std::os::unix::fs::symlink(&sentinel, target.join(lease::FILE)).unwrap();
                let probe = |path: &Path| fixture.probe(path);
                let boundary = MountBoundary::capture(fixture.root.path(), &probe).unwrap();

                assert!(super::super::super::remove_leftover(&target, &boundary, &probe).is_err());
                assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
                assert!(target.join("debug/artifact").is_file());
            }
        }
    }

    #[test]
    fn mount_safety_rejects_a_bind_boundary_on_the_same_device() {
        let cache = tempfile::tempdir().unwrap();
        let build = build_dir(cache.path(), "build", 128);
        let mounted = build.join("debug/bind");
        fs::create_dir(&mounted).unwrap();
        let fixture = mounted.join("fixture");
        fs::write(&fixture, "keep").unwrap();
        assert!(filesystem::same_filesystem(&build, &mounted).unwrap());

        // The device is equal across a bind mount; the mount ID is not.
        let parent = (7_u64, 41_u64);
        let bind = (7_u64, 42_u64);
        let identity = |entry: &Path| {
            if entry.starts_with(&mounted) {
                bind
            } else {
                parent
            }
        };
        assert!(tree_matches(&build, &|entry| Ok(identity(entry).0 == parent.0)).unwrap());
        assert!(!tree_matches(&build, &|entry| Ok(identity(entry) == parent)).unwrap());
        assert_eq!(fs::read_to_string(fixture).unwrap(), "keep");
    }

    #[test]
    fn mount_safety_rejects_missing_identity_without_removing_files() {
        let cache = tempfile::tempdir().unwrap();
        let build = build_dir(cache.path(), "build", 128);
        let error = tree_matches(&build, &|_| {
            Err(io::Error::new(io::ErrorKind::Unsupported, "no mount ID"))
        })
        .unwrap_err();

        assert!(
            error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| { error.kind() == io::ErrorKind::Unsupported })
        );
        assert!(build.join("debug/artifact").is_file());
    }

    #[test]
    fn mount_safety_does_not_recurse_into_a_leftover_without_a_lease() {
        let cache = tempfile::tempdir().unwrap();
        let leftover = build_dir(cache.path(), ".evicting-build-1", 128);

        assert!(remove_leftover(&leftover).is_err());
        assert!(leftover.join("debug/artifact").is_file());
        assert!(!leftover.join(lease::FILE).exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod unix {
        use super::*;

        #[test]
        fn mount_safety_checks_real_mount_identity_without_deletion() {
            let cache = tempfile::tempdir().unwrap();
            let build = build_dir(cache.path(), "build", 128);

            assert!(tree_without_mounts(&build).unwrap());
            assert!(!tree_without_mounts(Path::new("/dev")).unwrap());
            assert!(build.join("debug/artifact").is_file());
        }

        #[test]
        fn admission_skips_builds_on_another_filesystem() {
            let cache = tempfile::tempdir().unwrap();
            let idle = build_dir(cache.path(), "idle", 4096);
            let volume = Path::new("/dev");
            assert_ne!(
                fs::metadata(volume).unwrap().dev(),
                fs::metadata(cache.path()).unwrap().dev(),
                "the device filesystem must differ from the cache filesystem"
            );

            let result = admit(
                volume,
                &[cache.path()],
                &|| explicit_roots(&[cache.path().to_path_buf()]),
                u64::MAX,
                Duration::ZERO,
            );

            assert!(result.is_err(), "no volume supplies u64::MAX bytes");
            assert!(idle.join("debug/artifact").is_file());
        }
    }

    #[test]
    fn configured_reclaim_dirs_cover_lane_and_named_admission() {
        for lane in [false, true] {
            let cache = tempfile::tempdir().unwrap();
            let target = cache.path().join("target");
            let slots = cache.path().join("slots");
            let extra_parent = tempfile::tempdir().unwrap();
            let extra = extra_parent.path().join("extra builds");
            let kache = cache.path().join("kache");
            fs::create_dir(&kache).unwrap();
            fs::write(kache.join("blob"), [0_u8; 4096]).unwrap();
            for path in [&target, &slots, &extra] {
                fs::create_dir(path).unwrap();
            }
            let idle = build_dir(&extra, "idle-0", 4096);
            fs::write(idle.join(".rustc_info.json"), "{}").unwrap();
            drop(lease::hold(&idle).unwrap());
            let active = build_dir(&extra, "active-0", 4096);
            fs::write(active.join(".rustc_info.json"), "{}").unwrap();
            let _held = lease::hold(&active).unwrap();
            let recognized = build_dir(&extra, "build", 4096);
            fs::write(recognized.join(".rustc_info.json"), "{}").unwrap();
            drop(lease::hold(&recognized).unwrap());
            let fixtures = extra.join("fixtures");
            fs::create_dir(&fixtures).unwrap();
            fs::write(fixtures.join("sample"), "fixture").unwrap();
            let source = extra.join("checkout");
            fs::create_dir_all(source.join("src")).unwrap();
            fs::write(source.join("Cargo.toml"), "[workspace]").unwrap();
            fs::write(source.join("source.rs"), "source").unwrap();
            let dirs = std::env::join_paths([&extra, &extra]).unwrap();
            let var = |name: &str| match name {
                "CI" => Some("true".into()),
                "CARGO_TARGET_DIR" => Some(target.as_os_str().to_owned()),
                consts::BUILD_SLOTS_ENV => Some(slots.as_os_str().to_owned()),
                "KITHARA_CI_RECLAIM_DIRS" => Some(dirs.clone()),
                consts::JOB_ROOM_BYTES_ENV => Some(u64::MAX.to_string().into()),
                consts::JOB_ROOM_WAIT_ENV => Some("0".into()),
                _ => None,
            };

            let result = if lane {
                admit_lane(&var)
            } else {
                admit_named_build(&target, &var)
            };
            let error = result.expect_err("no volume supplies u64::MAX bytes");
            assert!(format!("{error:#}").contains(&format!("{}=", kache.display())));
            assert!(
                !idle.exists(),
                "configured idle output must be reclaimed (lane={lane})"
            );
            assert!(active.join("debug/artifact").is_file());
            assert!(!recognized.exists(), "recognized build must be reclaimed");
            assert_eq!(
                fs::read_to_string(fixtures.join("sample")).unwrap(),
                "fixture"
            );
            assert!(source.join("src").is_dir());
            assert_eq!(
                fs::read_to_string(source.join("source.rs")).unwrap(),
                "source"
            );
        }
    }

    #[test]
    fn configured_reclaim_dirs_reject_unsafe_or_unavailable_paths() {
        let cache = tempfile::tempdir().unwrap();
        let file = cache.path().join("file");
        fs::write(&file, "keep").unwrap();
        let missing = cache.path().join("missing");
        let traversal = cache.path().join("child/..");
        let filesystem_root = cache.path().ancestors().last().unwrap();
        for path in [
            Path::new(""),
            Path::new("relative"),
            &file,
            &missing,
            &traversal,
            filesystem_root,
        ] {
            let error = configured_reclaim_dirs(
                &|name| (name == consts::RECLAIM_DIRS_ENV).then(|| path.as_os_str().to_owned()),
                &[],
            )
            .expect_err("unsafe search roots must fail before any reclaim");
            assert!(format!("{error:#}").contains(consts::RECLAIM_DIRS_ENV));
            assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        }
    }

    #[test]
    fn configured_reclaim_dirs_reject_overlapping_search_roots() {
        let cache = tempfile::tempdir().unwrap();
        let child = cache.path().join("child");
        fs::create_dir(&child).unwrap();
        for (paths, executor) in [
            (vec![cache.path(), &child], Vec::new()),
            (vec![cache.path()], vec![child.clone()]),
            (vec![&child], vec![cache.path().to_path_buf()]),
        ] {
            let dirs = std::env::join_paths(paths).unwrap();
            let error = configured_reclaim_dirs(
                &|name| (name == consts::RECLAIM_DIRS_ENV).then(|| dirs.clone()),
                &executor,
            )
            .expect_err("overlapping roots must not enter the eviction pass twice");
            assert!(format!("{error:#}").contains("overlap"));
        }
    }

    #[test]
    fn lane_admission_measures_the_slot_volume() {
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("bootstrap");
        let slots = cache.path().join("slots");
        let error = admit_lane(&|name| match name {
            "CI" => Some("true".into()),
            "CARGO_TARGET_DIR" => Some(root.as_os_str().to_owned()),
            consts::BUILD_SLOTS_ENV => Some(slots.as_os_str().to_owned()),
            consts::JOB_ROOM_BYTES_ENV => Some(u64::MAX.to_string().into()),
            consts::JOB_ROOM_WAIT_ENV => Some("0".into()),
            _ => None,
        })
        .expect_err("no volume supplies u64::MAX bytes");

        assert!(
            error
                .to_string()
                .starts_with(&format!("the volume holding {} ", slots.display())),
            "admission must measure the slots volume: {error:#}"
        );
    }
}
