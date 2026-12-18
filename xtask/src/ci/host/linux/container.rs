use std::path::{Path, PathBuf};

use anyhow::Result;
use sha2::{Digest as _, Sha256};

use super::profile::{LinuxHost, LinuxRunner, RunnerFlavor, RunnerTarget};
use crate::{
    ci::{config::CiPins, image::floating_tag},
    consts,
};

/// What one runner's container is, independent of who starts it.
///
/// systemd starts these through a `docker run` line and Compose through a
/// service block. Both are renderings of this: a second description would drift
/// from the first, and the drift would be a runner that quietly ran with the
/// wrong cores, the wrong image, or no device.
pub(super) struct Container<'a> {
    pub(super) name: String,
    /// The floating tag, not the pin: the pin says what to build, and a
    /// container that named it would die the moment the pin moved ahead of
    /// what this machine has built.
    pub(super) image: String,
    pub(super) network: &'a str,
    /// Which cores its jobs may use, as a set rather than a share. See
    /// [`super::cpu::assignments`].
    pub(super) cpuset: String,
    pub(super) memory: &'a str,
    /// The resource slice below the fleet budget. Native workers each have
    /// an aggregate PID limit shared by their build, helper and services.
    pub(super) cgroup_parent: String,
    pub(super) devices: &'a [PathBuf],
    pub(super) groups: &'a [u32],
    /// Where the just-in-time registration is left for it. Minted per start and
    /// accepted once, so it is written before the container comes up and is
    /// gone when it stops.
    pub(super) env_file: String,
    /// Volumes this runner mounts, in the order the job sees them.
    pub(super) mounts: Vec<Mount>,
}

/// One volume a runner's container mounts, and what a job may do through it.
///
/// Access belongs to the description rather than to whoever renders it: a
/// second statement of "read-only" inside the systemd line and again inside
/// the Compose block is a mount that is writable in one of them the moment the
/// two disagree.
#[derive(PartialEq, Eq)]
pub(super) struct Mount {
    /// The host path, or the name of a Docker volume.
    pub(super) source: String,
    /// Where the container sees it.
    pub(super) target: &'static str,
    /// Whether the job may write through it. Every cache mount is writable;
    /// content an operator seeds for the runner is not.
    pub(super) read_only: bool,
}

impl Mount {
    /// A mount a job keeps its own caches in.
    fn writable(source: impl Into<String>, target: &'static str) -> Self {
        Self {
            source: source.into(),
            target,
            read_only: false,
        }
    }

    /// A mount that only carries content a job must not be able to change.
    fn read_only(source: impl Into<String>, target: &'static str) -> Self {
        Self {
            source: source.into(),
            target,
            read_only: true,
        }
    }
}

impl Container<'_> {
    pub(super) fn cgroup_parent(runner: &LinuxRunner) -> String {
        if matches!(runner.target, RunnerTarget::Gitlab { .. }) {
            format!(
                "{}-{}.slice",
                consts::SERVICE_SLICE.trim_end_matches(".slice"),
                hex::encode(Sha256::digest(runner.name.as_bytes()))
            )
        } else {
            consts::SERVICE_SLICE.to_owned()
        }
    }

    pub(super) const WORKSPACE: &'static str = "/runner/_work";
    pub(super) const CACHE: &'static str = "/cache";

    /// The volumes this runner mounts.
    ///
    /// The build root is the runner's own: one job runs per container, and the
    /// lane runner re-points the alias inside it at the lane's build, which
    /// two jobs sharing one root would race. The lanes' builds are not: every
    /// runner of a cache scope takes its lane's slots in one directory, so a lane
    /// built on one runner is warm for the next that runs it. Cargo's home is shared by the
    /// runners of one cache scope, so a crate is downloaded once per scope, while a
    /// review job never writes what a trusted job reads. It is mounted whole
    /// rather than as its registry and its git checkouts separately: cargo
    /// guards both with a lock file kept beside them, and mounting the data
    /// without the lock leaves two jobs unpacking one crate into one directory.
    /// Host paths keep these write-heavy caches on the disk the machine profile
    /// selects instead of wherever Docker stores named volumes. An Android
    /// runner also keeps its Gradle home, its own rather than its scope's:
    /// Gradle asks the holder of a cache lock to release it over loopback, and
    /// separate containers do not share one.
    pub(super) fn mounts(host: &LinuxHost, runner: &LinuxRunner) -> Vec<Mount> {
        let mut mounts = Vec::new();
        if matches!(runner.target, RunnerTarget::Gitlab { .. }) {
            mounts.push(Mount::writable(
                host.cache_root
                    .join("gitlab-cache")
                    .join(&runner.name)
                    .to_string_lossy()
                    .into_owned(),
                Self::CACHE,
            ));
        }
        mounts.extend([
            Mount::writable(
                Self::cargo_home(host, runner)
                    .to_string_lossy()
                    .into_owned(),
                consts::CARGO_HOME_MOUNT,
            ),
            Mount::writable(
                host.cache_root
                    .join("workspaces")
                    .join(&runner.name)
                    .to_string_lossy()
                    .into_owned(),
                Self::WORKSPACE,
            ),
            Mount::writable(
                Self::build_root(host, runner)
                    .to_string_lossy()
                    .into_owned(),
                consts::BUILD_ROOT_MOUNT,
            ),
            Mount::writable(
                Self::build_slots(host, runner)
                    .to_string_lossy()
                    .into_owned(),
                consts::BUILD_SLOTS_MOUNT,
            ),
            Mount::writable(
                Self::kache(host, runner).to_string_lossy().into_owned(),
                consts::KACHE_MOUNT,
            ),
            Mount::writable("kithara-ci-fixtures", "/cache/fixtures"),
            // Every runner shares the one directory `production/main` claims
            // lane directories in, as main mounts it.
            Mount::writable(
                host.cache_root
                    .join(consts::PREVIOUS_LANES)
                    .to_string_lossy()
                    .into_owned(),
                consts::PREVIOUS_LANES_MOUNT,
            ),
        ]);
        if matches!(runner.flavor, RunnerFlavor::Android) {
            mounts.push(Mount::writable(
                host.cache_root
                    .join("gradle")
                    .join(&runner.name)
                    .to_string_lossy()
                    .into_owned(),
                consts::GRADLE_HOME_MOUNT,
            ));
        }
        // The official runner consumes seeded action archives through its own
        // setting; a GitLab runner has no mechanism that reads it, so mounting
        // the operator's seed into its jobs would only widen what they see.
        if matches!(runner.target, RunnerTarget::Github { .. }) {
            mounts.push(Mount::read_only(
                consts::ACTION_ARCHIVE_ROOT,
                consts::ACTION_ARCHIVE_MOUNT,
            ));
        }
        mounts
    }

    /// Where a runner's jobs build: every lane's directory, the alias pointing
    /// at the current one, and the xtask bootstrap.
    pub(super) fn build_root(host: &LinuxHost, runner: &LinuxRunner) -> PathBuf {
        host.cache_root.join("target").join(&runner.name)
    }

    /// Where the runners of one cache scope take their lanes' build slots.
    pub(super) fn build_slots(host: &LinuxHost, runner: &LinuxRunner) -> PathBuf {
        host.cache_root
            .join(consts::BUILD_SLOTS_DIR)
            .join(&runner.cache_scope)
    }

    /// Where the runners of one cache scope keep kache's host file and store.
    pub(super) fn kache(host: &LinuxHost, runner: &LinuxRunner) -> PathBuf {
        host.compiler_cache_root().join(&runner.cache_scope)
    }

    fn cargo_home(host: &LinuxHost, runner: &LinuxRunner) -> PathBuf {
        host.cache_root.join("cargo").join(&runner.cache_scope)
    }

    pub(super) fn mount_type(source: &str) -> &'static str {
        if Path::new(source).is_absolute() {
            "bind"
        } else {
            "volume"
        }
    }

    /// What the job is told about where to build and what to reuse.
    ///
    /// Cargo is told the build root, the same path in every container; a lane
    /// builds behind the alias in it, so every lane's compilations are keyed
    /// alike fleet-wide and the compiler cache serves one runner's entries to
    /// another. The lane is told where its scope's slots are. The store itself is the one the runner's credentials name;
    /// nothing of it is kept on this disk. `production/main` is told where it
    /// claims lane directories too, until this layout replaces its own.
    ///
    /// The linker entries come from [`LINUX_LINKER_ENV`](consts::LINUX_LINKER_ENV), which the GitLab lane
    /// executor reads too: one statement of what a Linux job links with rather
    /// than one per way of starting a job.
    pub(super) fn environment(host: &LinuxHost, runner: &LinuxRunner) -> Vec<String> {
        let root = Path::new(consts::BUILD_ROOT_MOUNT);
        let mut environment: Vec<String> = consts::CACHE_ENVIRONMENT
            .iter()
            .map(|entry| (*entry).to_owned())
            .collect();
        environment.extend([
            // Containers own CPU admission; their kache store is shared.
            "KACHE_SCHEDULER=0".to_owned(),
            format!("TMPDIR={}", Self::TMPDIR),
            format!("{}={}", consts::KACHE_LOCAL_ROOT_ENV, consts::KACHE_MOUNT),
            format!("CARGO_HOME={}", consts::CARGO_HOME_MOUNT),
            format!("CARGO_TARGET_DIR={}", root.display()),
            format!("{}={}", consts::BUILD_SLOTS_ENV, consts::BUILD_SLOTS_MOUNT),
            format!(
                "{}={}",
                consts::JOB_ROOM_BYTES_ENV,
                host.free_bytes_for_a_job
            ),
            format!(
                "{}={}",
                consts::JOB_ROOM_WAIT_ENV,
                host.job_room_wait_seconds
            ),
            format!("KITHARA_CI_TARGET_ROOT={}", consts::PREVIOUS_LANES_MOUNT),
            format!(
                "KITHARA_XTASK_TARGET={}",
                root.join(consts::XTASK_BUILD).display()
            ),
            format!(
                "KACHE_HOST_CONFIG={}",
                Path::new(consts::KACHE_MOUNT)
                    .join(consts::KACHE_HOST_FILE)
                    .display()
            ),
            format!(
                "SCCACHE_IDLE_TIMEOUT={SCCACHE_IDLE_TIMEOUT}",
                SCCACHE_IDLE_TIMEOUT = consts::SCCACHE_IDLE_TIMEOUT
            ),
            // Each runner needs its own daemon endpoint. An explicit socket
            // lets the lane start that daemon before Cargo's parallel
            // compilers can race to start it.
            format!("SCCACHE_SERVER_UDS=/tmp/{}.sock", runner.name),
        ]);
        environment.extend(
            consts::LINUX_LINKER_ENV
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        if matches!(runner.target, RunnerTarget::Github { .. }) {
            // The runner reads this before it prepares the job, so a container
            // told it here already serves every seeded archive hit.
            environment.push(format!(
                "{}={}",
                consts::ACTION_ARCHIVE_ENV,
                consts::ACTION_ARCHIVE_MOUNT
            ));
        }
        if matches!(runner.target, RunnerTarget::Gitlab { .. }) {
            environment.retain(|entry| !entry.starts_with("SCCACHE_BASEDIRS="));
            environment.push("SCCACHE_BASEDIRS=$CI_PROJECT_DIR".to_owned());
        }
        environment
    }

    pub(super) const PIDS_LIMIT: u32 = 8192;
    const TMPDIR: &'static str = "/run/kithara-ci-tests";

    /// Disposable job files stay within the runner's memory ceiling.
    pub(super) fn tmpfs() -> String {
        format!("{}:rw,exec,nosuid,nodev,size=4g,mode=1777", Self::TMPDIR)
    }

    /// `RLIMIT_NICE` for every process of a job: 20 minus the lowest nice
    /// value a thread may set for itself, so 40 allows -20, as Android's init
    /// grants its processes. The player runs the thread that feeds a deck's
    /// output ring at nice -16. At 0 the kernel refuses that, and on a machine
    /// full of compile jobs the thread waits for a CPU longer than the ring
    /// lasts.
    pub(super) const NICE_LIMIT: u8 = 40;
}

/// The image a runner's unit starts from: the floating tag of its flavour's
/// pin, which is the tag the machine holds.
pub(super) fn image(runner: &LinuxRunner, pins: &CiPins) -> Result<String> {
    floating_tag(match (&runner.target, runner.flavor) {
        (RunnerTarget::Github { .. }, RunnerFlavor::Plain) => &pins.linux_runner_image,
        (RunnerTarget::Github { .. }, RunnerFlavor::Android) => &pins.linux_android_runner_image,
        (RunnerTarget::Gitlab { .. }, RunnerFlavor::Plain) => &pins.linux_image,
        (RunnerTarget::Gitlab { .. }, RunnerFlavor::Android) => &pins.linux_android_image,
    })
}

pub(super) fn name(runner: &LinuxRunner) -> String {
    format!("kithara-ci-{}", runner.name)
}

pub(super) fn container<'a>(
    host: &'a LinuxHost,
    runner: &'a LinuxRunner,
    cpuset: String,
    pins: &'a CiPins,
) -> Result<Container<'a>> {
    Ok(Container {
        name: name(runner),
        image: image(runner, pins)?,
        network: &host.network,
        cpuset,
        memory: &runner.memory,
        cgroup_parent: Container::cgroup_parent(runner),
        devices: &runner.devices,
        groups: &runner.groups,
        env_file: super::services::env_file(runner),
        mounts: Container::mounts(host, runner),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{ffi::OsStr, fs};

    use serde_yaml_ng::Value;

    use super::*;
    use crate::{
        ci::{
            environment::CacheTrust,
            host::linux::profile::tests::{gitlab_fixture, host_fixture},
            previous_layout::previous_layout,
        },
        testing::workspace::root as workspace_root,
    };

    #[test]
    fn configured_compiler_store_keeps_scope_and_mount_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("host.toml");
        fs::write(
            &profile,
            format!(
                "compiler_cache_root = \"/compiler-store\"\n{}",
                toml::to_string(&host_fixture()).unwrap()
            ),
        )
        .unwrap();
        let host = LinuxHost::load(&profile).expect("separate compiler store volume");

        for runner in &host.runners {
            let store = Path::new("/compiler-store").join(&runner.cache_scope);
            assert_eq!(Container::kache(&host, runner), store);
            assert!(
                Container::mounts(&host, runner)
                    .iter()
                    .any(|mount| mount.source == store.to_string_lossy()
                        && mount.target == consts::KACHE_MOUNT)
            );
            assert_eq!(
                Container::build_root(&host, runner),
                host.cache_root.join("target").join(&runner.name)
            );
        }
    }

    /// The archives an operator seeds are the official runner's to read and no
    /// job's to write, and a GitLab runner has no mechanism that reads them.
    #[test]
    fn a_runner_reads_seeded_action_archives_without_writing_them() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");
        let mounts = Container::mounts(&host, runner);
        let archive = mounts
            .iter()
            .find(|mount| mount.target == consts::ACTION_ARCHIVE_MOUNT)
            .expect("a GitHub runner mounts the seeded archives");
        assert_eq!(archive.source, consts::ACTION_ARCHIVE_ROOT);
        assert!(
            archive.read_only,
            "a job must not write the actions it runs"
        );
        for mount in mounts
            .iter()
            .filter(|mount| mount.target != consts::ACTION_ARCHIVE_MOUNT)
        {
            assert!(
                !mount.read_only,
                "{} stays the job's to write",
                mount.target
            );
        }
        assert!(
            Container::environment(&host, runner).contains(&format!(
                "{}={}",
                consts::ACTION_ARCHIVE_ENV,
                consts::ACTION_ARCHIVE_MOUNT
            )),
            "the runner is told where to look before it prepares a job"
        );

        let gitlab = gitlab_fixture();
        for runner in &gitlab.runners {
            assert!(
                Container::mounts(&gitlab, runner)
                    .iter()
                    .all(|mount| mount.target != consts::ACTION_ARCHIVE_MOUNT),
                "{} mounts archives no runner of its kind reads",
                runner.name
            );
            assert!(
                Container::environment(&gitlab, runner)
                    .iter()
                    .all(|entry| !entry.starts_with(&format!("{}=", consts::ACTION_ARCHIVE_ENV))),
                "{} is told a setting its runner cannot read",
                runner.name
            );
        }
    }

    /// The value a runner's job is told for `name`.
    pub(crate) fn told(host: &LinuxHost, runner: &LinuxRunner, name: &str) -> PathBuf {
        let prefix = format!("{name}=");
        Container::environment(host, runner)
            .iter()
            .find_map(|entry| entry.strip_prefix(&prefix).map(PathBuf::from))
            .unwrap_or_else(|| panic!("{} is not told {name}", runner.name))
    }

    /// The host directory or volume a runner mounts at `destination`.
    pub(crate) fn mounted_at(host: &LinuxHost, runner: &LinuxRunner, destination: &Path) -> String {
        Container::mounts(host, runner)
            .into_iter()
            .find(|mount| Path::new(mount.target) == destination)
            .unwrap_or_else(|| {
                panic!(
                    "{} mounts nothing at {}",
                    runner.name,
                    destination.display()
                )
            })
            .source
    }

    /// Every container tells one build root, so every compilation of every
    /// lane is keyed the same fleet-wide. Behind it is the runner's own: the
    /// lane runner re-points the alias inside it at the lane's build, and one
    /// job per container means re-pointing it never races another job.
    #[test]
    fn a_job_is_told_its_runners_own_build_root() {
        let host = host_fixture();
        let [first, second, ..] = host.runners.as_slice() else {
            panic!("the host fixture serves more than one runner");
        };
        let root = told(&host, first, "CARGO_TARGET_DIR");

        assert_eq!(root, told(&host, second, "CARGO_TARGET_DIR"));
        assert_ne!(
            mounted_at(&host, first, &root),
            mounted_at(&host, second, &root),
            "two jobs re-point one alias"
        );
    }

    /// A job asks for the room its host names before it builds; the container
    /// is the only way that number reaches it.
    #[test]
    fn a_job_is_told_the_room_its_host_requires() {
        let mut host = host_fixture();
        host.job_room_wait_seconds += 45;
        for runner in &host.runners {
            assert_eq!(
                told(&host, runner, consts::JOB_ROOM_BYTES_ENV),
                PathBuf::from(host.free_bytes_for_a_job.to_string()),
                "{} tells the room a job needs",
                runner.name
            );
            assert_eq!(
                told(&host, runner, consts::JOB_ROOM_WAIT_ENV),
                PathBuf::from(host.job_room_wait_seconds.to_string()),
                "{} tells how long a job waits for it",
                runner.name
            );
        }
    }

    /// A job of the previous layout builds and caches where its workflows and
    /// its container name. A path no mount holds is the container's own
    /// throwaway disk, and creating a directory under `/cache` there fails.
    #[test]
    fn a_job_finds_every_path_the_previous_layout_names_on_a_mount() {
        let host = host_fixture();
        let layout = previous_layout().linux;
        for runner in &host.runners {
            let mounts = Container::mounts(&host, runner);
            let named = std::iter::once(&layout.named.cache_root).chain(&layout.named.paths);
            for path in named.chain(layout.told.values()) {
                assert!(
                    mounts.iter().any(|mount| path.starts_with(mount.target)),
                    "{} mounts nothing holding {}",
                    runner.name,
                    path.display()
                );
            }
        }
    }

    /// A job of the previous layout is told what it was told: its scripts
    /// derive where to build and lease from these, and the compiler cache keys
    /// every compilation by Cargo's variables.
    #[test]
    fn a_job_is_told_what_the_previous_layout_told_it() {
        let host = host_fixture();
        for runner in &host.runners {
            for (name, value) in previous_layout().linux.told {
                assert_eq!(
                    told(&host, runner, &name),
                    value,
                    "{} tells {name}",
                    runner.name
                );
            }
        }
    }

    /// The xtask bootstrap is one more build in the runner's build root, under
    /// the one name no lane may take, so the budget and the evictor see it like
    /// any lane's.
    #[test]
    fn a_job_bootstraps_xtask_beside_its_lanes() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");
        let root = told(&host, runner, "CARGO_TARGET_DIR");
        let xtask = told(&host, runner, "KITHARA_XTASK_TARGET");

        assert_eq!(xtask.parent(), Some(root.as_path()));
        assert_eq!(xtask.file_name(), Some(OsStr::new(consts::XTASK_BUILD)));
    }

    #[test]
    fn private_cache_scopes_isolate_files_at_the_same_trust() {
        let mut host = host_fixture();
        "private".clone_into(&mut host.runners[0].cache_scope);
        host.runners[0].sccache_s3_env_file = "/etc/kithara-ci/cache/private.env".into();
        let private = &host.runners[0];
        for ordinary in &host.runners[1..] {
            assert_eq!(private.cache_trust, ordinary.cache_trust);
            assert_ne!(
                Container::build_slots(&host, private),
                Container::build_slots(&host, ordinary)
            );
            assert_ne!(
                Container::kache(&host, private),
                Container::kache(&host, ordinary)
            );
            assert_ne!(
                Container::cargo_home(&host, private),
                Container::cargo_home(&host, ordinary)
            );
        }
    }

    /// Gradle keeps the distribution its wrapper names and every plugin it
    /// resolves under its user home. A container built for one job starts that
    /// home empty, so every Android job downloaded the toolchain again and the
    /// lane went red whenever a download timed out.
    #[test]
    fn an_android_runner_keeps_its_own_gradle_home_across_jobs() {
        let host = host_fixture();
        let gradle = Path::new(consts::GRADLE_HOME_MOUNT);
        let mut android = 0;
        for runner in &host.runners {
            let mounted = Container::mounts(&host, runner)
                .into_iter()
                .find(|mount| Path::new(mount.target) == gradle)
                .map(|mount| PathBuf::from(mount.source));
            if matches!(runner.flavor, RunnerFlavor::Android) {
                android += 1;
                assert_eq!(
                    mounted,
                    Some(host.cache_root.join("gradle").join(&runner.name)),
                    "{}",
                    runner.name
                );
            } else {
                assert_eq!(mounted, None, "{}", runner.name);
            }
        }
        assert!(android > 0, "the fixture serves an Android runner");
    }

    /// Cargo's home holds what jobs download and what they unpack it into, and
    /// a review job must never write what a trusted job reads: two runners
    /// share a home exactly when they share a cache scope.
    #[test]
    fn runners_share_a_cargo_home_exactly_when_they_share_a_scope() {
        let mut host = host_fixture();
        host.runners[0].cache_trust = CacheTrust::Trusted;
        "trusted".clone_into(&mut host.runners[0].cache_scope);
        let home =
            |runner: &LinuxRunner| mounted_at(&host, runner, &told(&host, runner, "CARGO_HOME"));

        for first in &host.runners {
            for second in &host.runners {
                assert_eq!(
                    home(first) == home(second),
                    first.cache_scope == second.cache_scope,
                    "{} and {}",
                    first.name,
                    second.name
                );
            }
        }
    }

    /// A lane's build is reused by whichever runner of its scope runs the lane
    /// next, so runners keep their lanes' slots where every runner of a scope
    /// sees them, and a review job never builds in a slot a trusted job reads.
    #[test]
    fn runners_share_lane_slots_exactly_when_they_share_a_scope() {
        let mut host = host_fixture();
        host.runners[0].cache_trust = CacheTrust::Trusted;
        "trusted".clone_into(&mut host.runners[0].cache_scope);
        let slots = |runner: &LinuxRunner| {
            mounted_at(&host, runner, &told(&host, runner, consts::BUILD_SLOTS_ENV))
        };

        for first in &host.runners {
            for second in &host.runners {
                assert_eq!(
                    slots(first) == slots(second),
                    first.cache_scope == second.cache_scope,
                    "{} and {}",
                    first.name,
                    second.name
                );
            }
        }
    }

    /// Every compile in a container reaches kache's store and remote through
    /// the host file the runner writes, whatever command started it: a stress
    /// run or the xtask bootstrap compiled cold into a store thrown away with
    /// the container. The store is one per scope, as the Cargo home is.
    #[test]
    fn every_compile_reaches_its_scopes_kache() {
        let mut host = host_fixture();
        host.runners[0].cache_trust = CacheTrust::Trusted;
        "trusted".clone_into(&mut host.runners[0].cache_scope);
        let store =
            |runner: &LinuxRunner| mounted_at(&host, runner, Path::new(consts::KACHE_MOUNT));

        for runner in &host.runners {
            assert_eq!(
                told(&host, runner, "KACHE_HOST_CONFIG"),
                Path::new(consts::KACHE_MOUNT).join(consts::KACHE_HOST_FILE),
                "{}",
                runner.name
            );
            assert_eq!(
                store(runner),
                host.cache_root
                    .join(consts::KACHE_DIR)
                    .join(&runner.cache_scope)
                    .to_string_lossy()
            );
        }
    }

    #[test]
    fn containers_own_compiler_cpu_admission() {
        let host = host_fixture();
        for runner in &host.runners {
            assert!(
                Container::environment(&host, runner)
                    .iter()
                    .any(|entry| entry == "KACHE_SCHEDULER=0"),
                "{} shares kache's CPU scheduler with other containers",
                runner.name
            );
        }
    }

    #[test]
    fn job_temporary_files_use_the_bounded_memory_mount() {
        let specification = Container::tmpfs();
        let (mount, options) = specification.split_once(':').unwrap();
        assert!(options.split(',').any(|option| option.starts_with("size=")));
        assert!(options.split(',').any(|option| option == "nosuid"));
        assert!(options.split(',').any(|option| option == "nodev"));
        let host = host_fixture();
        for runner in &host.runners {
            assert_eq!(told(&host, runner, "TMPDIR"), Path::new(mount));
        }
    }

    /// The compiler cache is the store the runner's credentials name. A local
    /// directory beside it was never read and only held a disk.
    #[test]
    fn a_job_keeps_no_compiler_cache_on_disk() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");

        assert!(
            !Container::environment(&host, runner)
                .iter()
                .any(|entry| entry.starts_with("SCCACHE_DIR=")),
            "{:?}",
            Container::environment(&host, runner)
        );
    }

    /// Where a job's caches live is the container's to say. A workflow that
    /// names one of those paths again overrides the container for every job
    /// it runs: the role runner named the build root itself, so its xtask
    /// built into the root, beside the lanes rather than as one of them.
    #[test]
    fn no_workflow_restates_where_the_container_keeps_a_cache() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");
        let mounts = Container::mounts(&host, runner);
        let inside = |value: &str| {
            mounts
                .iter()
                .any(|mount| Path::new(value).starts_with(mount.target))
        };
        let environment = Container::environment(&host, runner);
        let said: Vec<&str> = environment
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .filter(|(_, value)| inside(value))
            .map(|(name, _)| name)
            .collect();
        let workflows = workspace_root().join(".github/workflows");

        for entry in fs::read_dir(&workflows).expect("the workflows are readable") {
            let path = entry.expect("a workflow entry").path();
            let text = fs::read_to_string(&path).expect("a workflow is readable");
            let workflow: Value = serde_yaml_ng::from_str(&text).expect("a workflow is YAML");
            for (name, value) in environments(&workflow) {
                assert!(
                    !(said.contains(&name) && inside(value)),
                    "{} names {name}={value}, which the container says",
                    path.display()
                );
            }
        }
    }

    /// Every variable an `env` block anywhere in `workflow` sets.
    fn environments(workflow: &Value) -> Vec<(&str, &str)> {
        let mut found = Vec::new();
        let mut pending = vec![workflow];
        while let Some(value) = pending.pop() {
            match value {
                Value::Mapping(mapping) => {
                    for (key, value) in mapping {
                        if key.as_str() == Some("env")
                            && let Some(block) = value.as_mapping()
                        {
                            found.extend(
                                block
                                    .iter()
                                    .filter_map(|(name, value)| name.as_str().zip(value.as_str())),
                            );
                        }
                        pending.push(value);
                    }
                }
                Value::Sequence(values) => pending.extend(values),
                _ => {}
            }
        }
        found
    }

    /// The linker a Linux job links with is part of what a job is told, not a
    /// property of whichever image happened to be built: an unnamed linker is
    /// `bfd`, and `bfd` is where a test job spends more time than it spends
    /// testing.
    #[test]
    fn a_job_is_told_which_linker_to_use() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");
        let environment = Container::environment(&host, runner);

        for (name, value) in consts::LINUX_LINKER_ENV {
            assert!(
                environment.contains(&format!("{name}={value}")),
                "{name} is missing from {environment:?}"
            );
        }
    }

    /// A lane's build directory moves between runners, and it records the
    /// downloaded beat models by path and modification time. Models kept where
    /// only one runner sees them are fetched again by the next, newer than the
    /// build, and everything that embeds them is rebuilt.
    #[test]
    fn a_job_keeps_the_beat_models_on_a_mount_every_runner_shares() {
        let host = host_fixture();
        let [first, second, ..] = host.runners.as_slice() else {
            panic!("the host fixture serves more than one runner");
        };
        let environment = Container::environment(&host, first);
        let models = environment
            .iter()
            .find_map(|entry| entry.strip_prefix("KITHARA_BEAT_MODEL_CACHE="))
            .expect("a job is told where the beat models live");

        let shared = Container::mounts(&host, first)
            .into_iter()
            .zip(Container::mounts(&host, second))
            .filter(|(mine, theirs)| mine == theirs)
            .map(|(mine, _)| mine.target);
        assert!(
            shared
                .into_iter()
                .any(|destination| Path::new(models).starts_with(destination)),
            "{models} is not on a mount every runner shares"
        );
    }

    #[test]
    fn a_runner_keeps_its_ready_cache_daemon_available_for_its_job() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");

        assert!(Container::environment(&host, runner).contains(&format!(
            "SCCACHE_IDLE_TIMEOUT={SCCACHE_IDLE_TIMEOUT}",
            SCCACHE_IDLE_TIMEOUT = consts::SCCACHE_IDLE_TIMEOUT
        )));
    }
}
