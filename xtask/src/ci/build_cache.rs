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
    build_dir::{Claim, claim_beside_alias},
    capacity::Accounting,
    environment::CacheTrust,
};
use crate::consts;

/// One build directory in a build root: a lane's, a stress run's, xtask's own.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CacheEntry {
    path: PathBuf,
    size_bytes: u64,
    /// The bytes its files claim, before the holes and shared blocks
    /// `size_bytes` skips. They answer different questions and neither is
    /// inferred from the other: what a reclaim frees is what was allocated,
    /// and a sparse or cloned build can claim far more than it pays.
    logical_bytes: u64,
    /// When a job last used the entry's lease. A directory no job ever leased
    /// is left from a layout no lane builds in any more, and dates from the
    /// epoch, before every directory a lane has used.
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

/// The budget is what the host can afford in total, not what one checkout may
/// keep.
///
/// Applied per directory it never fires on a machine that is running out:
/// three checkouts holding 14, 7 and 22 GB were each under a 25 GB budget, so
/// every hourly pass reported `bytes_freed=0` while the volume they share sat
/// at `Aggressive` and jobs were already being refused. A directory an active
/// job holds cannot be evicted, but the room it occupies is still spent, so it
/// is charged against the ceiling rather than excused from it.
pub(crate) fn enforce_budget(target_dirs: &[PathBuf], budget_bytes: u64) -> Result<Accounting> {
    enforce_budget_preserving(target_dirs, budget_bytes, &[])
}

/// Reclaim builds while retaining the owner's configured mount directories,
/// and account for what the budget owns as the pass found it.
///
/// The accounting is measured before this reclaims anything: it is the state
/// the budget was judged against, the configured target beside the physical
/// and logical bytes under it. The bytes a live job holds are charged against
/// the ceiling and counted as protected rather than reclaimable, so no reader
/// mistakes active data for room.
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
    evict_to_budget(
        candidates,
        total_bytes(&held),
        budget_bytes,
        Retention::Preserve,
    );
    Ok(accounting)
}

/// Evict until at least `bytes_needed` is gone, whatever the ceiling says.
///
/// A job that cannot fit asks a different question than the hourly pass does.
/// The ceiling answers "may the host keep this much"; caches under it are left
/// alone, which is right for a scheduled sweep and useless for a job standing
/// in front of a full volume — 15.7 GB of caches under a 25 GB ceiling freed
/// nothing while the job needed one more gigabyte and was refused. Here the
/// shortfall is the budget: the oldest entries go until it is covered, or until
/// nothing evictable is left and the caller reports the volume as it is.
///
/// Idle caches go first. A published iOS build inside its retention window is
/// kept while those caches cover the shortfall. Only the uncovered remainder
/// invalidates the oldest retained builds that no live job holds; a queued
/// consumer of one then fails closed and needs a fresh producer.
pub(crate) fn reclaim_at_least(target_dirs: &[PathBuf], bytes_needed: u64) -> Result<()> {
    let (candidates, held) = collect(target_dirs, &[])?;
    let held_bytes = total_bytes(&held);
    let keep = total_bytes(&candidates).saturating_sub(bytes_needed);
    let freed = evict_to_budget(
        candidates,
        held_bytes,
        keep.saturating_add(held_bytes),
        Retention::Preserve,
    );
    let shortfall = bytes_needed.saturating_sub(freed);
    if shortfall > 0 {
        let keep = held_bytes.saturating_sub(shortfall);
        evict_to_budget(held, 0, keep, Retention::Reclaim);
    }
    Ok(())
}

/// Admit a job once `volume`, the one it builds on, has `required` bytes free,
/// and refuse it only once there is nothing left to reclaim and nothing left to
/// wait for.
///
/// The gate and the periodic cleanup never spoke: cleanup ran on a timer and
/// the job arrived when it arrived, so whether a job started came down to how
/// long ago the timer fired. A host under a build loses gigabytes a minute,
/// enough to spend a whole pass's worth of reclaimed space before the next one,
/// and the job landing in that window was refused while tens of gigabytes of
/// evictable compiler cache sat beside it. Growing the disk only moves the
/// window; asking for the space back closes it.
///
/// Asking once does not, because what a reclaim cannot touch is not lost — it
/// is held. A build an active job leases is skipped by design, so a host whose
/// slots are all compiling offers no candidate at all, and the refusal reads as
/// "no room" when it means "not yet". Six merge requests were refused this way
/// in one afternoon while the branches beside them went green on the same base;
/// one was 53 MB short, and every one passed on a manual retry against
/// unchanged code. So the gate re-asks until the room appears or `wait` runs
/// out, and the retry it was asking a human for costs a poll instead of a
/// whole job.
///
/// `searched` are the directories the executor keeps builds under, named in a
/// refusal. `roots` lists the build roots under them as they stand, asked again
/// on every pass: a job that ends hands its build to the reclaim.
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
        let reclaimed_from = reclaim_shortfall(&roots()?, searched, free, required)?;
        let free = free_bytes(volume)?;
        if free >= required {
            return Ok(());
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            bail!(
                "{}",
                refusal(volume, free, required, searched, reclaimed_from)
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
    searched.sort();
    searched.dedup();
    let paths: Vec<&Path> = searched.iter().map(PathBuf::as_path).collect();
    admit_for_job(
        build,
        &paths,
        &|| {
            let mut roots = Vec::new();
            for directory in &searched {
                roots.extend(build_roots(directory)?);
            }
            roots.sort();
            roots.dedup();
            Ok(roots)
        },
        var,
    )
}

/// Return what the host accumulated for itself before deciding there is no
/// room for the job, and say how many build roots there were to take it from.
///
/// What is reclaimed is the shortfall, not the host's ceiling. The ceiling is
/// the periodic pass's question and it answers "nothing to do" whenever the
/// caches happen to sit under it — which is exactly the state a refused job
/// finds itself in, since a full volume is rarely full of build caches alone.
///
/// Failing to reclaim is not itself a refusal — the gate re-reads free space
/// and answers on that.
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

/// Why the job is refused, in the terms of what the reclaim could act on.
///
/// Saying "after reclaiming build caches" when there was nothing to reclaim
/// pointed every reading of this refusal at the compiler cache, which was
/// neither holding the space nor able to give any back: a build a live job
/// leases is skipped, so on a host whose only build is the running one the
/// reclaim has no candidate at all and the sentence described work that never
/// happened. What an operator needs at that point is the opposite — that the
/// space is held somewhere this gate does not look.
fn refusal(
    volume: &Path,
    free: u64,
    required: u64,
    searched: &[&Path],
    reclaimed_from: usize,
) -> String {
    if reclaimed_from == 0 {
        return format!(
            "the volume holding {} has {free} bytes free and a job needs {required}; no \
             reclaimable build cache sits under {}, so the space is held by live work or by \
             trees the build-cache budget does not own",
            volume.display(),
            listed(searched)
        );
    }
    format!(
        "the volume holding {} has {free} bytes free after reclaiming from {reclaimed_from} \
         build cache(s); a job needs {required} bytes",
        volume.display()
    )
}

fn listed(paths: &[&Path]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(" or ")
}

/// How much room the volume holding `path` still has. A job reads this through
/// whatever the executor mounted the cache with — a virtiofs share into an
/// ephemeral macOS guest, a bind mount into a container — and those report the
/// filesystem backing the share, which is the host's whole disk rather than the
/// CI volume. Free space survives that translation and still answers the
/// question a job asks; occupancy does not, and comparing the host's disk
/// against a threshold sized for the CI volume rejected every macOS job while
/// the volume was barely half full.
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

fn total_bytes(entries: &[CacheEntry]) -> u64 {
    entries
        .iter()
        .map(|entry| entry.size_bytes)
        .fold(0_u64, u64::saturating_add)
}

fn total_logical_bytes(entries: &[CacheEntry]) -> u64 {
    entries
        .iter()
        .map(|entry| entry.logical_bytes)
        .fold(0_u64, u64::saturating_add)
}

/// Whether a still-valid iOS retention marker keeps its build.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Retention {
    /// Leave the build for its queued consumer.
    Preserve,
    /// The ordinary caches left the requested bytes uncovered.
    Reclaim,
}

/// Evicts the oldest candidates until what is left fits `budget_bytes`.
///
/// A directory that cannot be removed is that directory's problem: it is
/// reported and the others still go. Stopping on it left the host's budget
/// unenforced and refused every job its room for as long as it stood.
fn evict_to_budget(
    candidates: Vec<CacheEntry>,
    held_bytes: u64,
    budget_bytes: u64,
    retention: Retention,
) -> u64 {
    let candidate_bytes = total_bytes(&candidates);
    let bytes_before = candidate_bytes.saturating_add(held_bytes);
    let bytes_needed = candidate_bytes.saturating_sub(budget_bytes.saturating_sub(held_bytes));
    let mut bytes_freed = 0_u64;
    for entry in eviction_order(candidates) {
        if bytes_freed >= bytes_needed {
            break;
        }
        match evict(&entry, retention) {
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
/// The entry is moved aside under the eviction's exclusive lease before
/// anything in it is removed, so a job that enters it meanwhile finds its path
/// free and builds in a new directory instead of one being emptied under it.
fn evict(entry: &CacheEntry, retention: Retention) -> Result<u64> {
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
    let published = ios_build_is_retained(&slot)?;
    if published && retention == Retention::Preserve {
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
    record_eviction(entry, published);
    remove_aside(&aside)?;
    Ok(entry.size_bytes)
}

fn record_eviction(entry: &CacheEntry, published: bool) {
    if published {
        warn!(
            path = %entry.path.display(),
            "invalidating a retained iOS build; a queued consumer fails closed and needs a \
             fresh producer"
        );
    }
    info!(path = %entry.path.display(), bytes = entry.size_bytes, "evicting build cache");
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

/// The `.cargo-lock` of every profile in `entry`, held so Cargo cannot start
/// building in one while it is removed, or `None` when Cargo already holds one.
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

/// Whether a job has taken `entry` since the scan where the fence on its top
/// level cannot see it: a fresh heartbeat at any level, or a lease held below
/// the top.
fn taken_below(entry: &Path) -> Result<bool> {
    let levels = levels(entry, consts::LEASE_DEPTH)?;
    Ok(levels
        .iter()
        .any(|dir| heartbeat_is_fresh(&dir.join(lease::HEARTBEAT)))
        || levels[1..]
            .iter()
            .any(|dir| lock_is_held(&dir.join(lease::FILE))))
}

/// Where `entry` goes before it is removed: a hidden name in the same root,
/// which no build takes, unique to this move, and swept by the next pass when
/// whoever moved it there does not remove it.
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

/// Removes a directory an eviction moved aside, its lease last: a pass that
/// finds the lease finds the eviction holding it, and one that finds no lease
/// finds only the empty directory left to remove.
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
/// The cache being measured is one a job may be building in, and a compiler
/// writes a temporary file and removes it again. A name the listing returned
/// and the build has since deleted is that race, not a broken cache: there is
/// nothing left to count or to reclaim. Any other failure is a real one, and
/// stopping the sweep on it is why the budget went unenforced.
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
        if is_leftover(&path) {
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
/// there belongs to something else. On the Linux fleet it is the CI cache root,
/// Cargo home included, which the per-runner build directory carries: evicted
/// as the oldest entry, it took every running job's registry sources and git
/// checkouts with it on each two-hourly pass.
fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}

fn is_leftover(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name.as_encoded_bytes()
            .starts_with(consts::EVICTING_PREFIX.as_bytes())
    })
}

/// What one path costs, in the two currencies it is listed in: the bytes its
/// files allocate on the volume, and the bytes they claim without the holes
/// and shared blocks allocation leaves out. What a reclaim frees is the
/// allocated sum, capacity is judged on the same number, and a sparse or
/// cloned tree can claim far more than it pays — so neither sum is ever
/// inferred from the other.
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
/// `.cargo-lock` alone cannot answer for a job: Cargo holds it only while it
/// compiles, so a directory whose tests are already running looks abandoned. A
/// reclaim that believed it deleted a live `target` out from under a sibling
/// job, and the 1869 tests that then failed to exec their own binaries looked
/// like the product breaking rather than the CI eating itself. It answers only
/// for a build no lease names. Lease holders take the lease shared so several
/// coexist, so only an exclusive request sees them. The file is only opened,
/// never made: a directory the scan merely looked at is not one a job took.
fn lock_is_held(path: &Path) -> bool {
    // Held by a live job, or unreadable — either way, not ours to remove.
    !matches!(try_hold(path), Ok(Hold::Absent | Hold::Taken(_)))
}

/// A lock file a job may hold its build by, as an eviction finds it.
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

/// Holds the directory `var` names as `CARGO_TARGET_DIR`, if one is named,
/// for `checkout`'s builds.
///
/// The checkout lease cannot protect it: on Linux runners the target is a
/// per-runner Docker volume the host budgets directly, and a lease on the
/// checkout says nothing about a directory outside it. A lane that builds into
/// a directory of its own claims that one where it names it, so both claims are
/// the one protocol [`lease`] owns and [`lock_is_held`] asks about.
///
/// A CI job claims the directory for `checkout` too where its lanes claim
/// theirs, as [`claim_beside_alias`] says.
///
/// An idle CI target collects superseded Cargo units before the shared lease
/// is taken. Another holder keeps all its units; nested commands share that
/// holder's target without collecting files it may still be executing.
///
/// A build alias is skipped: it is a link `ci lane` points at the lane's own
/// directory, and holds that directory itself once it knows the lane.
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

/// Every build root under `root`, so a caller can hand them to
/// [`enforce_budget`]: a directory holding the build alias or xtask's own
/// build, as the one an executor names beside each checkout does. Shared with
/// the environment gate: refusing a job is only honest once these have been
/// reclaimed.
///
/// The walk inspects only direct children of a checkout for leased Cargo
/// targets, leaving its sources and report directories alone. It stops
/// at a root, whose entries are the builds the budget weighs. A root a job
/// is building in is listed like any other: the lease on the build it entered
/// keeps that one, and its bytes are charged against the ceiling, which is
/// what leaves the idle builds beside it payable.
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

/// Only a leased Cargo output directory may be reclaimed as a whole.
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

/// The build roots `production/main` keeps under its cache root while a host
/// deployed from this branch serves it: its lane slots, where it keeps them
/// there, and one directory per trust it bootstraps xtask for.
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
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::{
        fs::{File, FileTimes},
        time::UNIX_EPOCH,
    };

    use super::*;
    use crate::ci::build_dir::fixture::git_checkout;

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
    fn a_refusal_that_reclaimed_says_how_much_it_had_to_work_with() {
        let message = refusal(
            Path::new("/ci/builds/kithara.target/lint"),
            10,
            20,
            &[Path::new("/ci/workspaces/gitlab")],
            3,
        );

        assert!(
            message.contains("after reclaiming from 3 build cache(s)"),
            "the refusal must say how many caches it emptied: {message}"
        );
    }

    fn entry(path: &str, size_bytes: u64, age: u64) -> CacheEntry {
        CacheEntry {
            path: PathBuf::from(path),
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

    /// A logical total is not capacity: a sparse file claims bytes no volume
    /// pays for, and a target written in logical bytes proves nothing about
    /// the physical room left. The accounting keeps the two views apart so
    /// neither can be read as the other.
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

    /// Active data stays: what a live job holds is measured, charged against
    /// the budget and kept out of its reclaimable share, never excused as
    /// room another job may spend.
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
        assert_eq!(roots, std::slice::from_ref(&build));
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
        total_bytes(&candidate_entries(root, &[]).unwrap().entries)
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

    /// A runner always has some job, so a root held whole was 1.4 TB the
    /// ceiling could never reclaim, and every pass answered the shortfall by
    /// evicting every warm lane directory instead. The scan has to see the
    /// lease where the lane takes it, and charge that one directory only. The
    /// alias beside it is a link to it, and is neither followed nor counted.
    #[cfg(unix)]
    #[test]
    fn a_lease_held_in_an_entry_keeps_that_entry_and_not_its_siblings() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("lint");
        let idle = root.path().join("usdt");
        fs::create_dir_all(&idle).unwrap();
        let lease = lease::hold(&build).expect("claim the directory the lane builds into");
        std::os::unix::fs::symlink("lint", root.path().join(consts::BUILD_ALIAS)).unwrap();

        let contents = candidate_entries(root.path(), &[]).unwrap();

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
    /// builds in the slot before it leases it. A host deployed from this
    /// branch serves main too, so its budget leaves a taken slot alone, takes
    /// an idle one, and leaves both locks where main's next claim opens them.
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
        let (candidates, _) = collect(&[root.path().to_path_buf()], &[]).unwrap();
        fs::write(slot.join(".kithara-ios-build-retained"), b"").unwrap();

        for entry in candidates {
            assert_eq!(evict(&entry, Retention::Preserve).unwrap(), 0);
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
        assert!(evict(&entry, Retention::Preserve).is_err());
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

    /// The uncovered remainder takes the oldest retained build and stops.
    /// A newer retained build, and one a live job holds, stay.
    #[test]
    fn emergency_reclaim_takes_only_the_oldest_uncovered_retained_build() {
        let root = tempfile::tempdir().unwrap();
        let ordinary = build_dir(root.path(), "ordinary", 1024);
        let older = build_dir(root.path(), "z-older", 8192);
        let newer = build_dir(root.path(), "a-newer", 8192);
        let now = SystemTime::now();
        for slot in [&older, &newer] {
            publish_ios_build(slot, now - Duration::from_secs(60));
        }
        date_lease(&older, now - Duration::from_secs(50 * 60));
        date_lease(&newer, now - Duration::from_secs(5 * 60));
        date_lease(&ordinary, now - Duration::from_secs(30));
        let ordinary_bytes = inspect_entry(ordinary.clone()).unwrap().0.size_bytes;
        assert!(ordinary_bytes > 1);

        reclaim_at_least(&[root.path().to_path_buf()], ordinary_bytes + 1).unwrap();

        assert!(!ordinary.exists(), "stale caches go before retained builds");
        assert!(
            !older.exists(),
            "the uncovered shortfall takes the oldest retained build"
        );
        assert!(
            newer.join("debug/artifact").is_file(),
            "reclaim stops once the shortfall is covered"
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
        let published = SystemTime::now() - Duration::from_secs(60);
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
            "a retained build nobody holds is reclaimable once ordinary caches are gone"
        );
    }

    #[test]
    fn emergency_reclaim_rechecks_live_protections_after_the_scan() {
        let published = SystemTime::now() - Duration::from_secs(60);
        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, held) = inspect_entry(slot.clone()).unwrap();
        assert!(held);
        let _owner = locked(&lock_beside(&slot));
        assert_eq!(evict(&entry, Retention::Reclaim).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, _) = inspect_entry(slot.clone()).unwrap();
        let _lease = lease::hold(&slot).unwrap();
        assert_eq!(evict(&entry, Retention::Reclaim).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, _) = inspect_entry(slot.clone()).unwrap();
        fs::write(slot.join(lease::HEARTBEAT), b"").unwrap();
        assert_eq!(evict(&entry, Retention::Reclaim).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        publish_ios_build(&slot, published);
        let (entry, _) = inspect_entry(slot.clone()).unwrap();
        let _cargo = locked(&slot.join("debug").join(consts::CARGO_LOCK));
        assert_eq!(evict(&entry, Retention::Reclaim).unwrap(), 0);
        assert!(slot.join("debug/artifact").is_file());

        let root = tempfile::tempdir().unwrap();
        let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
        let derived = apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(&derived).unwrap();
        fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
        publish_ios_build(&slot, published);
        let (entry, held) = inspect_entry(derived.clone()).unwrap();
        assert!(held);
        let _owner = locked(&lock_beside(&slot));
        assert_eq!(evict(&entry, Retention::Reclaim).unwrap(), 0);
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
        assert!(evict(&entry, Retention::Preserve).is_err());
        assert!(evict(&entry, Retention::Reclaim).is_err());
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

        assert_eq!(evict(&entry, Retention::Preserve).unwrap(), 0);
        assert!(derived.is_dir());
    }

    /// A build no lease names, an unleased lane's or a bootstrap of xtask, is
    /// held by Cargo itself while it runs: its lock sits in each profile it
    /// builds, with or without a target triple.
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

    /// The same tree without a holder: the guard above must not answer "held"
    /// about a directory that was merely left behind, or nothing is ever
    /// reclaimed.
    #[test]
    fn an_unheld_lease_leaves_its_entry_evictable() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("lint");
        drop(lease::hold(&build).expect("claim and release"));

        let contents = candidate_entries(root.path(), &[]).unwrap();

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

        let contents = candidate_entries(root.path(), &[]).unwrap();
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

            let contents = candidate_entries(root.path(), &[]).unwrap();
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

    /// Only a job's lease dates an entry. A directory no job ever leased is
    /// left from a layout no lane builds in any more, so it goes before any
    /// directory a lane has used, however recently something wrote into it.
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

        let contents = candidate_entries(root.path(), &[]).unwrap();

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

    /// A job inside a virtual machine leases its build directory where the
    /// host cannot see the lock, so the heartbeat it beats into the directory
    /// is what tells the host evictor the job lives.
    #[test]
    fn a_fresh_heartbeat_inside_an_entry_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let lane = root.path().join("lint");
        fs::create_dir_all(&lane).unwrap();
        fs::write(lane.join(lease::HEARTBEAT), b"").unwrap();

        let contents = candidate_entries(root.path(), &[]).unwrap();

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

        let contents = candidate_entries(root.path(), &[]).unwrap();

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

    /// The refused job's state, which the ceiling cannot see: caches sit under
    /// it, so an `enforce_budget` pass frees nothing, while the volume is short
    /// of what one job needs because the rest of it is spent on checkouts,
    /// toolchains and guests. That is how a job was refused over one missing
    /// gigabyte with 15.7 GB of evictable cache beside it.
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

    /// What the ceiling does with a live entry and an idle one: the live one
    /// survives, and its bytes are still spent, so the idle one is what pays.
    #[test]
    fn the_directory_a_lane_runs_from_survives_and_the_idle_one_pays() {
        let root = tempfile::tempdir().unwrap();
        let running = build_dir(root.path(), "lint", 400_000);
        let idle = build_dir(root.path(), "usdt", 400_000);
        let lane = lease::hold(&running).expect("the lane claims what it builds");

        let budget =
            occupied(root.path()) + total_bytes(&candidate_entries(root.path(), &[]).unwrap().held);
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
        let scanned = candidate_entries(root.path(), &[]).unwrap().entries;

        let job = lease::hold(&lane).unwrap();

        assert_eq!(evict(&scanned[0], Retention::Preserve).unwrap(), 0);
        assert!(lane.join("debug/artifact").exists());
        drop(job);
    }

    #[test]
    fn a_late_lease_does_not_leave_the_budget_unpaid() {
        let root = tempfile::tempdir().unwrap();
        let oldest = build_dir(root.path(), "a-oldest", 4096);
        let idle = build_dir(root.path(), "b-idle", 4096);
        let (candidates, held) = collect(&[root.path().to_path_buf()], &[]).unwrap();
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

        evict_to_budget(candidates, held_bytes, budget, Retention::Preserve);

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
        let scanned = candidate_entries(root.path(), &[]).unwrap().entries;

        assert!(evict(&scanned[0], Retention::Preserve).unwrap() > 0);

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

    /// A directory a pass cannot remove - a build left part of it read-only,
    /// say - is that directory's problem. The pass still evicts the others,
    /// and so does every later pass that meets it again as a leftover: one
    /// stuck directory must not leave the host's budget unenforced or refuse
    /// every job its room.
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

        assert_eq!(build_roots(root.path()).unwrap(), expected);
    }

    /// The build root a GitLab job is told sits beside its checkout under a
    /// hidden name. A host serves `production/main` until this layout merges,
    /// and main's room gate walks every directory a builds tree holds that is
    /// not hidden: in a root a job is building in, that walk meets names gone
    /// before it reads them and refuses main's job. The budget still finds the
    /// root.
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

    /// A job that names its own build directory in the build root, beside
    /// the alias the lanes build through, claims it as a lane claims its own:
    /// left unclaimed, it would build against the stamps the last lane's claim
    /// gave the checkout, which say nothing about what it built.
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

    /// A sweep runs over a cache a job is building in, so a name the listing
    /// returned can be gone before it is read. Treating that as a failure
    /// aborted the whole sweep, and the budget it exists to enforce was never
    /// applied: the disk kept growing while the timer reported a failed unit.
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
}
