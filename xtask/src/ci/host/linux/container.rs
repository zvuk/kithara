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
/// systemd renders this as `docker run`; Compose renders a service block. A
/// second description would drift and silently run with wrong cores, image, or
/// missing devices.
pub(super) struct Container<'a> {
    pub(super) name: String,
    /// The floating tag, not the pin. The pin selects what to build; a
    /// container naming the pin would fail once the pin moves ahead.
    pub(super) image: String,
    pub(super) network: &'a str,
    /// Which cores its jobs can use, as a set rather than a share. See
    /// [`super::cpu::assignments`].
    pub(super) cpuset: String,
    pub(super) cpu_quota: Option<u32>,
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

/// One volume a runner's container mounts, and what a job can do through it.
///
/// Access belongs to the description, not each renderer. Repeating "read-only"
/// in both systemd and Compose risks a mount turning writable when they drift.
#[derive(PartialEq, Eq)]
pub(super) struct Mount {
    /// The host path, or the name of a Docker volume.
    pub(super) source: String,
    /// Where the container sees it.
    pub(super) target: &'static str,
    /// Whether the job can write through it. Every cache mount is writable;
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
    /// Each container owns its build root because lane runners re-point its
    /// alias. Lane slots are shared per cache scope so builds stay warm across
    /// runners. Cargo home is shared per scope to download crates once and keep
    /// review isolated from trusted jobs. It is mounted whole so Cargo's lock
    /// guards registry and git checkouts together. Host paths keep caches on
    /// the configured disk. Android runners own their Gradle home because
    /// Gradle releases cache locks over loopback.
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

    /// Where this runner takes slots, isolated by cache scope on either volume.
    pub(super) fn build_slots(host: &LinuxHost, runner: &LinuxRunner) -> PathBuf {
        runner.build_slots_root.as_ref().map_or_else(
            || Self::default_build_slots(host, runner),
            |root| root.join(&runner.cache_scope),
        )
    }

    /// Existing slots stay in the cleanup budget during a volume trial.
    pub(super) fn default_build_slots(host: &LinuxHost, runner: &LinuxRunner) -> PathBuf {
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
    /// Cargo gets the same build root path in every container. Each lane builds
    /// behind the alias so compiler-cache keys match fleet-wide. The lane gets
    /// its scope slot path, and credentials name the store. `production/main`
    /// also gets its lane claim path until replaced.
    ///
    /// Linker entries come from [`LINUX_LINKER_ENV`](consts::LINUX_LINKER_ENV),
    /// shared with the GitLab lane executor. This keeps one source of Linux
    /// linker flags.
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
        if !runner.cpu_affinity.is_empty() {
            environment.push(format!("CARGO_BUILD_JOBS={}", runner.cpus));
        }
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

    /// `RLIMIT_NICE` for job processes: 20 minus the lowest nice value a thread
    /// can set. Value 40 allows -20, matching Android's init. The deck output
    /// thread uses nice -16. At 0 the kernel refuses that, and CPU contention
    /// during builds starves the ring.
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
        cpu_quota: (!runner.cpu_affinity.is_empty()).then_some(runner.cpus),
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
    use super::*;
    use crate::ci::{
        environment::CacheTrust,
        host::linux::profile::tests::{gitlab_fixture, host_fixture},
    };

    /// Only official runners can read the seed archives. No job can write them.
    #[test]
    fn configured_compiler_store_keeps_scope_and_mount_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("host.toml");
        std::fs::write(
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

    #[test]
    fn runner_slot_volume_changes_only_its_slot_mount() {
        let mut host = host_fixture();
        let before: Vec<_> = host
            .runners
            .iter()
            .map(|runner| Container::mounts(&host, runner))
            .collect();
        host.runners[0].build_slots_root = Some("/lane-slots".into());
        host.validate().expect("canary profile");
        for (index, runner) in host.runners.iter().enumerate() {
            let mut expected = Container::mounts(&host, runner);
            for mount in &mut expected {
                if index == 0 && mount.target == consts::BUILD_SLOTS_MOUNT {
                    assert_eq!(mount.source, format!("/lane-slots/{}", runner.cache_scope));
                    mount.source = Container::default_build_slots(&host, runner)
                        .to_string_lossy()
                        .into_owned();
                }
            }
            assert!(
                expected == before[index],
                "{} changes only its slot source",
                runner.name
            );
            assert_eq!(
                told(&host, runner, consts::BUILD_SLOTS_ENV),
                Path::new(consts::BUILD_SLOTS_MOUNT)
            );
        }
    }

    /// Only official runners can read the seed archives. No job can write them.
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
    /// lane is keyed the same fleet-wide. Each container owns that root, so
    /// re-pointing the lane alias never races another job.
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

    /// Cargo home holds downloaded and unpacked crates. Review jobs must not
    /// write what trusted jobs read, so runners share a home only within one
    /// cache scope.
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

    /// Runners in one scope share lane slots so builds stay warm across them.
    /// Review jobs never build in a slot that trusted jobs read.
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
}
