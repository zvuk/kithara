use std::{
    fs,
    path::{Path, PathBuf},
};

use tempfile::TempDir;

use super::BuildDir;
use crate::{
    ci::{build_cache, build_dir::fixture::git_checkout},
    consts,
};

fn alias(root: &Path) -> PathBuf {
    root.join("build")
}

fn enter_in(alias: &Path, slots: &Path, lane: &str) -> anyhow::Result<(BuildDir, TempDir)> {
    let checkout = git_checkout(&[]);
    let mut build = BuildDir::acquire(&super::TREE, alias, slots, lane, consts::GARBAGE_WINDOW)?;
    build.claim_after(checkout.path(), || Ok(()))?;
    Ok((build, checkout))
}

fn enter(alias: &Path, lane: &str) -> anyhow::Result<(BuildDir, TempDir)> {
    enter_in(alias, alias.parent().unwrap(), lane)
}

#[test]
fn entering_points_the_alias_at_the_build_directory() {
    let root = tempfile::tempdir().unwrap();

    let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

    assert_eq!(build.path(), &root.path().join("lint-0"));
    assert_eq!(fs::read_link(alias(root.path())).unwrap(), build.path());
    assert!(build.path().join(xtask::lease::FILE).is_file());
}

#[test]
fn entering_a_slot_removes_the_timing_reports_an_earlier_job_left() {
    let root = tempfile::tempdir().unwrap();
    let slot = root.path().join("lint-0");
    let timings = slot.join("cargo-timings");
    let nested_timings = slot.join("nested/cargo-timings");
    fs::create_dir_all(&timings).unwrap();
    fs::create_dir_all(&nested_timings).unwrap();
    fs::write(timings.join("cargo-timing.html"), "earlier report").unwrap();
    fs::write(
        nested_timings.join("cargo-timing.html"),
        "earlier nested report",
    )
    .unwrap();
    fs::create_dir_all(slot.join("debug")).unwrap();
    let keep = slot.join("debug/keep");
    fs::write(&keep, "build file").unwrap();

    let (_build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

    assert!(
        !timings.exists(),
        "the earlier job's timing directory must go"
    );
    assert!(
        !nested_timings.exists(),
        "the earlier job's nested timing directory must go"
    );
    assert!(keep.is_file(), "slot entry must keep the build file");
}

#[test]
fn the_next_build_re_points_the_alias_and_keeps_the_last_one() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("lint-0/debug")).unwrap();
    drop(enter(&alias(root.path()), "lint").unwrap());

    let (usdt, _checkout) = enter(&alias(root.path()), "usdt").unwrap();

    assert_eq!(fs::read_link(alias(root.path())).unwrap(), usdt.path());
    assert!(root.path().join("lint-0/debug").is_dir());
}

#[test]
fn a_held_slot_sends_the_next_job_of_the_lane_to_the_next_slot() {
    let slots = tempfile::tempdir().unwrap();
    let [first, second, third] = [(); 3].map(|()| tempfile::tempdir().unwrap());

    let (held, _checkout) = enter_in(&alias(first.path()), slots.path(), "lint").unwrap();
    let (beside, _beside) = enter_in(&alias(second.path()), slots.path(), "lint").unwrap();

    assert_eq!(held.path(), &slots.path().join("lint-0"));
    assert_eq!(beside.path(), &slots.path().join("lint-1"));
    assert_eq!(fs::read_link(alias(first.path())).unwrap(), held.path());
    assert_eq!(fs::read_link(alias(second.path())).unwrap(), beside.path());

    drop(held);
    let (again, _again) = enter_in(&alias(third.path()), slots.path(), "lint").unwrap();
    assert_eq!(again.path(), &slots.path().join("lint-0"));
}

#[test]
fn an_entered_build_directory_is_leased() {
    let root = tempfile::tempdir().unwrap();

    let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

    assert!(
        xtask::lease::PROTOCOL
            .evict(build.path())
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_directory_at_the_alias_is_moved_aside_for_the_build_cache_to_remove() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(alias(root.path()).join("debug")).unwrap();

    let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

    assert_eq!(fs::read_link(alias(root.path())).unwrap(), build.path());
    let moved: Vec<_> = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("debug").is_dir())
        .collect();
    let [moved] = moved.as_slice() else {
        panic!("the build at the alias is moved, not copied or lost: {moved:?}");
    };
    drop(build);
    build_cache::enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();
    assert!(!moved.exists(), "{} is left behind", moved.display());
}

#[test]
fn a_lane_is_one_plain_name_that_is_not_hidden() {
    let root = tempfile::tempdir().unwrap();
    for lane in ["", ".evicting-lint", "lint/flash-off", ".."] {
        assert!(
            enter(&alias(root.path()), lane).is_err(),
            "`{lane}` is not a lane"
        );
    }
}

#[test]
fn an_alias_is_named_build() {
    let root = tempfile::tempdir().unwrap();

    let error = enter(&root.path().join("target"), "lint").unwrap_err();

    assert!(format!("{error:#}").contains("build"), "{error:#}");
}

#[test]
fn entering_a_slot_leases_its_existing_apple_derived_data_sibling() {
    let root = tempfile::tempdir().unwrap();
    let slot = root.path().join("apple-ios-0");
    let derived = build_cache::apple_derived_data_beside(&slot).unwrap();
    fs::create_dir_all(derived.join("ModuleCache.noindex")).unwrap();
    fs::write(derived.join("ModuleCache.noindex/cache.pcm"), b"warm").unwrap();

    let (build, _checkout) = enter(&alias(root.path()), "apple-ios").unwrap();
    assert_eq!(build.path(), &slot);
    assert!(xtask::lease::PROTOCOL.evict(&derived).unwrap().is_none());

    build_cache::enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
    assert!(derived.join("ModuleCache.noindex/cache.pcm").is_file());

    drop(build);
    build_cache::enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
    assert!(!derived.exists());
}

#[cfg(unix)]
#[test]
fn entering_a_slot_does_not_create_or_follow_symlinked_apple_derived_data() {
    let root = tempfile::tempdir().unwrap();
    let slot = root.path().join("lint-0");
    let derived = build_cache::apple_derived_data_beside(&slot).unwrap();

    let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();
    assert!(!derived.exists());
    drop(build);

    let outside = root.path().join("external");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &derived).unwrap();
    let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();
    assert!(!outside.join(xtask::lease::FILE).exists());
    drop(build);
}
