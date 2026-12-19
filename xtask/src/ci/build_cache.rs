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

/// One build directory in a build root: a lane's, a stress run's, xtask's own.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CacheEntry {
    path: PathBuf,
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
pub(crate) fn enforce_budget(target_dirs: &[PathBuf], budget_bytes: u64) -> Result<Accounting> {
    enforce_budget_preserving(target_dirs, budget_bytes, &[])
}

/// Reclaim builds while retaining the owner's configured mount directories,
/// and account for what the budget owns as the pass found it.
///
/// Accounting runs before reclaim and records configured target, physical, and
/// logical bytes. Live-job bytes count against the ceiling as protected, not
/// reclaimable, so readers never mistake active data for free room.
pub(crate) fn enforce_budget_preserving(
    target_dirs: &[PathBuf],
    budget_bytes: u64,
    preserved_roots: &[PathBuf],
) -> Result<Accounting> {
    let (candidates, held) = collect(target_dirs, preserved_roots)?;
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
pub(crate) fn reclaim_at_least(target_dirs: &[PathBuf], bytes_needed: u64) -> Result<()> {
    let (candidates, held) = collect(target_dirs, &[])?;
    let held_bytes = total_bytes(&held);
    let keep = total_bytes(&candidates).saturating_sub(bytes_needed);
    let freed = evict_to_budget(candidates, held_bytes, keep.saturating_add(held_bytes));
    let shortfall = bytes_needed.saturating_sub(freed);
    if shortfall > 0 {
        let keep = held_bytes.saturating_sub(shortfall);
        evict_to_budget(held, 0, keep);
    }
    Ok(())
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
    roots: &dyn Fn() -> Result<Vec<PathBuf>>,
    required: u64,
    wait: Duration,
) -> Result<()> {
    if free_bytes(volume)? >= required {
        return Ok(());
    }
    let deadline = Instant::now() + wait;
    loop {
        let free = free_bytes(volume)?;
        let scanned_roots = reclaim_shortfall(&roots()?, searched, free, required)?;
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
    roots: &dyn Fn() -> Result<Vec<PathBuf>>,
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
    let mut roots = vec![root.clone(), slots];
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
        &root,
        &searched,
        &|| {
            let mut targets = roots.clone();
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

fn search_build_roots(directories: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for directory in directories {
        let found = build_roots(directory)?;
        if found.is_empty() {
            warn!(path = %directory.display(), "no recognized build caches in admission search directory");
        }
        roots.extend(found);
    }
    roots.sort();
    roots.dedup();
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
    roots: &[PathBuf],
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
    reclaim_at_least(roots, shortfall)?;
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
    target_dirs: &[PathBuf],
    preserved_roots: &[PathBuf],
) -> Result<(Vec<CacheEntry>, Vec<CacheEntry>)> {
    let mut target_dirs = target_dirs.to_vec();
    target_dirs.sort();
    let mut candidates = Vec::new();
    let mut held = Vec::new();
    for target_dir in &target_dirs {
        let contents = candidate_entries(target_dir, preserved_roots)?;
        let held_bytes = total_bytes(&contents.held);
        if held_bytes > 0 {
            info!(
                path = %target_dir.display(),
                held_bytes,
                "keeping live or retained build directories"
            );
        }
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
    let slot = cargo_slot(&entry.path);
    let _slot = match try_hold(&lock_beside(&slot))? {
        Hold::Busy => {
            info!(
                path = %entry.path.display(),
                "keeping the lane slot a job took after the scan"
            );
            return Ok(0);
        }
        Hold::Absent => None,
        Hold::Taken(lock) => Some(lock),
    };
    let Some(_eviction) = fence_entry(&entry.path)? else {
        return Ok(0);
    };
    if ios_build_is_retained(&slot)? {
        info!(
            path = %entry.path.display(),
            "keeping the published iOS build for its consumer"
        );
        return Ok(0);
    }
    let Some(_cargo) = hold_cargo_locks(&entry.path)? else {
        info!(
            path = %entry.path.display(),
            "keeping the build directory Cargo started building in after the scan"
        );
        return Ok(0);
    };
    if taken_below(&entry.path)? {
        info!(
            path = %entry.path.display(),
            "keeping the build directory a job took after the scan"
        );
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
    remove_aside(&aside)?;
    Ok(entry.size_bytes)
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
fn remove_aside(aside: &Path) -> Result<()> {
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
fn remove_leftover(aside: &Path) -> Result<()> {
    let lease_file = aside.join(lease::FILE);
    let file = match OpenOptions::new().read(true).write(true).open(&lease_file) {
        Ok(file) => file,
        // The lease goes last, so what is left is the empty directory, which
        // an eviction may be removing right now.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            still_there(fs::remove_dir_all(aside))
                .with_context(|| format!("removing build cache {}", aside.display()))?;
            return Ok(());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("opening {}", lease_file.display()));
        }
    };
    match FileLock::try_exclusive(file) {
        Ok(_eviction) => remove_aside(aside),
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

fn candidate_entries(target_dir: &Path, preserved_roots: &[PathBuf]) -> Result<CacheContents> {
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
    let preserves = |directory: &Path| {
        preserved_roots
            .iter()
            .any(|root| root.starts_with(directory))
    };
    if preserves(target_dir)
        && (lock_is_held(&target_dir.join(lease::FILE))
            || heartbeat_is_fresh(&target_dir.join(lease::HEARTBEAT)))
    {
        let (entry, _) = inspect_entry(target_dir.to_path_buf())?;
        return Ok(CacheContents {
            entries: Vec::new(),
            held: vec![entry],
        });
    }
    if !preserves(target_dir) && is_leased_cargo_target(target_dir) {
        let (entry, held) = inspect_entry(target_dir.to_path_buf())?;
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
        if preserves(&path) {
            let nested = candidate_entries(&path, preserved_roots)?;
            contents.entries.extend(nested.entries);
            contents.held.extend(nested.held);
            continue;
        }
        if path_evicting(&path) {
            // A leftover that cannot be removed is its own problem, as an
            // entry that cannot be evicted is.
            if let Err(error) = remove_leftover(&path) {
                warn!(path = %path.display(), "{error:#}; it waits for a later pass");
            }
            continue;
        }
        if is_hidden(&path) {
            continue;
        }
        let (entry, held) = inspect_entry(path)?;
        if held {
            contents.held.push(entry);
        } else {
            contents.entries.push(entry);
        }
    }
    Ok(contents)
}

fn inspect_entry(path: PathBuf) -> Result<(CacheEntry, bool)> {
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
pub(crate) fn build_roots(root: &Path) -> Result<Vec<PathBuf>> {
    let metadata = still_there(fs::symlink_metadata(root))
        .with_context(|| format!("reading CI workspace metadata for {}", root.display()))?;
    if !metadata.is_some_and(|metadata| metadata.file_type().is_dir()) {
        return Ok(Vec::new());
    }

    let mut pending = vec![root.to_path_buf()];
    let mut roots = Vec::new();
    while let Some(directory) = pending.pop() {
        if is_leased_cargo_target(&directory) {
            roots.push(directory);
            continue;
        }
        let checkout = directory.join("Cargo.toml").is_file();
        if !checkout && holds_a_build(&directory) {
            roots.push(directory);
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
    roots.sort();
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
pub(crate) fn budget_roots(workspaces: &Path, cache: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = build_roots(workspaces)?;
    roots.extend(previous_build_roots(cache)?);
    Ok(roots)
}

/// Build roots `production/main` keeps under its cache root while this host
/// serves it. Includes lane slots and one directory per xtask bootstrap trust.
pub(crate) fn previous_build_roots(cache: &Path) -> Result<Vec<PathBuf>> {
    let slots = cache.join(consts::PREVIOUS_TARGET_SLOTS);
    let mut roots: Vec<PathBuf> = slots.is_dir().then_some(slots).into_iter().collect();
    let bootstrap = cache.join(consts::PREVIOUS_BOOTSTRAP);
    let listing = match fs::read_dir(&bootstrap) {
        Ok(listing) => listing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(roots),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", bootstrap.display()));
        }
    };
    for entry in listing {
        let entry = entry.with_context(|| format!("reading {}", bootstrap.display()))?;
        if CacheTrust::ALL
            .iter()
            .any(|trust| entry.file_name() == trust.as_str())
            && entry.file_type()?.is_dir()
        {
            roots.push(entry.path());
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
mod tests;
