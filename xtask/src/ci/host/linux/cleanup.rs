use std::{
    collections::BTreeSet,
    fmt::Display,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use tracing::info;

use super::{container::Container, profile::LinuxHost};
use crate::{
    ci::{build_cache, process::Process},
    consts,
};

/// Reclaim what this project left behind, and nothing else.
///
/// The machine is shared: other stacks keep images and volumes here, so a
/// blanket `docker system prune` would take theirs. A live cache stays and is
/// held to a budget instead: the per-runner build roots under the configured
/// cache root are trimmed here, `kithara-ci-fixtures` is what this exists to
/// protect, and Cargo home is never touched. Unattached project volumes remain
/// live while the host declares them; only undeclared leftovers are reclaimed.
///
/// What to keep is named by the caller rather than read from the pins, because
/// this runs from a timer and the pins move with the repository. Read there,
/// a bumped pin nobody has installed yet would name the running fleet's image
/// as superseded and take it out from under the services.
pub(super) fn run(process: &Process, host: &LinuxHost, keep: &[String]) -> Result<()> {
    // Every project image would be superseded by an empty list, and this is
    // the one caller whose mistakes are unattended.
    let image = keep
        .first()
        .context("cleanup was given no image to keep; reinstall the services to name them")?;

    // Each step reclaims a store of its own, and the build-cache budget is the
    // one a job's room depends on, so it goes first. Chained, a compiler store
    // kache could not collect left every build cache over its budget for as
    // long as the store stayed broken. A step that fails leaves only its own
    // store to the next tick, and its failure is still this tick's result, so
    // the unit reports it.
    every_step([
        (
            "hold the build caches to their budget",
            hold_build_caches(host),
        ),
        (
            "prune stale runner temp trees",
            reclaim_stale_runner_temps(host),
        ),
        (
            "remove superseded project images",
            reclaim_images(process, keep),
        ),
        (
            "remove dead project volumes",
            reclaim_volumes(process, host),
        ),
        (
            "collect the local compiler stores",
            reclaim_compiler_stores(process, host, image),
        ),
    ])
    .context("cleanup left work undone")
}

/// Immediately reclaim superseded project images, dangling layers, orphaned
/// volumes, and old `BuildKit` cache after `ci host provision` builds new
/// images, without waiting for the periodic cleanup timer.
pub(super) fn reclaim_docker_after_provision(
    process: &Process,
    host: &LinuxHost,
    keep: &[String],
) -> Result<()> {
    every_step([
        (
            "remove superseded project images",
            reclaim_images(process, keep),
        ),
        (
            "remove dead project volumes",
            reclaim_volumes(process, host),
        ),
    ])
    .context("post-provision Docker reclaim left work undone")
}

/// Every step's outcome, failing with each step that left work undone.
fn every_step<S: Display>(steps: impl IntoIterator<Item = (S, Result<()>)>) -> Result<()> {
    let failures: Vec<String> = steps
        .into_iter()
        .filter_map(|(step, outcome)| outcome.err().map(|error| format!("{step}: {error:#}")))
        .collect();
    if failures.is_empty() {
        return Ok(());
    }
    bail!("{}", failures.join("; "))
}

fn reclaim_images(process: &Process, keep: &[String]) -> Result<()> {
    let listed = process.capture(
        "docker",
        &[
            "images",
            "kithara-ci*",
            "--format",
            "{{.Repository}}:{{.Tag}}",
        ],
        "list project images",
    )?;
    let superseded = superseded(&listed, keep);
    for image in &superseded {
        process.best_effort("docker", &["rmi", image], "remove a superseded image");
    }
    let label_filter = format!("label={}", consts::DOCKER_PROJECT_LABEL);
    process.best_effort(
        "docker",
        &["image", "prune", "--force", "--filter", &label_filter],
        "prune dangling project images",
    );
    info!(
        removed = superseded.len(),
        kept = keep.len(),
        "superseded project images removed"
    );
    Ok(())
}

/// Remove runner `_temp` entries older than 24 hours so large one-off job
/// artifacts (e.g. nightly stress outputs) do not sit on disk until the next
/// job on that runner starts.
///
/// Refuses to traverse symlinked ancestors or symlinked `_temp` directories,
/// and verifies canonical containment under `workspaces` before deleting.
fn reclaim_stale_runner_temps(host: &LinuxHost) -> Result<()> {
    const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
    let now = SystemTime::now();
    let workspaces_root = host.cache_root.join("workspaces");
    if !is_real_directory(&workspaces_root)? {
        return Ok(());
    }
    let canonical_workspaces = workspaces_root
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", workspaces_root.display()))?;
    for runner in &host.runners {
        let runner_dir = workspaces_root.join(&runner.name);
        if !is_real_directory(&runner_dir)? {
            continue;
        }
        let temp_dir = runner_dir.join("_temp");
        if !is_real_directory(&temp_dir)? {
            continue;
        }
        let canonical_temp = temp_dir
            .canonicalize()
            .with_context(|| format!("canonicalizing {}", temp_dir.display()))?;
        if !canonical_temp.starts_with(&canonical_workspaces) {
            tracing::warn!(
                path = %temp_dir.display(),
                "skipping runner temp directory outside workspaces root"
            );
            continue;
        }
        for entry in fs::read_dir(&temp_dir)
            .with_context(|| format!("reading runner temp directory {}", temp_dir.display()))?
        {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            let modified = metadata.modified().context("reading modification time")?;
            if now.duration_since(modified).unwrap_or_default() <= MAX_AGE {
                continue;
            }
            info!(path = %path.display(), "removing stale runner temp entry");
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                fs::remove_dir_all(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
            } else {
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            }
        }
    }
    Ok(())
}

fn is_real_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            tracing::warn!(path = %path.display(), "refusing to traverse symlinked CI directory");
            Ok(false)
        }
        Ok(metadata) => Ok(metadata.file_type().is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

/// The volumes no container holds, and Docker's old build cache.
fn reclaim_volumes(process: &Process, host: &LinuxHost) -> Result<()> {
    let dangling = process.capture(
        "docker",
        &[
            "volume",
            "ls",
            "--filter",
            "name=kithara-ci",
            "--filter",
            "dangling=true",
            "--format",
            "{{.Name}}",
        ],
        "list this project's unattached volumes",
    )?;
    let orphans = orphaned_volumes(&dangling, host);
    for volume in &orphans {
        process.best_effort("docker", &["volume", "rm", volume], "remove a dead volume");
    }
    info!(removed = orphans.len(), "dead project volumes removed");

    process.best_effort(
        "docker",
        &[
            "builder",
            "prune",
            "--force",
            "--filter",
            &format!(
                "until={BUILD_CACHE_AGE}",
                BUILD_CACHE_AGE = consts::BUILD_CACHE_AGE
            ),
        ],
        "prune the build cache",
    );
    Ok(())
}

fn hold_build_caches(host: &LinuxHost) -> Result<()> {
    let mounts: Vec<PathBuf> = host
        .runners
        .iter()
        .flat_map(|runner| Container::mounts(host, runner))
        .map(|(source, _)| PathBuf::from(source))
        .filter(|source| source.is_absolute())
        .collect();
    build_cache::enforce_budget_preserving(
        &target_dirs(host)?,
        host.build_cache_budget_bytes()?,
        &mounts,
    )?;
    Ok(())
}

// Automatic GC protects recent imports for six hours above the size limit.
// The installed image's CLI applies the host budget without that retention.
// Each store is collected on its own, so a store kache cannot collect leaves
// the others to theirs.
fn reclaim_compiler_stores(process: &Process, host: &LinuxHost, image: &str) -> Result<()> {
    every_step(compiler_stores(host)?.into_iter().map(|store| {
        let outcome = collect_compiler_store(process, host, image, &store);
        (store.display().to_string(), outcome)
    }))
}

fn collect_compiler_store(
    process: &Process,
    host: &LinuxHost,
    image: &str,
    store: &Path,
) -> Result<()> {
    let report = process.capture(
        "docker",
        &[
            "run",
            "--rm",
            "--init",
            "--pull=never",
            "--network=none",
            &format!("--user={user}:{user}", user = consts::JOB_USER),
            "--read-only",
            "--tmpfs=/tmp:rw,nosuid,nodev",
            "--volume",
            &format!("{}:/store:rw", store.display()),
            "--env=HOME=/tmp",
            "--env=KACHE_CONFIG=/dev/null",
            "--env=KACHE_HOST_CONFIG=/dev/null",
            "--env=KACHE_LOCAL_ONLY=1",
            "--env=KACHE_CACHE_DIR=/store",
            "--env=KACHE_RUNTIME_DIR=/tmp/kache",
            "--env=KACHE_PREFETCH_ENABLED=false",
            &format!("--env=KACHE_MAX_SIZE={}", host.compiler_cache_size),
            "--entrypoint=/usr/bin/ionice",
            image,
            "-c",
            "3",
            "/usr/bin/nice",
            "-n",
            "15",
            "kache",
            "gc",
        ],
        "collect the local compiler store",
    )?;
    info!(path = %store.display(), %report, "local compiler store collected");
    Ok(())
}

fn compiler_stores(host: &LinuxHost) -> Result<BTreeSet<PathBuf>> {
    let mut stores = BTreeSet::new();
    let compiler_root = host.compiler_cache_root();
    if !compiler_root.is_dir() {
        return Ok(stores);
    }
    ensure!(
        !compiler_root.is_symlink(),
        "compiler store root is a symlink: {}",
        compiler_root.display()
    );
    let root = compiler_root.canonicalize()?;
    for runner in &host.runners {
        let store = Container::kache(host, runner).join(consts::KACHE_STORE);
        let index = store.join("index.db");
        ensure!(
            !store.is_symlink() && !index.is_symlink(),
            "compiler store contains a symlink: {}",
            store.display()
        );
        if !index.is_file() {
            continue;
        }
        let store = store.canonicalize()?;
        ensure!(
            store.starts_with(&root),
            "compiler store is outside its owned compiler root: {}",
            store.display()
        );
        stores.insert(store);
    }
    Ok(stores)
}

/// Which of the project's images nothing on this machine is installed to run.
fn superseded<'a>(listed: &'a str, keep: &[String]) -> Vec<&'a str> {
    listed
        .lines()
        .map(str::trim)
        .filter(|image| !image.is_empty() && is_project_image(image))
        .filter(|image| !keep.iter().any(|kept| kept == image))
        .collect()
}

fn is_project_image(image: &str) -> bool {
    let repo = image.split_once(':').map_or(image, |(repo, _)| repo);
    repo == "kithara-ci" || repo.starts_with("kithara-ci-")
}

/// Unattached project volumes that the current host no longer declares.
fn orphaned_volumes<'a>(listed: &'a str, host: &LinuxHost) -> Vec<&'a str> {
    let declared = host
        .runners
        .iter()
        .flat_map(|runner| Container::mounts(host, runner))
        .filter_map(|(source, _)| (Container::mount_type(&source) == "volume").then_some(source))
        .collect::<BTreeSet<_>>();
    listed
        .lines()
        .map(str::trim)
        .filter(|volume| !volume.is_empty() && !declared.contains(*volume))
        .collect()
}

/// Where the live build caches sit on disk, so their contents can be held to a
/// budget: each runner's build root, which holds its xtask bootstrap and the
/// builds its jobs name, each scope's lane slots, and the lane directories and
/// xtask bootstraps `production/main` keeps until this layout replaces its
/// own. One budget over both is what keeps two layouts on one disk inside one
/// ceiling.
fn target_dirs(host: &LinuxHost) -> Result<Vec<PathBuf>> {
    let lanes = host.cache_root.join(consts::PREVIOUS_LANES);
    let mut dirs: Vec<PathBuf> = host
        .runners
        .iter()
        .flat_map(|runner| {
            [
                Container::build_root(host, runner),
                Container::build_slots(host, runner),
            ]
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    dirs.extend(build_cache::previous_build_roots(
        &lanes.join(consts::PREVIOUS_CACHE_ROOT),
    )?);
    dirs.extend(build_cache::build_roots(
        &host.cache_root.join("workspaces"),
    )?);
    dirs.push(lanes);
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::{collections::BTreeMap, os::unix::fs::symlink};
    use std::{fs, path::Path};

    use super::*;

    fn keep(images: &[&str]) -> Vec<String> {
        images.iter().map(|image| (*image).to_owned()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn compiler_collection_covers_shared_stores_once_without_the_network() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        host.compiler_cache_size = "3G".into();
        let mut expected = BTreeSet::new();
        for runner in &host.runners {
            let store = Container::kache(&host, runner).join(consts::KACHE_STORE);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
            expected.insert(store);
        }
        crate::testing::install_double(directory.path(), "docker");
        let trace = directory.path().join("calls");
        let paths = std::env::join_paths(std::iter::once(directory.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let process = Process::new(
            directory.path(),
            BTreeMap::from([
                ("PATH".into(), paths),
                ("KITHARA_TEST_TRACE".into(), trace.clone().into_os_string()),
                ("KITHARA_TEST_STDOUT".into(), "{\"success\":true}".into()),
            ]),
        );
        reclaim_compiler_stores(&process, &host, "installed:reviewed").unwrap();
        let calls = fs::read_to_string(trace).unwrap();
        assert_eq!(calls.lines().count(), expected.len());
        for store in expected {
            assert!(calls.contains(&format!("{}:/store:rw", store.display())));
        }
        for call in calls.lines() {
            assert!(call.contains("--network=none"));
            assert!(call.contains("--pull=never"));
            assert!(call.contains("--env=KACHE_MAX_SIZE=3G"));
            assert!(call.contains("--env=KACHE_LOCAL_ONLY=1"));
            assert!(call.contains("--user=1000:1000"));
            assert!(call.contains("installed:reviewed"));
            assert!(call.ends_with("kache gc"));
            assert!(!call.contains("AWS_"));
        }
    }

    /// A job's room depends on the build-cache budget, so a compiler store
    /// kache cannot collect must not leave the builds unheld, and the tick
    /// still answers for the store it left.
    #[cfg(unix)]
    #[test]
    fn a_compiler_store_that_fails_to_collect_leaves_the_builds_held_to_their_budget() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        for runner in &host.runners {
            fs::create_dir_all(Container::build_root(&host, runner)).unwrap();
            fs::create_dir_all(Container::build_slots(&host, runner)).unwrap();
            let store = Container::kache(&host, runner).join(consts::KACHE_STORE);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
        }
        fs::create_dir_all(host.cache_root.join(consts::PREVIOUS_LANES)).unwrap();
        // Only a budget pass removes an eviction's leftover, so its absence is
        // what says the pass ran.
        let leftover = Container::build_root(&host, &host.runners[0])
            .join(format!("{}lane", consts::EVICTING_PREFIX));
        fs::create_dir_all(&leftover).unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        crate::testing::install_script(
            &bin.join("docker"),
            "#!/bin/sh\nif [ \"$1\" = run ]; then exit 1; fi\n",
        );
        let paths = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let process = Process::new(directory.path(), BTreeMap::from([("PATH".into(), paths)]));

        let error = run(&process, &host, &keep(&["installed:reviewed"]))
            .expect_err("a store kache could not collect fails the tick");

        assert!(
            !leftover.exists(),
            "the builds are held to their budget after the compiler collection failed"
        );
        assert!(
            format!("{error:#}").contains("collect the local compiler stores"),
            "the failure names the step that left work undone: {error:#}"
        );
    }

    /// Each scope's store is its own: one kache cannot collect must not leave
    /// the others uncollected.
    #[cfg(unix)]
    #[test]
    fn a_store_kache_cannot_collect_leaves_the_other_stores_collected() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let stores: BTreeSet<PathBuf> = host
            .runners
            .iter()
            .map(|runner| Container::kache(&host, runner).join(consts::KACHE_STORE))
            .collect();
        assert!(stores.len() > 1, "the fixture has more than one scope");
        for store in &stores {
            fs::create_dir_all(store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
        }
        let mut stores = stores.into_iter();
        let broken = stores.next().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let trace = directory.path().join("collected");
        crate::testing::install_script(
            &bin.join("docker"),
            &format!(
                "#!/bin/sh\ncase \"$*\" in *'{}:'*) exit 1 ;; esac\nprintf '%s\\n' \"$*\" >> '{}'\n",
                broken.display(),
                trace.display()
            ),
        );
        let paths = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let process = Process::new(directory.path(), BTreeMap::from([("PATH".into(), paths)]));

        let error = reclaim_compiler_stores(&process, &host, "installed:reviewed")
            .expect_err("a store kache could not collect fails the step");

        let collected = fs::read_to_string(&trace).unwrap_or_default();
        for store in stores {
            assert!(
                collected.contains(&format!("{}:/store:rw", store.display())),
                "{} is collected after {} failed",
                store.display(),
                broken.display()
            );
        }
        assert!(
            format!("{error:#}").contains(&broken.display().to_string()),
            "the failure names the store left uncollected: {error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn compiler_collection_refuses_a_store_outside_its_cache_root() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        fs::create_dir_all(&host.cache_root).unwrap();
        symlink(outside.path(), host.cache_root.join(consts::KACHE_DIR)).unwrap();
        let store = Container::kache(&host, &host.runners[0]).join(consts::KACHE_STORE);
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index.db"), []).unwrap();
        assert!(compiler_stores(&host).is_err());
    }

    #[test]
    fn collection_uses_the_declared_compiler_volume_without_a_build_cache() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("build-cache");
        host.compiler_cache_root = Some(directory.path().join("compiler-cache"));
        let mut expected = BTreeSet::new();
        for runner in &host.runners {
            let store = Container::kache(&host, runner).join(consts::KACHE_STORE);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
            expected.insert(store.canonicalize().unwrap());
        }

        assert_eq!(compiler_stores(&host).unwrap(), expected);
        assert!(!host.cache_root.exists());
    }

    #[test]
    fn an_idle_native_worker_keeps_declared_fixtures_and_reclaims_only_undeclared_orphans() {
        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::gitlab_fixture();
        host.cache_root = directory.path().join("cache");
        host.compiler_cache_root = Some(directory.path().join("compiler"));
        assert!(host.runners.iter().all(|runner| matches!(
            runner.target,
            super::super::profile::RunnerTarget::Gitlab { .. }
        )));
        assert!(host.runners.iter().all(|runner| {
            Container::mounts(&host, runner)
                .iter()
                .any(|(source, destination)| {
                    source == "kithara-ci-fixtures" && *destination == "/cache/fixtures"
                })
        }));
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["docker", "volume", "ls"],
                "kithara-ci-fixtures\nkithara-ci-target-obsolete\n",
            ),
        );
        run(&process, &host, &keep(&["installed:reviewed"])).unwrap();
        let recorded = process.recorded().unwrap();
        let removed = recorded
            .steps()
            .iter()
            .filter(|step| {
                step.program == "docker"
                    && step.args.first().is_some_and(|arg| arg == "volume")
                    && step.args.get(1).is_some_and(|arg| arg == "rm")
            })
            .map(|step| step.args[2].as_str())
            .collect::<Vec<_>>();
        assert_eq!(removed, ["kithara-ci-target-obsolete"]);
    }

    #[test]
    fn an_undeclared_volume_no_container_holds_is_reclaimed() {
        let dangling = "kithara-ci-target\n\nkithara-ci-target-gerasim13-99\n";
        assert_eq!(
            orphaned_volumes(dangling, &super::super::profile::tests::host_fixture()),
            ["kithara-ci-target", "kithara-ci-target-gerasim13-99"],
            "unattached undeclared project volumes are named for removal"
        );
    }

    #[test]
    fn nothing_is_removed_when_every_volume_is_attached() {
        assert!(
            orphaned_volumes("", &super::super::profile::tests::host_fixture()).is_empty(),
            "an empty dangling list must not name a single volume"
        );
        assert!(
            orphaned_volumes("   \n\n", &super::super::profile::tests::host_fixture()).is_empty(),
            "whitespace is not a volume name"
        );
    }

    /// The budget is held over every directory a job of either layout builds
    /// in, and nothing else: every directory a runner binds in, except Cargo's
    /// and Gradle's homes, which hold downloads rather than builds, the
    /// checkouts and kache's directory, which kache holds to its own budget,
    /// and each xtask bootstrap the previous layout keeps under its cache root.
    #[test]
    fn the_budget_covers_every_directory_a_job_builds_in() {
        use std::collections::BTreeSet;

        use super::super::container::tests::told;
        use crate::ci::previous_layout::previous_layout;

        let mut host = crate::ci::host::linux::profile::tests::host_fixture();
        let cache = tempfile::tempdir().expect("a cache root");
        host.cache_root = cache.path().to_path_buf();
        let layout = previous_layout().linux;
        let mut expected = BTreeSet::new();
        for runner in &host.runners {
            let home = told(&host, runner, "CARGO_HOME");
            let checkouts = told(&host, runner, "SCCACHE_BASEDIRS");
            for (source, at) in Container::mounts(&host, runner) {
                let source = PathBuf::from(source);
                let at = Path::new(at);
                if source.is_absolute()
                    && at != home
                    && at != Path::new(consts::GRADLE_HOME_MOUNT)
                    && at != Path::new(consts::KACHE_MOUNT)
                    && !checkouts.starts_with(at)
                {
                    expected.insert(source.clone());
                }
                if let Ok(below) = layout.named.cache_root.strip_prefix(at) {
                    for trust in ["review", "trusted"] {
                        let bootstrap = source.join(below).join("bootstrap").join(trust);
                        fs::create_dir_all(&bootstrap).expect("a bootstrap directory");
                        expected.insert(bootstrap);
                    }
                }
            }
        }

        let checkout = host.cache_root.join("workspaces/stress/subject");
        let target = checkout.join("target-stress");
        fs::create_dir_all(&target).unwrap();
        fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        fs::write(target.join(kithara_devtools::lease::FILE), "").unwrap();
        expected.insert(target);

        let budgeted: BTreeSet<PathBuf> = target_dirs(&host)
            .expect("the budget's directories are listed")
            .into_iter()
            .collect();
        assert_eq!(budgeted, expected);
    }

    #[test]
    fn a_generation_the_fleet_no_longer_runs_is_superseded() {
        let kept = keep(&[
            "kithara-ci:linux-20260806d",
            "kithara-ci-runner:linux-20260806d",
            "kithara-ci-android:linux-20260806c",
            "kithara-ci-android-runner:linux-20260806c",
        ]);
        assert_eq!(
            superseded(consts::LISTED, &kept),
            ["kithara-ci:linux-20260729"]
        );
    }

    /// The emulator lane runs a generation of its own, and a rule that kept one
    /// tag would delete the image half the fleet is started from.
    #[test]
    fn a_lane_on_an_older_tag_than_the_others_keeps_its_image() {
        let kept = keep(&[
            "kithara-ci:linux-20260806d",
            "kithara-ci-runner:linux-20260806d",
            "kithara-ci-android:linux-20260806c",
            "kithara-ci-android-runner:linux-20260806c",
        ]);
        assert!(!superseded(consts::LISTED, &kept).contains(&"kithara-ci-android:linux-20260806c"));
    }

    /// The pins move with the repository and the timer does not, so cleanup is
    /// told what is installed. Were it told what is merely pinned, the newer
    /// tag would name the running fleet's image as superseded.
    #[test]
    fn an_image_the_fleet_runs_survives_a_pin_it_has_not_been_given() {
        let bumped = keep(&[
            "kithara-ci:linux-20260810a",
            "kithara-ci-runner:linux-20260810a",
        ]);
        assert!(superseded(consts::LISTED, &bumped).contains(&"kithara-ci-runner:linux-20260806d"));

        let installed = keep(&["kithara-ci-runner:linux-20260806d"]);
        assert!(
            !superseded(consts::LISTED, &installed).contains(&"kithara-ci-runner:linux-20260806d")
        );
    }

    #[test]
    fn post_provision_reclaim_prunes_dangling_and_superseded_images() {
        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["docker", "images", "kithara-ci*"],
                "kithara-ci:linux-old\nkithara-ci:linux-new\ncomfyui:0.46.0\n",
            ),
        );

        reclaim_docker_after_provision(&process, &host, &keep(&["kithara-ci:linux-new"])).unwrap();

        let recorded = process.recorded().unwrap();
        assert!(recorded.steps().iter().any(|step| {
            step.program == "docker" && step.args == ["rmi", "kithara-ci:linux-old"]
        }));
        assert!(
            !recorded
                .steps()
                .iter()
                .any(|step| { step.program == "docker" && step.args == ["rmi", "comfyui:0.46.0"] })
        );
        assert!(recorded.steps().iter().any(|step| {
            step.program == "docker"
                && step.args
                    == [
                        "image",
                        "prune",
                        "--force",
                        "--filter",
                        &format!("label={}", consts::DOCKER_PROJECT_LABEL),
                    ]
        }));
        assert!(recorded.steps().iter().any(|step| {
            step.program == "docker"
                && step.args.first().is_some_and(|arg| arg == "builder")
                && step.args.get(1).is_some_and(|arg| arg == "prune")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_runner_temp_is_rejected_without_deleting_target() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let runner_name = host.runners[0].name.clone();
        let runner_dir = host.cache_root.join("workspaces").join(&runner_name);
        fs::create_dir_all(&runner_dir).unwrap();

        let outside_target = directory.path().join("outside-target");
        fs::create_dir_all(&outside_target).unwrap();
        let outside_file = outside_target.join("keep-me.txt");
        fs::write(&outside_file, "important").unwrap();
        let two_days_ago = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        fs::File::open(&outside_file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(two_days_ago))
            .unwrap();

        symlink(&outside_target, runner_dir.join("_temp")).unwrap();

        reclaim_stale_runner_temps(&host).unwrap();

        assert!(outside_file.exists());
    }

    #[test]
    fn stale_runner_temp_entries_older_than_a_day_are_reclaimed() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let runner_name = host.runners[0].name.clone();
        let temp_dir = host
            .cache_root
            .join("workspaces")
            .join(&runner_name)
            .join("_temp");
        let stale_dir = temp_dir.join("kithara-stress");
        let fresh_dir = temp_dir.join("active-job");
        let stale_file = temp_dir.join("stale.sh");
        fs::create_dir_all(&stale_dir).unwrap();
        fs::create_dir_all(&fresh_dir).unwrap();
        fs::write(&stale_file, "").unwrap();

        let two_days_ago = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        fs::File::open(&stale_dir)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(two_days_ago))
            .unwrap();
        fs::File::open(&stale_file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(two_days_ago))
            .unwrap();

        reclaim_stale_runner_temps(&host).unwrap();

        assert!(!stale_dir.exists());
        assert!(!stale_file.exists());
        assert!(fresh_dir.exists());
    }
}
