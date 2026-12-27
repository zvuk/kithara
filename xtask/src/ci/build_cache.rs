use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
#[cfg(test)]
pub(crate) use kithara_devtools::cargo::build_cache::lock_beside;
use kithara_devtools::{cargo::build_cache::Reclamation, lease, lock::FileLock};
use tracing::info;

use super::{
    build_dir::{Claim, claim_beside_alias},
    capacity::Accounting,
    environment::CacheTrust,
};
use crate::consts as settings;

mod consts {
    use kithara_devtools::cargo::build_cache::{BuildCache, CargoLocks};

    use crate::consts as settings;

    pub(in crate::ci) const CACHE: BuildCache = BuildCache {
        poll: settings::JOB_ROOM_POLL,
        protocol: xtask::lease::PROTOCOL,
        lease_file: xtask::lease::FILE,
        heartbeat: xtask::lease::HEARTBEAT,
        locks: CargoLocks {
            name: settings::CARGO_LOCK,
            depth: settings::CARGO_LOCK_DEPTH,
        },
        heartbeat_max_age: settings::HEARTBEAT_MAX_AGE,
        lease_depth: settings::LEASE_DEPTH,
        evicting_prefix: settings::EVICTING_PREFIX,
        apple_derived_data_dir: settings::APPLE_DERIVED_DATA_DIR,
        ios_build_retention_marker: settings::IOS_BUILD_RETENTION_MARKER,
        ios_build_retention: settings::IOS_BUILD_RETENTION,
        build_alias: settings::BUILD_ALIAS,
        xtask_build: settings::XTASK_BUILD,
    };
}

pub(super) use consts::CACHE;

pub(super) fn hold_cargo_locks(entry: &Path) -> Result<Option<Vec<FileLock>>> {
    CACHE.locks.hold_cargo_locks(entry)
}

pub(crate) fn build_roots(root: &Path) -> Result<Vec<PathBuf>> {
    CACHE.build_roots(root)
}

pub(crate) fn reclaim_at_least(target_dirs: &[PathBuf], bytes_needed: u64) -> Result<()> {
    CACHE.reclaim_at_least(target_dirs, bytes_needed)
}

pub(crate) fn apple_derived_data_beside(entry: &Path) -> Option<PathBuf> {
    CACHE.apple_derived_data_beside(entry)
}

pub(crate) fn retain_ios_build(target: &Path) -> Result<()> {
    CACHE.retain_ios_build(target)
}

pub(crate) fn release_ios_build(target: &Path) -> Result<()> {
    CACHE.release_ios_build(target)
}

pub(crate) fn enforce_budget(target_dirs: &[PathBuf], budget_bytes: u64) -> Result<Accounting> {
    enforce_budget_preserving(target_dirs, budget_bytes, &[])
}

pub(crate) fn enforce_budget_preserving(
    target_dirs: &[PathBuf],
    budget_bytes: u64,
    preserved_roots: &[PathBuf],
) -> Result<Accounting> {
    let usage = CACHE.enforce_budget_preserving(target_dirs, budget_bytes, preserved_roots)?;
    Ok(Accounting {
        configured_target_bytes: Some(budget_bytes),
        physical_bytes: Some(
            usage
                .protected_bytes
                .saturating_add(usage.reclaimable_bytes),
        ),
        logical_bytes: Some(usage.logical_bytes),
        protected_bytes: Some(usage.protected_bytes),
        reclaimable_bytes: Some(usage.reclaimable_bytes),
    })
}

pub(crate) fn admit(
    volume: &Path,
    searched: &[&Path],
    roots: &dyn Fn() -> Result<Vec<PathBuf>>,
    required: u64,
    wait: Duration,
) -> Result<()> {
    CACHE.admit(
        volume,
        searched,
        &Reclamation::Search(roots),
        required,
        wait,
    )
}

pub(crate) fn admit_for_job(
    volume: &Path,
    searched: &[&Path],
    roots: &dyn Fn() -> Result<Vec<PathBuf>>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<()> {
    let (required, wait) = job_room(var)?;
    admit(volume, searched, roots, required, wait)
}

fn job_room(var: &dyn Fn(&str) -> Option<OsString>) -> Result<(u64, Duration)> {
    let told = |name: &str| {
        var(name)
            .and_then(|value| value.into_string().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .with_context(|| {
                format!("a CI job told its build root must be told {name} as a whole number")
            })
    };
    Ok((
        told(settings::JOB_ROOM_BYTES_ENV)?,
        Duration::from_secs(told(settings::JOB_ROOM_WAIT_ENV)?),
    ))
}

pub(crate) fn admit_lane(slots: &Path, var: &dyn Fn(&str) -> Option<OsString>) -> Result<()> {
    let (required, wait) = job_room(var)?;
    fs::create_dir_all(slots)
        .with_context(|| format!("create CI lane slots {}", slots.display()))?;
    CACHE.admit(slots, &[slots], &Reclamation::Disabled, required, wait)
}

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
    let mut searched: Vec<PathBuf> = ["CARGO_TARGET_DIR", settings::BUILD_SLOTS_ENV]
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

#[derive(Debug)]
pub(crate) struct HeldTarget {
    _sources: Option<Claim>,
    _lease: lease::Lease,
}

pub(crate) fn hold_target(
    checkout: &Path,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<HeldTarget>> {
    var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .filter(|target| target.file_name() != Some(OsStr::new(settings::BUILD_ALIAS)))
        .map(|target| {
            if super::ci_in(var) {
                let directory = collection_directory(&target)?;
                if let Some(_idle) = xtask::lease::PROTOCOL.evict(&directory)
                    .with_context(|| format!("fence idle CI target {}", target.display()))?
                {
                    super::build_dir::collect_garbage(&directory, settings::GARBAGE_WINDOW)?;
                } else {
                    info!(path = %target.display(), "keeping build units while a job holds the target");
                }
            }
            let lease =
                xtask::lease::PROTOCOL.hold(&target).with_context(|| format!("lease {}", target.display()))?;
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

pub(crate) fn budget_roots(workspaces: &Path, cache: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = build_roots(workspaces)?;
    roots.extend(previous_build_roots(cache)?);
    Ok(roots)
}

pub(crate) fn previous_build_roots(cache: &Path) -> Result<Vec<PathBuf>> {
    let slots = cache.join(settings::PREVIOUS_TARGET_SLOTS);
    let mut roots: Vec<PathBuf> = slots.is_dir().then_some(slots).into_iter().collect();
    let bootstrap = cache.join(settings::PREVIOUS_BOOTSTRAP);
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

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::{fs::File, time::SystemTime};

    use super::*;
    use crate::ci::build_dir::fixture::git_checkout;

    #[test]
    fn ios_build_retention_covers_one_day() {
        assert_eq!(CACHE.ios_build_retention, Duration::from_secs(24 * 60 * 60));
    }

    #[test]
    fn lane_admission_retains_missing_configuration_errors() {
        let root = tempfile::tempdir().unwrap();
        let slots = root.path().join("slots");
        let error = admit_lane(&slots, &|_| None).unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains(settings::JOB_ROOM_BYTES_ENV));
        assert!(!message.contains("reclamation is disabled"));
        assert!(!message.contains("executor cleanup safety"));
        assert!(!slots.exists());
    }

    #[test]
    fn lane_admission_retains_the_filesystem_error() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        fs::write(&file, "keep").unwrap();
        let error = admit_lane(&file, &|name| match name {
            settings::JOB_ROOM_BYTES_ENV | settings::JOB_ROOM_WAIT_ENV => Some("0".into()),
            _ => None,
        })
        .unwrap_err();
        let message = format!("{error:#}");

        assert!(error.downcast_ref::<io::Error>().is_some());
        assert!(message.contains(file.to_str().unwrap()));
        assert!(!message.contains("reclamation is disabled"));
        assert!(!message.contains("executor cleanup safety"));
    }

    fn build_dir(root: &Path, id: &str, bytes: usize) -> PathBuf {
        let dir = root.join(id);
        let profile = dir.join("debug");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("artifact"), vec![0_u8; bytes]).unwrap();
        dir
    }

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

    #[test]
    fn held_builds_are_protected_and_charged_against_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let held = build_dir(root.path(), "lint-0", 256);
        let idle = build_dir(root.path(), "lint-1", 512);
        let held_lease = xtask::lease::PROTOCOL.hold(&held).unwrap();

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
                build_dir(root.path(), settings::XTASK_BUILD, 64);
            }
            let held = xtask::lease::PROTOCOL.hold(root.path()).unwrap();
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
            (true, format!("{}mounted", settings::EVICTING_PREFIX)),
        ] {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join(name);
            fs::create_dir(&root).unwrap();
            fs::write(root.join(".rustc_info.json"), "{}").unwrap();
            fs::write(root.join(xtask::lease::FILE), "").unwrap();
            let build = build_dir(&root, settings::XTASK_BUILD, 128);
            let held = xtask::lease::PROTOCOL.hold(&build).unwrap();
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
            assert!(root.join(xtask::lease::FILE).is_file());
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
        for name in ["Cargo.toml", ".rustc_info.json", xtask::lease::FILE] {
            fs::write(nested_source.join(name), "source metadata").unwrap();
        }
        let build = build_dir(&checkout, "target-stress", 100);
        fs::write(build.join(".rustc_info.json"), "{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&build, checkout.join("target-link")).unwrap();
        let held = xtask::lease::PROTOCOL.hold(&build).unwrap();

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
        let _lease = xtask::lease::PROTOCOL.hold(&held).unwrap();

        enforce_budget(&[missing.clone(), root.path().to_path_buf()], 0).unwrap();

        assert!(!idle.exists());
        assert!(held.join("debug/artifact").is_file());
        assert!(!missing.exists());
    }

    #[test]
    fn named_build_admission_reclaims_only_idle_outputs_and_preserves_sources() {
        let checkout = git_checkout(&[("Cargo.toml", "[workspace]\n")]);
        let build = build_dir(checkout.path(), "target-stress", 4096);
        let idle = build_dir(checkout.path(), "target-old", 4096);
        for path in [&build, &idle] {
            fs::write(path.join(".rustc_info.json"), "{}").unwrap();
        }
        drop(xtask::lease::PROTOCOL.hold(&idle).unwrap());
        let held = xtask::lease::PROTOCOL.hold(&build).unwrap();
        let source = checkout.path().join("source/preserved.rs");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "source bytes").unwrap();

        let error = admit_named_build(&build, &|name| match name {
            "CARGO_TARGET_DIR" => Some(checkout.path().as_os_str().to_owned()),
            settings::JOB_ROOM_BYTES_ENV => Some(u64::MAX.to_string().into()),
            settings::JOB_ROOM_WAIT_ENV => Some("0".into()),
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
        let held = xtask::lease::PROTOCOL.hold(&build).unwrap();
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
        let bootstrap = cache.path().join(settings::PREVIOUS_BOOTSTRAP);
        let store = bootstrap.join("macos-aarch64/kache/store");
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index"), b"compiler index").unwrap();
        fs::write(store.join("blob"), b"compiler artifact").unwrap();
        let build = build_dir(&bootstrap.join("review"), "target-macos-aarch64-0", 4096);
        let slot = build_dir(
            &cache.path().join(settings::PREVIOUS_TARGET_SLOTS),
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
        std::os::unix::fs::symlink("lint", expected[0].join(settings::BUILD_ALIAS)).unwrap();
        build_dir(&expected[1], settings::XTASK_BUILD, 1);
        fs::create_dir_all(root.path().join("runner-c/0/disrupt/unrelated/debug")).unwrap();

        assert_eq!(build_roots(root.path()).unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn a_gitlab_jobs_build_root_is_hidden_beside_its_checkout_and_budgeted() {
        let builds = tempfile::tempdir().unwrap();
        let checkout = builds.path().join("runner/0/disrupt/kithara");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("Cargo.toml"), b"").unwrap();
        let root = checkout.with_file_name(".kithara-target");
        build_dir(&root, "lint", 1);
        std::os::unix::fs::symlink("lint", root.join(settings::BUILD_ALIAS)).unwrap();
        let root = fs::canonicalize(&root).unwrap();

        assert_eq!(root.parent(), fs::canonicalize(&checkout).unwrap().parent());
        assert!(
            root.file_name()
                .unwrap()
                .as_encoded_bytes()
                .starts_with(b"."),
            "{} is not hidden",
            root.display()
        );
        let found: Vec<PathBuf> = build_roots(builds.path())
            .unwrap()
            .iter()
            .map(|found| fs::canonicalize(found).unwrap())
            .collect();
        assert_eq!(found, [root]);
    }

    #[test]
    fn a_build_alias_is_not_leased_through() {
        let root = tempfile::tempdir().unwrap();
        let alias = root.path().join(settings::BUILD_ALIAS);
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

    #[cfg(unix)]
    #[test]
    fn a_ci_job_claims_the_directory_it_names_beside_the_alias() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("lint", root.path().join(settings::BUILD_ALIAS)).unwrap();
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
            named.join(settings::SOURCES_RECORD).is_file(),
            "the job built in its directory without claiming it"
        );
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
        let old_time = SystemTime::now() - settings::GARBAGE_WINDOW * 2;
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
        let scratch = target.path().join(settings::BUILD_SCRATCH).join("in-use");
        fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        fs::write(&scratch, b"active fixture").unwrap();
        let first = xtask::lease::PROTOCOL.hold(target.path()).unwrap();
        let second = hold_target(checkout.path(), &|name| match name {
            "CARGO_TARGET_DIR" => Some(target.path().as_os_str().to_owned()),
            "CI" => Some(OsString::from("true")),
            _ => None,
        })
        .unwrap();
        assert_eq!(fs::read(&scratch).unwrap(), b"active fixture");
        assert!(
            xtask::lease::PROTOCOL
                .evict(target.path())
                .unwrap()
                .is_none()
        );
        drop((first, second));
        assert!(
            xtask::lease::PROTOCOL
                .evict(target.path())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_local_target_keeps_its_scratch() {
        let checkout = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let scratch = target.path().join(settings::BUILD_SCRATCH).join("local");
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
