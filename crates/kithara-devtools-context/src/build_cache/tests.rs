use std::{
    fs::{File, FileTimes},
    time::UNIX_EPOCH,
};

use super::*;

pub(crate) const CACHE: BuildCache = BuildCache {
    poll: Duration::from_secs(15),
    protocol: lease::Protocol::new(".devtools-job"),
    lease_file: lease::FILE,
    heartbeat: lease::HEARTBEAT,
    locks: CargoLocks {
        name: ".cargo-lock",
        depth: 2,
    },
    heartbeat_max_age: Duration::from_secs(10 * 60),
    lease_depth: 1,
    evicting_prefix: ".evicting-",
    apple_derived_data_dir: "apple-derived-data",
    ios_build_retention_marker: ".kithara-ios-build-retained",
    ios_build_retention: Duration::from_secs(24 * 60 * 60),
    build_alias: "build",
    xtask_build: "xtask",
};

fn enforce_budget(roots: &[PathBuf], budget: u64) -> Result<Usage> {
    CACHE.enforce_budget_preserving(roots, budget, &[])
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

fn build_dir(root: &Path, id: &str, bytes: usize) -> PathBuf {
    let dir = root.join(id);
    let profile = dir.join("debug");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("artifact"), vec![0_u8; bytes]).unwrap();
    dir
}

fn occupied(root: &Path) -> u64 {
    total_bytes(&CACHE.candidate_entries(root, &[]).unwrap().entries)
}

#[cfg(unix)]
#[test]
fn a_lease_held_in_an_entry_keeps_that_entry_and_not_its_siblings() {
    let root = tempfile::tempdir().unwrap();
    let build = root.path().join("lint");
    let idle = root.path().join("usdt");
    fs::create_dir_all(&idle).unwrap();
    let lease = CACHE
        .protocol
        .hold(&build)
        .expect("claim the directory the lane builds into");
    std::os::unix::fs::symlink("lint", root.path().join(CACHE.build_alias)).unwrap();

    let contents = CACHE.candidate_entries(root.path(), &[]).unwrap();

    let paths = |entries: &[CacheEntry]| -> Vec<PathBuf> {
        entries.iter().map(|entry| entry.path.clone()).collect()
    };
    assert_eq!(paths(&contents.held), [build]);
    assert_eq!(paths(&contents.entries), [idle]);
    drop(lease);
}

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
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
    fs::create_dir_all(slot.join("ios-measured")).unwrap();
    fs::write(slot.join("ios-measured/rust.tar.zst"), b"Rust tests").unwrap();
    publish_ios_build(&slot, SystemTime::now() - Duration::from_secs(3 * 60 * 60));
    let idle = build_dir(root.path(), "unrelated-0", 4096);

    let accounting = enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

    assert!(slot.join("ios-measured/rust.tar.zst").is_file());
    assert!(derived.join("suite.xctestrun").is_file());
    assert!(
        !idle.exists(),
        "unrelated stale builds must remain reclaimable"
    );
    assert!(accounting.protected_bytes > 0);
}

#[test]
fn ios_retention_rechecks_publication_after_the_eviction_scan() {
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    let (candidates, _) = CACHE.collect(&[root.path().to_path_buf()], &[]).unwrap();
    fs::write(slot.join(".kithara-ios-build-retained"), b"").unwrap();

    for entry in candidates {
        assert_eq!(CACHE.evict(&entry).unwrap(), 0);
    }

    assert!(slot.is_dir());
    assert!(derived.is_dir());
}

#[test]
fn ios_retention_expires_with_the_producer_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
    let marker = File::create(slot.join(".kithara-ios-build-retained")).unwrap();
    marker
        .set_modified(SystemTime::now() - CACHE.ios_build_retention - Duration::from_secs(1))
        .unwrap();

    enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

    assert!(!slot.exists());
    assert!(!derived.exists());
}

#[test]
fn ios_retention_releases_a_successfully_consumed_build() {
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
    publish_ios_build(&slot, SystemTime::now() - Duration::from_secs(3 * 60 * 60));
    enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
    assert!(slot.exists(), "unconsumed builds must survive reclamation");
    assert!(derived.exists());

    CACHE.release_ios_build(&slot).unwrap();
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
    assert!(CACHE.evict(&entry).is_err());
    assert!(slot.exists());
}

fn publish_ios_build(slot: &Path, published: SystemTime) {
    File::create(slot.join(CACHE.ios_build_retention_marker))
        .unwrap()
        .set_modified(published)
        .unwrap();
}

fn date_lease(dir: &Path, when: SystemTime) {
    File::create(dir.join(CACHE.lease_file))
        .unwrap()
        .set_modified(when)
        .unwrap();
}

#[test]
fn ordinary_reclaim_spends_stale_caches_before_a_retained_build() {
    let root = tempfile::tempdir().unwrap();
    let retained = build_dir(root.path(), "retained", 8192);
    let ordinary = build_dir(root.path(), "ordinary", 8192);
    let now = SystemTime::now();
    publish_ios_build(&retained, now - Duration::from_secs(60));
    date_lease(&retained, now - Duration::from_secs(50 * 60));
    date_lease(&ordinary, now - Duration::from_secs(60));

    CACHE
        .reclaim_at_least(&[root.path().to_path_buf()], 1)
        .unwrap();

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
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
    let producer = CACHE.protocol.hold(&slot).unwrap();
    CACHE.retain_ios_build(&slot).unwrap();
    drop(producer);

    CACHE
        .reclaim_at_least(&[root.path().to_path_buf()], u64::MAX)
        .unwrap();

    assert!(slot.join("debug/artifact").is_file());
    assert!(derived.join("suite.xctestrun").is_file());

    CACHE.release_ios_build(&slot).unwrap();
    CACHE
        .reclaim_at_least(&[root.path().to_path_buf()], u64::MAX)
        .unwrap();
    assert!(!slot.exists());
    assert!(!derived.exists());
}

#[test]
fn emergency_reclaim_removes_expired_handoffs_and_keeps_valid_ones() {
    let root = tempfile::tempdir().unwrap();
    let ordinary = build_dir(root.path(), "ordinary", 1024);
    let older = build_dir(root.path(), "z-older", 8192);
    let newer = build_dir(root.path(), "a-newer", 8192);
    let now = SystemTime::now();
    publish_ios_build(
        &older,
        now - CACHE.ios_build_retention - Duration::from_secs(86400),
    );
    publish_ios_build(&newer, now - Duration::from_secs(60));
    date_lease(&older, now - Duration::from_secs(50 * 60));
    date_lease(&newer, now - Duration::from_secs(5 * 60));
    date_lease(&ordinary, now - Duration::from_secs(60 * 60));
    let ordinary_bytes = CACHE.inspect_entry(ordinary.clone()).unwrap().0.size_bytes;
    assert!(ordinary_bytes > 1);

    CACHE
        .reclaim_at_least(&[root.path().to_path_buf()], ordinary_bytes + 1)
        .unwrap();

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
    let published = SystemTime::now() - CACHE.ios_build_retention - Duration::from_secs(86400);
    for slot in [&slot_locked, &leased, &beating, &cargo, &victim] {
        publish_ios_build(slot, published);
    }
    let _slot = locked(&lock_beside(&slot_locked));
    let _lease = CACHE.protocol.hold(&leased).unwrap();
    fs::write(beating.join(CACHE.heartbeat), b"").unwrap();
    let _cargo = locked(&cargo.join("debug").join(CACHE.locks.name));

    CACHE
        .reclaim_at_least(&[root.path().to_path_buf()], u64::MAX)
        .unwrap();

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
    let published = SystemTime::now() - CACHE.ios_build_retention - Duration::from_secs(86400);
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    publish_ios_build(&slot, published);
    let (entry, held) = CACHE.inspect_entry(slot.clone()).unwrap();
    assert!(!held);
    let _owner = locked(&lock_beside(&slot));
    assert_eq!(CACHE.evict(&entry).unwrap(), 0);
    assert!(slot.join("debug/artifact").is_file());

    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    publish_ios_build(&slot, published);
    let (entry, _) = CACHE.inspect_entry(slot.clone()).unwrap();
    let _lease = CACHE.protocol.hold(&slot).unwrap();
    assert_eq!(CACHE.evict(&entry).unwrap(), 0);
    assert!(slot.join("debug/artifact").is_file());

    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    publish_ios_build(&slot, published);
    let (entry, _) = CACHE.inspect_entry(slot.clone()).unwrap();
    fs::write(slot.join(CACHE.heartbeat), b"").unwrap();
    assert_eq!(CACHE.evict(&entry).unwrap(), 0);
    assert!(slot.join("debug/artifact").is_file());

    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    publish_ios_build(&slot, published);
    let (entry, _) = CACHE.inspect_entry(slot.clone()).unwrap();
    let _cargo = locked(&slot.join("debug").join(CACHE.locks.name));
    assert_eq!(CACHE.evict(&entry).unwrap(), 0);
    assert!(slot.join("debug/artifact").is_file());

    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
    publish_ios_build(&slot, published);
    let (entry, held) = CACHE.inspect_entry(derived.clone()).unwrap();
    assert!(!held);
    let _owner = locked(&lock_beside(&slot));
    assert_eq!(CACHE.evict(&entry).unwrap(), 0);
    assert!(derived.join("suite.xctestrun").is_file());
}

#[test]
fn a_malformed_retention_marker_does_not_block_unrelated_roots() {
    let parent = tempfile::tempdir().unwrap();
    let bad = parent.path().join("bad-root");
    let idle_root = parent.path().join("idle-root");
    let slot = build_dir(&bad, "apple-ios-test-0", 4096);
    fs::create_dir(slot.join(CACHE.ios_build_retention_marker)).unwrap();
    let idle = build_dir(&idle_root, "idle-0", 4096);
    let roots = [bad, idle_root.clone()];

    let (found, held) = CACHE.inspect_entry(slot.clone()).unwrap();
    assert_eq!(found.path, slot);
    assert!(held, "an unreadable retention marker stays protected");

    enforce_budget(&roots, 0).unwrap();
    assert!(slot.exists(), "a malformed marker cannot be evicted");
    assert!(!idle.exists(), "an unrelated idle build is still cleaned");

    let idle = build_dir(&idle_root, "idle-1", 4096);
    CACHE.reclaim_at_least(&roots, u64::MAX).unwrap();
    assert!(
        slot.exists(),
        "emergency reclaim cannot evict a malformed marker"
    );
    assert!(
        !idle.exists(),
        "emergency reclaim still cleans an unrelated idle build"
    );

    let entry = entry(slot.to_str().unwrap(), 4096, 0);
    assert!(CACHE.evict(&entry).is_err());
    assert!(slot.exists());
}

#[test]
fn ios_retention_expires_at_the_queue_deadline_by_marker_mtime() {
    let window = Duration::from_secs(24 * 60 * 60);
    assert_eq!(CACHE.ios_build_retention, window);
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();
    let now = SystemTime::now();
    publish_ios_build(&slot, now - window + Duration::from_secs(120));

    enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
    assert!(
        slot.join("debug/artifact").is_file(),
        "a marker inside the queue deadline keeps the published build"
    );
    assert!(derived.join("suite.xctestrun").is_file());

    publish_ios_build(&slot, now - window - Duration::from_secs(120));
    enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
    assert!(
        !slot.exists(),
        "a marker past the queue deadline is reclaimable"
    );
    assert!(!derived.exists());
}

#[test]
fn ios_retention_keeps_derived_data_created_after_the_slot_was_taken() {
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    let _owner = locked(&lock_beside(&slot));
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    fs::write(derived.join("suite.xctestrun"), b"Swift tests").unwrap();

    enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

    assert!(derived.join("suite.xctestrun").is_file());
}

#[test]
fn ios_retention_rechecks_the_slot_lock_before_removing_derived_data() {
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "apple-ios-test-0", 4096);
    let derived = CACHE.apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(&derived).unwrap();
    let (entry, held) = CACHE.inspect_entry(derived.clone()).unwrap();
    assert!(!held);
    let _owner = locked(&lock_beside(&slot));

    assert_eq!(CACHE.evict(&entry).unwrap(), 0);
    assert!(derived.is_dir());
}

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

#[cfg(unix)]
#[test]
fn a_lease_one_level_down_dates_its_entry() {
    let root = tempfile::tempdir().unwrap();
    let recent = build_dir(root.path(), "a-recent", 4096);
    let stale = build_dir(root.path(), "b-stale", 4096);
    for (slot, age) in [(&recent, 20), (&stale, 10)] {
        drop(CACHE.protocol.hold(&slot.join("cargo")).unwrap());
        File::options()
            .write(true)
            .open(slot.join("cargo").join(CACHE.lease_file))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(age))
            .unwrap();
    }

    enforce_budget(&[root.path().to_path_buf()], occupied(root.path()) - 1).unwrap();

    assert!(recent.exists(), "the slot used last was evicted");
    assert!(!stale.exists(), "the slot used first was kept");
}

#[test]
fn a_lease_held_one_level_down_keeps_its_entry() {
    let root = tempfile::tempdir().unwrap();
    let slot = build_dir(root.path(), "review-lane-lint-0", 4096);
    let _lease = CACHE.protocol.hold(&slot.join("cargo")).unwrap();

    enforce_budget(&[root.path().to_path_buf()], 0).unwrap();

    assert!(slot.exists(), "a slot a job builds in was evicted");
}

#[test]
fn an_unheld_lease_leaves_its_entry_evictable() {
    let root = tempfile::tempdir().unwrap();
    let build = root.path().join("lint");
    drop(CACHE.protocol.hold(&build).expect("claim and release"));

    let contents = CACHE.candidate_entries(root.path(), &[]).unwrap();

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
    drop(CACHE.protocol.hold(&idle).unwrap());
    drop(CACHE.protocol.hold(&used).unwrap());
    for (dir, age) in [(&used, 10), (&idle, 20)] {
        File::options()
            .write(true)
            .open(dir.join(CACHE.lease_file))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(age))
            .unwrap();
    }

    drop(CACHE.protocol.hold(&used).unwrap());

    let contents = CACHE.candidate_entries(root.path(), &[]).unwrap();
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
        let running = CACHE.protocol.hold(&long.join(lease_dir)).unwrap();
        let long_mark = File::options()
            .write(true)
            .open(long.join(lease_dir).join(CACHE.lease_file))
            .unwrap();
        let long_started = UNIX_EPOCH + Duration::from_secs(10);
        long_mark.set_modified(long_started).unwrap();
        drop(CACHE.protocol.hold(&short.join(lease_dir)).unwrap());
        let short_mark = File::options()
            .write(true)
            .open(short.join(lease_dir).join(CACHE.lease_file))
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
        assert!(
            CACHE
                .protocol
                .evict(&long.join(lease_dir))
                .unwrap()
                .is_none()
        );

        drop(running);

        let contents = CACHE.candidate_entries(root.path(), &[]).unwrap();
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

#[test]
fn an_entry_no_job_ever_leased_goes_before_any_leased_one() {
    let root = tempfile::tempdir().unwrap();
    let leased = root.path().join("lint");
    let legacy = root.path().join("debug");
    drop(CACHE.protocol.hold(&leased).unwrap());
    File::options()
        .write(true)
        .open(leased.join(CACHE.lease_file))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(10))
        .unwrap();
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("artifact"), b"built just now").unwrap();

    let contents = CACHE.candidate_entries(root.path(), &[]).unwrap();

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
        !legacy.join(CACHE.lease_file).exists(),
        "the scan leased a directory it only looked at"
    );
}

#[test]
fn a_fresh_heartbeat_inside_an_entry_keeps_it() {
    let root = tempfile::tempdir().unwrap();
    let lane = root.path().join("lint");
    fs::create_dir_all(&lane).unwrap();
    fs::write(lane.join(CACHE.heartbeat), b"").unwrap();

    let contents = CACHE.candidate_entries(root.path(), &[]).unwrap();

    assert!(
        contents.held.iter().any(|entry| entry.path == lane),
        "the directory a VM job beats into was not charged as live"
    );
    assert!(
        contents.entries.is_empty(),
        "the directory a VM job beats into was offered for eviction"
    );
}

#[test]
fn a_stale_heartbeat_leaves_its_entry_evictable() {
    let root = tempfile::tempdir().unwrap();
    let lane = root.path().join("lint");
    fs::create_dir_all(&lane).unwrap();
    File::create(lane.join(CACHE.heartbeat))
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_modified(SystemTime::now() - CACHE.heartbeat_max_age - Duration::from_secs(1)),
        )
        .unwrap();

    let contents = CACHE.candidate_entries(root.path(), &[]).unwrap();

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

    CACHE.reclaim_at_least(&roots, shortfall).unwrap();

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

#[test]
fn the_directory_a_lane_runs_from_survives_and_the_idle_one_pays() {
    let root = tempfile::tempdir().unwrap();
    let running = build_dir(root.path(), "lint", 400_000);
    let idle = build_dir(root.path(), "usdt", 400_000);
    let lane = CACHE
        .protocol
        .hold(&running)
        .expect("the lane claims what it builds");

    let budget = occupied(root.path())
        + total_bytes(&CACHE.candidate_entries(root.path(), &[]).unwrap().held);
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

#[test]
fn an_entry_a_job_leases_after_the_scan_is_kept() {
    let root = tempfile::tempdir().unwrap();
    let lane = build_dir(root.path(), "lint", 1);
    let scanned = CACHE.candidate_entries(root.path(), &[]).unwrap().entries;

    let job = CACHE.protocol.hold(&lane).unwrap();

    assert_eq!(CACHE.evict(&scanned[0]).unwrap(), 0);
    assert!(lane.join("debug/artifact").exists());
    drop(job);
}

#[test]
fn a_late_lease_does_not_leave_the_budget_unpaid() {
    let root = tempfile::tempdir().unwrap();
    let oldest = build_dir(root.path(), "a-oldest", 4096);
    let idle = build_dir(root.path(), "b-idle", 4096);
    let (candidates, held) = CACHE.collect(&[root.path().to_path_buf()], &[]).unwrap();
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

    let _job = CACHE.protocol.hold(&oldest).unwrap();
    assert!(CACHE.protocol.evict(&oldest).unwrap().is_none());

    CACHE.evict_to_budget(candidates, held_bytes, budget);

    assert!(oldest.join("debug/artifact").is_file());
    assert!(
        !idle.exists(),
        "the next idle candidate must pay the shortfall"
    );
}

#[test]
fn an_evicted_entry_leaves_nothing_behind() {
    let root = tempfile::tempdir().unwrap();
    build_dir(root.path(), "lint", 1);
    let scanned = CACHE.candidate_entries(root.path(), &[]).unwrap().entries;

    assert!(CACHE.evict(&scanned[0]).unwrap() > 0);

    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn what_an_interrupted_eviction_left_is_removed() {
    let root = tempfile::tempdir().unwrap();
    let left = root.path().join(".evicting-lint-1");
    fs::create_dir_all(left.join("debug")).unwrap();
    fs::write(left.join("debug/artifact"), b"half removed").unwrap();
    fs::write(left.join(CACHE.lease_file), b"").unwrap();

    enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();

    assert!(!left.exists());
}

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
    let lint = build_dir(root.path(), "lint", 1);
    drop(CACHE.protocol.hold(&lint).unwrap());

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

#[test]
fn what_another_eviction_is_removing_is_left_to_it() {
    let root = tempfile::tempdir().unwrap();
    let left = root.path().join(".evicting-lint-1");
    fs::create_dir_all(left.join("debug")).unwrap();
    let removing = CACHE
        .protocol
        .evict(&left)
        .unwrap()
        .expect("nobody holds it");

    enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();

    assert!(left.join("debug").exists());
    drop(removing);
}

#[test]
fn an_entry_a_live_build_removed_mid_sweep_is_skipped() {
    let gone = still_there::<()>(Err(io::Error::from(ErrorKind::NotFound)))
        .expect("a vanished entry is not a failure");
    assert!(gone.is_none(), "a vanished entry is counted as nothing");

    let refused = still_there::<()>(Err(io::Error::from(ErrorKind::PermissionDenied)));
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
