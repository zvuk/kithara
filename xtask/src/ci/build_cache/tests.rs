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
    let (candidates, _) = collect(&[root.path().to_path_buf()], &[]).unwrap();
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

/// A job inside a VM leases its build directory where the host cannot see
/// the lock. Its heartbeat tells the host evictor that the job is alive.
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
        .set_times(
            FileTimes::new().set_modified(
                SystemTime::now() - consts::HEARTBEAT_MAX_AGE - Duration::from_secs(1),
            ),
        )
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

    assert_eq!(evict(&scanned[0]).unwrap(), 0);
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
    let scanned = candidate_entries(root.path(), &[]).unwrap().entries;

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

    assert_eq!(build_roots(root.path()).unwrap(), expected);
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
        let source = extra.join("checkout");
        fs::create_dir(&source).unwrap();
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
