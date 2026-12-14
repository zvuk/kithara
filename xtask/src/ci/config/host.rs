use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::consts;

/// Machine profile of one CI host: volumes, accounts, and installed roots.
/// It is provisioned per machine and never tracked in the repository; the
/// reviewed build contract lives in [`super::CiPins`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CiHost {
    /// How long a cache lease keeps its tree alive before cleanup breaks it.
    #[serde(default = "default_active_lease_hours")]
    pub(crate) active_lease_hours: u64,
    pub(crate) admin_user: String,
    pub(crate) aggressive_cleanup_bytes: u64,
    /// The agents that must hold a process for work to reach this host.
    ///
    /// `cleanup` and `health` are periodic and spend nearly all their life
    /// loaded with nothing running, so a missing process says nothing about
    /// them. These are `KeepAlive`, and a missing process means work stopped.
    #[serde(default = "default_always_on_agents")]
    pub(crate) always_on_agents: Vec<String>,
    pub(crate) android_home: PathBuf,
    pub(crate) brew_root: PathBuf,
    /// Positive decimal gigabytes, such as `25GB`. Defaulted: installed
    /// profiles predate it, and refusing to load would kill the cleanup.
    #[serde(default = "default_build_cache_size")]
    pub(crate) build_cache_size: String,
    /// The cache namespaces this repository still writes to.
    ///
    /// Cleanup prunes by name, so a namespace that stops being written to
    /// becomes invisible rather than stale, and nothing ever comes back for it.
    /// Six gigabytes of `cargo-reapi` stores sat here after that tool came off
    /// the CI path. Anything not named here is pruned on its own age.
    #[serde(default = "default_cache_namespaces")]
    pub(crate) cache_namespaces: Vec<String>,
    pub(crate) cache_root_macos: PathBuf,
    pub(crate) cache_root_linux: PathBuf,
    pub(crate) cache_root_windows: PathBuf,
    pub(crate) ci_uid: u32,
    pub(crate) ci_user: String,
    /// How long one cleanup pass may run before it is treated as wedged.
    /// Defaulted: installed profiles predate it, and refusing to load would
    /// kill the cleanup on every host that already has one.
    #[serde(default = "default_cleanup_deadline_seconds")]
    pub(crate) cleanup_deadline_seconds: u64,
    /// Cores this machine has.
    ///
    /// Job admission and per-job Cargo workers are both carved out of this, and
    /// nothing else states the relation: raising the first without lowering the
    /// second is how a machine ends up with more compilers than cores and no
    /// room left for the runner, sccache, and the linkers. Defaulted: installed
    /// profiles predate the field, and refusing to load would kill every lane.
    #[serde(default = "default_cores")]
    pub(crate) cores: usize,
    /// Maximum jobs admitted at once.
    ///
    /// Runner rendering and per-job cache partitioning share this value.
    /// Raising it buys wall-clock and costs disk: every admitted job carries
    /// its own checkout and `target`, and those are what the volume runs out
    /// of. Defaulted for the same reason `cores` is.
    #[serde(default = "default_job_concurrency")]
    pub(crate) job_concurrency: usize,
    /// Size a host log is rotated at.
    #[serde(default = "default_log_limit_bytes")]
    pub(crate) log_limit_bytes: u64,
    /// Optional throwaway macOS VM runner settings. Native-only hosts omit this
    /// section; guest-only commands enforce it when invoked.
    #[serde(default)]
    pub(crate) macos_guest: Option<MacosGuest>,
    pub(crate) gitlab_url: Url,
    pub(crate) host_root: PathBuf,
    /// Where runners check work out when checkout storage is separate from
    /// the host's toolchains and caches. Defaults to `host_root`.
    #[serde(default)]
    pub(crate) build_root: Option<PathBuf>,
    pub(crate) host_xcode_developer_dir: PathBuf,
    /// How long a job waits for the volume to give back the room it needs
    /// before refusing to start. Defaulted: installed profiles predate it, and
    /// refusing to load would refuse every job on the host.
    #[serde(default = "default_job_room_wait_seconds")]
    pub(crate) job_room_wait_seconds: u64,
    /// Optional project-scoped authority for retiring completed pipeline checkouts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pipeline_checkout_cleanup: Option<PipelineCheckoutCleanup>,
    pub(crate) quota_bytes: u64,
    pub(crate) reject_bytes: u64,
    /// The trees directly below a CI root that cleanup may remove whole.
    #[serde(default = "default_removable_roots")]
    pub(crate) removable_roots: Vec<String>,
    /// Whole-gigabyte budget of each local compiler-cache store of one trust:
    /// kache's, and sccache's when no bucket is named.
    pub(crate) sccache_size: String,
    /// A mode-0600 file with the scoped S3 settings real jobs inherit.
    #[serde(default)]
    pub(crate) sccache_s3_env_file: Option<PathBuf>,
    pub(crate) soft_cleanup_bytes: u64,
    pub(crate) sync_uid: u32,
    pub(crate) sync_user: String,
    /// The Windows guest this machine serves its Windows lane from. Defaulted:
    /// installed profiles predate it, and refusing to load would kill cleanup
    /// on every host that has no Windows guest at all.
    #[serde(default)]
    pub(crate) windows: Option<WindowsGuest>,
}

/// A separate read-only credential; bridge and runner secrets remain isolated.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PipelineCheckoutCleanup {
    pub(crate) project_path: String,
    pub(crate) token_file: PathBuf,
}

impl PipelineCheckoutCleanup {
    fn validate(&self) -> Result<()> {
        if checkout_project_segments(&self.project_path).is_none() {
            bail!("pipeline_checkout_cleanup.project_path must name a project without traversal");
        }
        if !self.token_file.is_absolute()
            || self.token_file.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
        {
            bail!(
                "pipeline_checkout_cleanup.token_file must be an absolute path without traversal"
            );
        }
        Ok(())
    }
}

/// Normal namespace segments shared by the host profile and checkout layout.
pub(crate) fn checkout_project_segments(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2
        || parts.iter().any(|part| {
            part.is_empty()
                || matches!(*part, "." | "..")
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
    {
        return None;
    }
    Some(parts)
}

/// Throwaway macOS guest settings used only by guest-runner commands.
/// Native-only Mac hosts omit this section entirely.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub(crate) struct MacosGuest {
    pub(crate) shared_root: PathBuf,
    pub(crate) user: String,
    pub(crate) vm_bundle: PathBuf,
    pub(crate) xcode_developer_dir: PathBuf,
}

/// The Windows guest a mac starts directly.
///
/// The Linux host's guest is described to libvirt, which owns its shape from
/// then on. This one is a `qemu` process the host launches itself, so the
/// shape belongs here rather than in a shell script beside the disk image.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub(crate) struct WindowsGuest {
    pub(crate) vcpus: u32,
    pub(crate) memory_mib: u32,
    /// The disk carrying everything the guest writes: the page file, `TEMP`,
    /// and build trees.
    ///
    /// Kept apart from the system image because Windows sizes its page file to
    /// memory, and a `qcow2` grows to hold that and never returns the room on
    /// its own. Eight gigabytes of RAM cost this host eight to twelve inside
    /// the image it can neither shrink in place nor copy — the copy needs as
    /// much free space as the image is large. Trimming the memory instead only
    /// moves the growth: Windows 11 on ARM wants four gigabytes to begin with,
    /// and a Rust build under that swaps, which grows the page file back.
    pub(crate) data_disk_gib: u32,
}

impl CiHost {
    /// Loads and validates a host profile.
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading CI host profile {}", path.display()))?;
        let host: Self = toml::from_str(&text)
            .with_context(|| format!("parsing CI host profile {}", path.display()))?;
        host.validate()?;
        Ok(host)
    }

    pub(crate) fn stage(&self, path: &Path) -> Result<super::StagedToml> {
        let text = toml::to_string_pretty(self).context("serializing CI host profile")?;
        super::stage_toml(path, "CI host profile", &text)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if let Some(cleanup) = &self.pipeline_checkout_cleanup {
            cleanup.validate()?;
        }
        for (name, path) in [
            ("android_home", &self.android_home),
            ("brew_root", &self.brew_root),
            ("cache_root_macos", &self.cache_root_macos),
            ("cache_root_linux", &self.cache_root_linux),
            ("cache_root_windows", &self.cache_root_windows),
            ("host_root", &self.host_root),
            ("host_xcode_developer_dir", &self.host_xcode_developer_dir),
        ] {
            if path.as_os_str().is_empty() {
                bail!("CI host profile {name} must not be empty");
            }
        }
        if let Some(guest) = &self.macos_guest {
            for (name, path) in [
                ("macos_guest.shared_root", &guest.shared_root),
                ("macos_guest.vm_bundle", &guest.vm_bundle),
                (
                    "macos_guest.xcode_developer_dir",
                    &guest.xcode_developer_dir,
                ),
            ] {
                if path.as_os_str().is_empty() {
                    bail!("CI host profile {name} must not be empty");
                }
            }
            if !safe_account(&guest.user) {
                bail!("CI host profile macos_guest.user contains unsupported characters");
            }
        }
        if self.job_concurrency == 0 {
            bail!("CI host profile job_concurrency must admit at least one job");
        }
        if self.cores.saturating_sub(1) < self.job_concurrency {
            bail!(
                "CI host profile cores ({}) leave fewer than job_concurrency ({}) spare workers; \
                 every job would build single-threaded",
                self.cores,
                self.job_concurrency
            );
        }
        if !is_whole_gigabytes(&self.sccache_size) {
            bail!("CI host profile sccache_size must be a positive whole number followed by G");
        }
        if self.build_cache_size.trim().is_empty() {
            bail!("CI host profile build_cache_size must not be empty");
        }
        if self.cleanup_deadline_seconds == 0 {
            bail!("CI host profile cleanup_deadline_seconds must be positive");
        }
        self.build_cache_budget_bytes()?;
        if self.soft_cleanup_bytes == 0
            || self.soft_cleanup_bytes >= self.aggressive_cleanup_bytes
            || self.aggressive_cleanup_bytes >= self.reject_bytes
            || self.reject_bytes >= self.quota_bytes
        {
            bail!("CI disk thresholds must satisfy 0 < soft < aggressive < reject < quota");
        }
        if self.active_lease_hours == 0 {
            bail!(
                "CI host profile active_lease_hours must be at least one hour; at zero every \
                 lease reads as stale and cleanup takes the workspace a running job holds"
            );
        }
        if self.ci_uid == 0 || self.sync_uid == 0 || self.ci_uid == self.sync_uid {
            bail!("CI and synchronization UIDs must be distinct non-root values");
        }
        if self.gitlab_url.scheme() != "https"
            || self.gitlab_url.host_str().is_none()
            || !self.gitlab_url.username().is_empty()
            || self.gitlab_url.password().is_some()
            || self.gitlab_url.query().is_some()
            || self.gitlab_url.fragment().is_some()
        {
            bail!("gitlab_url must be an HTTPS origin without credentials or query");
        }
        for (name, user) in [
            ("admin_user", self.admin_user.as_str()),
            ("ci_user", self.ci_user.as_str()),
            ("sync_user", self.sync_user.as_str()),
        ] {
            if !safe_account(user) {
                bail!("CI host profile {name} contains unsupported characters");
            }
        }
        Ok(())
    }

    pub(crate) fn validate_macos_layout(&self) -> Result<()> {
        self.validate()?;
        if self.job_concurrency < 2 {
            bail!("macOS job_concurrency must reserve a general slot and a device slot");
        }
        for (name, path) in [
            ("android_home", &self.android_home),
            ("brew_root", &self.brew_root),
            ("cache_root_macos", &self.cache_root_macos),
            ("host_root", &self.host_root),
            ("host_xcode_developer_dir", &self.host_xcode_developer_dir),
        ] {
            if !path.is_absolute() {
                bail!("CI host profile {name} must be an absolute macOS path");
            }
        }
        if let Some(guest) = &self.macos_guest {
            for (name, path) in [
                ("macos_guest.shared_root", &guest.shared_root),
                ("macos_guest.vm_bundle", &guest.vm_bundle),
                (
                    "macos_guest.xcode_developer_dir",
                    &guest.xcode_developer_dir,
                ),
            ] {
                if !path.is_absolute() {
                    bail!("CI host profile {name} must be an absolute macOS path");
                }
            }
        }
        if self.host_root.parent() != Some(Path::new("/Volumes")) {
            bail!("host_root must name a dedicated volume directly below /Volumes");
        }
        if self
            .build_root
            .as_ref()
            .is_some_and(|build_root| !build_root.is_absolute())
        {
            bail!("CI host profile build_root must be an absolute macOS path");
        }
        Ok(())
    }

    pub(crate) fn require_macos_guest(&self) -> Result<&MacosGuest> {
        self.macos_guest.as_ref().context(
            "this command requires a [macos_guest] section in the macOS CI host profile; \
             native-only hosts omit it",
        )
    }

    pub(crate) fn gitlab_origin(&self) -> String {
        self.gitlab_url.as_str().trim_end_matches('/').to_string()
    }

    pub(crate) fn build_root(&self) -> &Path {
        self.build_root.as_deref().unwrap_or(&self.host_root)
    }

    pub(crate) fn build_cache_budget_bytes(&self) -> Result<u64> {
        parse_build_cache_size(&self.build_cache_size)
            .context("CI host profile build_cache_size is invalid")
    }

    pub(crate) fn cleanup_deadline(&self) -> Duration {
        Duration::from_secs(self.cleanup_deadline_seconds)
    }

    /// The headroom a job insists on before it starts. The host stops handing
    /// out work once the CI volume passes `reject_bytes`, so the room left at
    /// that point is what the policy already considers too little to start on.
    pub(crate) const fn free_bytes_for_a_job(&self) -> u64 {
        self.quota_bytes.saturating_sub(self.reject_bytes)
    }

    /// How long the gate lets a full volume come back before it refuses.
    ///
    /// The room a refused job is missing is room its neighbours hold, not room
    /// that is gone: eight slots share this volume, and a checkout stops being
    /// active on its own once the job holding it ends. Six merge requests were
    /// refused in one afternoon, one of them 53 MB short, and every one of them
    /// passed on a manual retry against unchanged code. Waiting costs the slot
    /// that retry costs anyway.
    pub(crate) const fn job_room_wait(&self) -> Duration {
        Duration::from_secs(self.job_room_wait_seconds)
    }

    /// `tart` resolves VM names under `TART_HOME`, and the configured bundle
    /// is `<TART_HOME>/vms/<name>`. A launch agent inherits none of the
    /// shell's environment, so without this it looks in `~/.tart` and cannot
    /// see the base image at all. Native-only hosts omit `[macos_guest]` and
    /// return `Ok(None)`.
    pub(crate) fn tart_home(&self) -> Result<Option<&Path>> {
        let Some(guest) = &self.macos_guest else {
            return Ok(None);
        };
        guest
            .vm_bundle
            .parent()
            .and_then(Path::parent)
            .map(Some)
            .context("macos_guest.vm_bundle must be <TART_HOME>/vms/<name>")
    }

    /// The guest mounts this bundle instead of carrying its own Xcode, so the
    /// pinned version is whatever the host has, and the image stays small.
    pub(crate) fn host_xcode_app(&self) -> Result<&Path> {
        self.host_xcode_developer_dir
            .parent()
            .and_then(Path::parent)
            .filter(|bundle| bundle.extension().is_some_and(|kind| kind == "app"))
            .context("host_xcode_developer_dir must be <Xcode>.app/Contents/Developer")
    }

    /// `launchd` starts agents with a minimal PATH, so any agent that shells
    /// out to a Homebrew or Cargo tool has to be told where they live.
    pub(crate) fn agent_path(&self, home: &Path) -> String {
        format!(
            "{}:{}:{}:/usr/bin:/bin:/usr/sbin:/sbin",
            self.brew_root.join("bin").display(),
            self.brew_root.join("sbin").display(),
            home.join(".cargo/bin").display()
        )
    }

    pub(crate) fn brew_tool(&self, name: &str) -> PathBuf {
        self.brew_root.join("bin").join(name)
    }

    pub(crate) fn java_home(&self) -> PathBuf {
        self.brew_root
            .join("opt/openjdk@17/libexec/openjdk.jdk/Contents/Home")
    }
}

#[derive(Debug, derive_more::Display, derive_more::Error)]
#[display("{value:?} must be a positive whole number followed by GB and fit in u64 bytes")]
#[error(ignore)]
pub(crate) struct BuildCacheSizeError {
    value: String,
}

/// Budget a profile inherits when it predates the field, and a floor rather
/// than a fleet's working set: it is one ceiling for every target directory
/// the host holds, so a machine serving more than a couple of runners has to
/// name its own.
///
/// It did not read that way, and the Linux host inherited it. Twenty-five
/// runner caches whose natural total is 524 GB were held to 25 GB, so every
/// hourly pass freed 470 GB and every job that followed compiled the workspace
/// from `unicode-ident` — seven minutes of build in front of two minutes of
/// tests. A profile that serves a fleet sets `build_cache_size` from what the
/// fleet actually builds and what its volume can spare.
/// A compiler-cache budget as kache and sccache both read it: a positive
/// whole number of gigabytes followed by `G`.
pub(crate) fn is_whole_gigabytes(size: &str) -> bool {
    size.strip_suffix('G').is_some_and(|digits| {
        digits.bytes().all(|byte| byte.is_ascii_digit()) && digits.bytes().any(|byte| byte != b'0')
    })
}

pub(crate) fn default_build_cache_size() -> String {
    "25GB".to_owned()
}

/// The Mac mini this fleet was sized on.
const fn default_cores() -> usize {
    10
}

/// Two admitted jobs: what the disk budget and the core count agree on. Two
/// keep the required parallelism while leaving four Cargo workers to each on
/// this ten-core host; three measured slower and evicted a third test tree.
const fn default_job_concurrency() -> usize {
    2
}

const fn default_active_lease_hours() -> u64 {
    12
}

fn default_always_on_agents() -> Vec<String> {
    [
        "gitlab-runner",
        "gitlab-runner-control",
        "gitlab-runner-device",
        "gitlab-runner-measured",
    ]
    .map(String::from)
    .to_vec()
}

pub(crate) const fn default_log_limit_bytes() -> u64 {
    20_000_000
}

fn default_removable_roots() -> Vec<String> {
    ["cache", "logs", "vm", "workspaces"]
        .map(String::from)
        .to_vec()
}

/// Cleanup takes whole any cache directory this list does not name, so a
/// namespace that has an owner belongs here even when nothing writes to it for
/// a week. The container's Cargo home is one: the runner names it on the cache
/// share, and its registry would otherwise be fetched again after every quiet
/// week.
///
/// The code-owned name is spelled once, in
/// [`CARGO_HOME_DIR`](consts::CARGO_HOME_DIR), so a profile that never
/// overrides this key cannot spell it a second way.
fn default_cache_namespaces() -> Vec<String> {
    [
        consts::CARGO_HOME_DIR,
        "gitlab-runner",
        consts::KACHE_DIR,
        "quarantine",
        "review",
        "trusted",
    ]
    .map(String::from)
    .to_vec()
}

/// Long enough for a pass that walks hundreds of gigabytes of trees, short
/// enough that a wedged one costs a handful of cleanup ticks rather than the
/// day a host lost to one.
pub(crate) fn default_cleanup_deadline_seconds() -> u64 {
    30 * 60
}

/// Matched to the heartbeat a dead job leaves behind.
///
/// A checkout is held either by a live job or by the stale claim of one that
/// was killed, and the claim expires after ten minutes. Waiting that long is
/// what it takes for the worst case to become reclaimable on its own; waiting
/// longer only holds a slot open against a volume that genuinely has no room.
pub(crate) const fn default_job_room_wait_seconds() -> u64 {
    600
}

pub(crate) fn parse_build_cache_size(value: &str) -> Result<u64, BuildCacheSizeError> {
    const BYTES_PER_GIGABYTE: u64 = 1_000_000_000;

    let invalid = || BuildCacheSizeError {
        value: value.to_owned(),
    };
    let digits = value.strip_suffix("GB").ok_or_else(invalid)?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    digits
        .parse::<u64>()
        .ok()
        .filter(|gigabytes| *gigabytes > 0)
        .and_then(|gigabytes| gigabytes.checked_mul(BYTES_PER_GIGABYTE))
        .ok_or_else(invalid)
}

fn safe_account(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_checkout_cleanup_is_opt_in_and_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.toml");
        let mut host = super::super::fixture().host;
        assert!(host.pipeline_checkout_cleanup.is_none());
        host.stage(&path).unwrap().persist().unwrap();
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("pipeline_checkout_cleanup")
        );

        host.pipeline_checkout_cleanup = Some(PipelineCheckoutCleanup {
            project_path: "group/subgroup/project".into(),
            token_file: directory.path().join("read-api.token"),
        });
        host.stage(&path).unwrap().persist().unwrap();
        let loaded = CiHost::load(&path).unwrap();
        let cleanup = loaded.pipeline_checkout_cleanup.unwrap();
        assert_eq!(cleanup.project_path, "group/subgroup/project");
        assert_eq!(cleanup.token_file, directory.path().join("read-api.token"));
    }

    #[test]
    fn pipeline_checkout_cleanup_rejects_ambiguous_project_paths() {
        for project_path in [
            "",
            "group",
            "/group/project",
            "group//project",
            "group/../project",
            "group/./project",
            "group/project/",
            "group/%2fproject",
            "group\\project/name",
        ] {
            let mut host = super::super::fixture().host;
            host.pipeline_checkout_cleanup = Some(PipelineCheckoutCleanup {
                project_path: project_path.into(),
                token_file: PathBuf::from("/private/ci/read-api.token"),
            });
            assert!(
                host.validate().is_err(),
                "accepted project path {project_path}"
            );
        }
    }

    #[test]
    fn pipeline_checkout_cleanup_requires_an_absolute_token_path() {
        for token_file in ["read-api.token", "/private/ci/../read-api.token"] {
            let mut host = super::super::fixture().host;
            host.pipeline_checkout_cleanup = Some(PipelineCheckoutCleanup {
                project_path: "group/project".into(),
                token_file: PathBuf::from(token_file),
            });
            assert!(host.validate().is_err(), "accepted token path {token_file}");
        }
    }

    #[test]
    fn build_cache_size_converts_decimal_gigabytes_to_bytes() {
        assert_eq!(parse_build_cache_size("25GB").unwrap(), 25_000_000_000);
    }

    #[test]
    fn build_cache_size_rejects_garbage() {
        assert!(parse_build_cache_size("twenty-five").is_err());
    }

    #[test]
    fn ci_host_rejects_an_empty_build_cache_size() {
        let mut host = super::super::fixture().host;
        host.build_cache_size.clear();

        assert!(host.validate().is_err());
    }

    #[test]
    fn ci_host_rejects_a_zero_sccache_budget() {
        let mut host = super::super::fixture().host;
        host.sccache_size = "0G".to_owned();

        assert!(host.validate().is_err());
    }

    #[test]
    fn ci_host_rejects_a_non_whole_g_sccache_budget() {
        let mut host = super::super::fixture().host;
        host.sccache_size = "50GB".to_owned();

        assert!(host.validate().is_err());
    }

    #[test]
    fn ci_host_load_accepts_a_profile_without_a_build_cache_size() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.toml");
        let host = super::super::fixture().host;
        host.stage(&path).unwrap().persist().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let without: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("build_cache_size"))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without).unwrap();

        assert_eq!(
            CiHost::load(&path).unwrap().build_cache_size,
            default_build_cache_size()
        );
    }

    /// A deadline every installed profile predates, so refusing to load
    /// without it would take cleanup down on the hosts it was written for.
    #[test]
    fn ci_host_load_accepts_a_profile_without_a_cleanup_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.toml");
        let host = super::super::fixture().host;
        host.stage(&path).unwrap().persist().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let without: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("cleanup_deadline_seconds"))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without).unwrap();

        assert_eq!(
            CiHost::load(&path).unwrap().cleanup_deadline_seconds,
            default_cleanup_deadline_seconds()
        );
    }

    /// A deadline of zero arms a watchdog that fires before the pass starts,
    /// so the host would never finish a cleanup again.
    #[test]
    fn ci_host_rejects_a_cleanup_deadline_of_zero() {
        let mut host = super::super::fixture().host;
        host.cleanup_deadline_seconds = 0;

        assert!(host.validate().is_err());
    }

    /// Installed profiles predate the wait. Loading them without one has to
    /// yield the wait, not zero, or the gate refuses as instantly as before.
    #[test]
    fn ci_host_load_accepts_a_profile_without_a_job_room_wait() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.toml");
        let host = super::super::fixture().host;
        host.stage(&path).unwrap().persist().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let without: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("job_room_wait_seconds"))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without).unwrap();

        assert_eq!(
            CiHost::load(&path).unwrap().job_room_wait(),
            Duration::from_secs(default_job_room_wait_seconds())
        );
    }

    /// A host that wants a different wait gets it, so the policy stays the
    /// profile's rather than this file's.
    #[test]
    fn a_configured_job_room_wait_replaces_the_default() {
        let mut host = super::super::fixture().host;
        host.job_room_wait_seconds = default_job_room_wait_seconds() + 45;

        assert_eq!(
            host.job_room_wait(),
            Duration::from_secs(default_job_room_wait_seconds() + 45)
        );
    }

    /// Every installed profile predates the guest, and a mac that serves no
    /// Windows lane never grows the section. Refusing to load without it would
    /// take cleanup down on hosts that have nothing to do with Windows.
    #[test]
    fn ci_host_load_accepts_a_profile_with_no_windows_guest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.toml");
        super::super::fixture()
            .host
            .stage(&path)
            .unwrap()
            .persist()
            .unwrap();

        assert!(CiHost::load(&path).unwrap().windows.is_none());
    }

    #[test]
    fn a_profile_that_declares_a_windows_guest_carries_its_data_disk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.toml");
        let mut host = super::super::fixture().host;
        host.windows = Some(WindowsGuest {
            vcpus: 4,
            memory_mib: 8192,
            data_disk_gib: 80,
        });
        host.stage(&path).unwrap().persist().unwrap();

        assert_eq!(
            CiHost::load(&path).unwrap().windows.unwrap().data_disk_gib,
            80
        );
    }

    #[test]
    fn ci_host_load_rejects_garbage_build_cache_size() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.toml");
        let mut host = super::super::fixture().host;
        host.build_cache_size = "25GiB".to_owned();
        host.stage(&path).unwrap().persist().unwrap();

        let error = CiHost::load(&path).unwrap_err();

        assert!(format!("{error:#}").contains("positive whole number followed by GB"));
    }

    #[test]
    fn macos_build_root_must_be_absolute() {
        let mut host = super::super::fixture().host;
        host.build_root = Some(PathBuf::from("case-folding-build-root"));

        let error = host.validate_macos_layout().unwrap_err();

        assert!(format!("{error:#}").contains("build_root must be an absolute macOS path"));
    }

    #[test]
    fn account_names_are_bounded() {
        assert!(safe_account("kithara-ci"));
        assert!(!safe_account("../root"));
        assert!(!safe_account("ci user"));
    }

    /// A job cannot see the CI volume the way the host does, so it asks for
    /// room instead of occupancy. The room it asks for is the same policy read
    /// from the other end, and the ordering `validate` enforces keeps it above
    /// zero.
    #[test]
    fn a_job_asks_for_the_room_the_host_policy_reserves() {
        let mut host = super::super::fixture().host;
        host.soft_cleanup_bytes = 240;
        host.aggressive_cleanup_bytes = 270;
        host.reject_bytes = 285;
        host.quota_bytes = 300;
        assert_eq!(host.free_bytes_for_a_job(), 15);
        assert!(host.validate().is_ok());
        assert!(host.free_bytes_for_a_job() > 0);
    }

    /// Seeded away from the defaults on both sides: a baseline read from the
    /// default cannot prove the check fires.
    #[test]
    fn a_profile_with_fewer_usable_cores_than_jobs_is_refused() {
        let mut host = super::super::fixture().host;
        host.cores = 4;
        host.job_concurrency = 5;

        let error = host
            .validate()
            .expect_err("a machine that cannot give each job a worker must not load");

        assert!(format!("{error:#}").contains("job_concurrency"));
    }

    #[test]
    fn a_profile_that_admits_no_job_at_all_is_refused() {
        let mut host = super::super::fixture().host;
        host.job_concurrency = 0;

        assert!(host.validate().is_err());
    }

    #[test]
    fn a_macos_profile_reserves_both_general_and_device_capacity() {
        let mut host = super::super::fixture().host;
        host.job_concurrency = 1;
        host.validate()
            .expect("one worker is valid outside the Mac layout");
        let error = host
            .validate_macos_layout()
            .expect_err("Mac needs a general and a device slot");
        assert!(format!("{error:#}").contains("job_concurrency"));
    }

    /// Zero is not a short lease: `older_than` reads every marker as expired,
    /// so the sweep takes the workspace the running job is building in.
    #[test]
    fn a_profile_whose_lease_expires_immediately_is_refused() {
        let mut host = super::super::fixture().host;
        host.active_lease_hours = 0;

        let error = host
            .validate()
            .expect_err("a lease that is stale on creation must not load");

        assert!(format!("{error:#}").contains("active_lease_hours"));
    }

    #[test]
    fn a_profile_that_leaves_each_job_a_worker_loads() {
        let mut host = super::super::fixture().host;
        host.cores = 4;
        host.job_concurrency = 3;

        host.validate()
            .expect("three jobs fit in three spare cores");
    }

    /// The tracked fixture still describes the machine the constants described.
    #[test]
    fn the_fixture_profile_keeps_todays_topology() {
        let host = super::super::fixture().host;

        assert_eq!(host.cores, 10);
        assert_eq!(host.job_concurrency, 2);
    }

    /// The tracked fixture is the operator's field catalogue
    /// (`docs/guides/ci-host.md`), so it spells the code-owned cache directory
    /// a second time. This is the only place that spelling can drift from the
    /// constant without a compiler error.
    #[test]
    fn the_fixture_names_the_code_owned_directories_the_way_the_code_does() {
        let host = super::super::fixture().host;

        assert!(
            host.cache_namespaces
                .iter()
                .any(|namespace| namespace == consts::CARGO_HOME_DIR),
            "an operator profile that omits the container's Cargo home loses it to cleanup"
        );
        assert!(
            host.cache_namespaces
                .iter()
                .any(|namespace| namespace == consts::KACHE_DIR),
            "an operator profile that omits kache's directory loses its host files and store to cleanup"
        );
    }

    /// An installed profile predating the fields must still load: the binary
    /// reaches every host before its profile does, and one that refused would
    /// take every lane down with it.
    #[test]
    fn a_profile_without_a_topology_still_loads() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("mac-host.toml");
        let source =
            crate::testing::workspace::root().join("xtask/tests/fixtures/ci-mac-host.toml");
        let text = fs::read_to_string(&source).expect("fixture profile");
        let without: String = text
            .lines()
            .filter(|line| {
                let line = line.trim_start();
                !line.starts_with("cores") && !line.starts_with("job_concurrency")
            })
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(
            !without.contains("cores") && !without.contains("job_concurrency"),
            "the stripped profile must really lack the keys, or the defaults below \
             prove nothing: the fixture already carries today's values"
        );
        fs::write(&path, without).expect("write profile");

        let host = CiHost::load(&path).expect("a profile without a topology loads");

        assert_eq!(host.cores, 10);
        assert_eq!(host.job_concurrency, 2);
    }

    /// Every moved value keeps today's setting, so a profile that configures
    /// none of them behaves exactly as the constants did.
    ///
    /// Installed profiles predate all six keys, so the defaults are not a
    /// corner case: they are what every host on the fleet actually loads.
    #[test]
    fn the_storage_policy_defaults_match_the_constants_they_replace() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ci-host.toml");
        let host = super::super::fixture().host;
        host.stage(&path).unwrap().persist().unwrap();
        let mut emitted: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for key in [
            "always_on_agents",
            "active_lease_hours",
            "log_limit_bytes",
            "removable_roots",
            "cache_namespaces",
        ] {
            assert!(
                emitted.remove(key).is_some(),
                "the profile must round-trip {key} so an operator can override it"
            );
        }
        fs::write(&path, toml::to_string_pretty(&emitted).unwrap()).unwrap();

        let host = CiHost::load(&path).unwrap();

        assert_eq!(
            host.always_on_agents,
            [
                "gitlab-runner",
                "gitlab-runner-control",
                "gitlab-runner-device",
                "gitlab-runner-measured"
            ]
        );
        assert_eq!(host.active_lease_hours, 12);
        assert_eq!(host.log_limit_bytes, 20_000_000);
        assert_eq!(host.removable_roots, ["cache", "logs", "vm", "workspaces"]);
        assert_eq!(
            host.cache_namespaces,
            [
                consts::CARGO_HOME_DIR,
                "gitlab-runner",
                consts::KACHE_DIR,
                "quarantine",
                "review",
                "trusted"
            ]
        );
    }

    #[test]
    fn native_only_macos_profile_loads_without_vm_fields() {
        let host = super::super::fixture().host;
        assert!(host.macos_guest.is_none());
        assert_eq!(host.tart_home().unwrap(), None);
        host.validate_macos_layout().unwrap();
    }

    #[test]
    fn guest_operations_explain_missing_macos_guest_section() {
        let host = super::super::fixture().host;
        let error = host
            .require_macos_guest()
            .expect_err("native-only profile must refuse guest-only commands");
        assert!(format!("{error:#}").contains("[macos_guest]"), "{error:#}");
    }

    #[test]
    fn load_rejects_removed_vm_keys_and_unknown_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mac-host.toml");
        let source =
            crate::testing::workspace::root().join("xtask/tests/fixtures/ci-mac-host.toml");
        let text = fs::read_to_string(&source).unwrap();
        fs::write(&path, &text).unwrap();
        CiHost::load(&path).expect("native profile loads without guest fields");
        for key in [
            "macos_guest_shared_root",
            "macos_guest_user",
            "macos_guest_xcode_developer_dir",
            "macos_vm_bundle",
            "unknown_typo_field",
        ] {
            fs::write(&path, format!("{text}\n{key} = \"obsolete\"\n")).unwrap();
            let error = CiHost::load(&path).expect_err("removed fields are no longer accepted");
            assert!(format!("{error:#}").contains(key), "{error:#}");
        }
    }
}
