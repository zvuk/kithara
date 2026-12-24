use std::{
    collections::{BTreeMap, BTreeSet},
    net::{Ipv4Addr, SocketAddrV4},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use kithara_devtools::common::project::load_config;
use serde::{Deserialize, Serialize};

use super::container::Container;
use crate::ci::{
    cache::scope_bucket,
    config::{
        default_build_cache_size, default_cleanup_deadline_seconds, default_job_room_wait_seconds,
        is_simple_token, is_whole_gigabytes, parse_build_cache_size,
    },
    environment::CacheTrust,
};

/// Machine profile of one Linux CI host: the runners it serves and what each
/// can consume. It is provisioned per machine and never tracked in the
/// repository; the reviewed build contract lives in
/// [`crate::ci::config::CiPins`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinuxHost {
    /// Enable bounded host writeback for this machine.
    #[serde(default)]
    pub(super) bounded_writeback: bool,
    /// Positive decimal gigabytes, such as `25GB`. Defaulted: installed
    /// profiles predate it, and refusing to load would kill the cleanup.
    #[serde(default = "default_build_cache_size")]
    pub(crate) build_cache_size: String,
    /// Directory holding the caches jobs keep between runs.
    pub(crate) cache_root: PathBuf,
    /// Volume for scoped compiler stores and default lane slots.
    #[serde(default)]
    pub(super) compiler_cache_root: Option<PathBuf>,
    /// Scoped credentials with an endpoint reachable from image builds.
    pub(crate) image_cache_env_file: PathBuf,
    /// Whole gigabytes, such as `50G`, each trust's compiler-cache store can
    /// hold. Defaulted: installed profiles predate the store.
    #[serde(default = "default_compiler_cache_size")]
    pub(crate) compiler_cache_size: String,
    /// How long one cleanup pass can run before systemd ends it as wedged.
    /// Defaulted: installed profiles predate it, and refusing to load would
    /// kill the cleanup.
    #[serde(default = "default_cleanup_deadline_seconds")]
    pub(crate) cleanup_deadline_seconds: u64,
    /// Docker network the runners are confined to.
    pub(crate) network: String,
    /// Address block of that network, fenced off from the rest of the machine.
    pub(crate) subnet: String,
    /// Exact private TCP destinations required by the native control/cache boundary.
    #[serde(default)]
    pub(super) private_egress: Vec<SocketAddrV4>,
    /// Bytes a job needs free on `cache_root`'s volume before it starts:
    /// the room one cold lane build takes. Required: the room depends on the
    /// machine's builds, and no number fits every machine.
    pub(crate) free_bytes_for_a_job: u64,
    /// How long a job waits for that room before refusing to start.
    /// Defaulted as on the Mac: it is matched to the claim a dead job leaves,
    /// not to the machine.
    #[serde(default = "default_job_room_wait_seconds")]
    pub(crate) job_room_wait_seconds: u64,
    /// Serialised last: TOML requires tables after plain values.
    ///
    /// The repositories this machine serves, each with the token that mints
    /// registrations for it. Each GitHub registration binds to one repository.
    /// Serving two repositories needs two credentials and separate runners.
    #[serde(default)]
    pub(crate) repositories: Vec<RepositoryCredential>,
    pub(crate) runners: Vec<LinuxRunner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) gitlab: Option<GitlabManager>,
    /// The Windows guest this machine hosts, if it hosts one.
    #[serde(default)]
    pub(crate) windows: Option<WindowsGuest>,
}

/// One repository this machine serves, and the token that speaks for it.
///
/// Kept apart from runners so each secret path is written once per repository.
/// Reading the profile shows which repositories the machine serves directly.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepositoryCredential {
    /// `owner/name` of the repository.
    pub(crate) name: String,
    /// File holding the token that mints registrations for it.
    pub(crate) token_file: PathBuf,
}

/// Native manager bindings kept outside the validation catalog.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitlabManager {
    pub(super) service: String,
    pub(super) binary: PathBuf,
    pub(super) config_file: PathBuf,
    pub(super) helper_image: String,
}

/// The native registration that owns one runner's resource envelope.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "provider", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum RunnerTarget {
    Github {
        repository: String,
    },
    Gitlab {
        url: String,
        project: u64,
        token_file: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_file: Option<PathBuf>,
    },
}

/// A Windows virtual machine serving the lane that needs a real Windows.
///
/// Cross-compiling to MSVC answers whether the code builds; only a guest
/// answers whether it runs.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowsGuest {
    pub(crate) name: String,
    /// Which repository of [`LinuxHost::repositories`] this guest enrols with.
    pub(crate) repository: String,
    /// Scoped credentials with an endpoint reachable from the guest network.
    pub(crate) sccache_s3_env_file: PathBuf,
    pub(crate) vcpus: u32,
    pub(crate) memory_mib: u32,
    pub(crate) disk_gib: u32,
    /// Labels a workflow selects this guest by.
    pub(crate) labels: Vec<String>,
    /// libvirt network the guest is attached to. This differs from the Docker
    /// container network; names do not carry across them.
    #[serde(default = "default_libvirt_network")]
    pub(crate) network: String,
}

fn default_libvirt_network() -> String {
    "default".to_owned()
}

/// One runner served by this machine.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinuxRunner {
    /// Identifies the runner's service, registration, and container.
    pub(crate) name: String,
    /// Native repository or project registration; no provider is implicit.
    pub(crate) target: RunnerTarget,
    /// Mode-0600 S3 credentials scoped to this runner's cache namespace.
    pub(crate) sccache_s3_env_file: PathBuf,
    /// Whether these credentials can publish immutable target snapshots.
    pub(crate) cache_trust: CacheTrust,
    /// Isolates mutable cache files for runners sharing the same credentials and trust.
    pub(crate) cache_scope: String,
    /// Optional slot volume for this runner. Slots retain their cache scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) build_slots_root: Option<PathBuf>,
    /// CPU budget for one job. Without an affinity override, the allocator
    /// assigns this many logical CPUs and Cargo sees that set.
    pub(crate) cpus: u32,
    /// Optional scheduler affinity for an ordinary runner. With an explicit
    /// set, `cpus` also sets the
    /// container CPU quota and Cargo worker count. Other runners keep their
    /// assigned CPU sets and no CFS quota.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) cpu_affinity: Vec<usize>,
    /// Positive bytes, or whole K/M/G/T units of 1024, accepted by Docker.
    pub(crate) memory: String,
    /// Labels a workflow selects this runner by.
    pub(crate) labels: Vec<String>,
    /// Host devices the job needs, such as `/dev/kvm` for an emulator.
    #[serde(default)]
    pub(crate) devices: Vec<PathBuf>,
    /// Groups the job joins on top of its own. Device nodes typically belong
    /// to a host group whose GID varies per machine.
    #[serde(default)]
    pub(crate) groups: Vec<u32>,
    /// Which image this runner starts from.
    #[serde(default)]
    pub(crate) flavor: RunnerFlavor,
}

/// The images a runner can be built on. A plain runner carries the workspace
/// toolchain; an Android one carries an emulator on top of it.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) enum RunnerFlavor {
    #[default]
    Plain,
    Android,
}

/// What one scope's store can hold when the profile does not say: every
/// runner of the scope shares it, and kache evicts to it.
fn default_compiler_cache_size() -> String {
    "50G".to_owned()
}

impl LinuxHost {
    pub(super) fn compiler_cache_root(&self) -> PathBuf {
        self.compiler_cache_root
            .clone()
            .unwrap_or_else(|| self.cache_root.join(crate::consts::KACHE_DIR))
    }

    pub(crate) fn load(path: &Path) -> Result<Self> {
        load_config(path, "Linux CI profile", Self::validate)
    }

    /// Check host paths, budgets and runner trust bindings.
    ///
    /// Reject zero cleanup deadlines because systemd treats zero as no timeout.
    /// Reject zero free-space budgets so full disks cannot admit work.
    /// Reject cache layouts that expose a compiler store to build eviction.
    pub(crate) fn validate(&self) -> Result<()> {
        if self.build_cache_size.trim().is_empty() {
            bail!("Linux CI profile build_cache_size must not be empty");
        }
        self.build_cache_budget_bytes()?;
        if !is_whole_gigabytes(&self.compiler_cache_size) {
            bail!(
                "Linux CI profile compiler_cache_size must be a positive whole number followed by G"
            );
        }
        if self.cleanup_deadline_seconds == 0 {
            bail!("Linux CI profile cleanup_deadline_seconds must be positive");
        }
        require_absolute_cache_path(&self.cache_root, "cache_root")?;
        if let Some(root) = &self.compiler_cache_root {
            require_absolute_cache_path(root, "compiler_cache_root")?;
        }
        if !self.image_cache_env_file.is_absolute() {
            bail!("Linux CI image builds must name their S3 environment by absolute path");
        }
        if !is_simple_token(&self.network) {
            bail!("Linux CI profile network contains unsupported characters");
        }
        parse_subnet(&self.subnet)?;
        if self
            .private_egress
            .iter()
            .any(|destination| !destination.ip().is_private() || destination.port() == 0)
        {
            bail!("private CI egress must name private IPv4 addresses and nonzero TCP ports");
        }
        if self.free_bytes_for_a_job == 0 {
            bail!("Linux CI profile free_bytes_for_a_job must be positive");
        }
        let github = self.windows.is_some()
            || self
                .runners
                .iter()
                .any(|runner| matches!(runner.target, RunnerTarget::Github { .. }));
        let gitlab = self
            .runners
            .iter()
            .any(|runner| matches!(runner.target, RunnerTarget::Gitlab { .. }));
        if github && self.repositories.is_empty() {
            bail!("Linux CI profile must define at least one repository");
        }
        if !github && !self.repositories.is_empty() {
            bail!("GitLab-only profiles cannot declare GitHub credentials");
        }
        match (gitlab, &self.gitlab) {
            (true, Some(manager)) => manager.validate()?,
            (false, None) => {}
            _ => bail!("GitLab manager configuration must match declared GitLab workers"),
        }
        let mut repositories = BTreeSet::new();
        for credential in &self.repositories {
            credential.validate()?;
            if !repositories.insert(credential.name.as_str()) {
                bail!(
                    "Linux CI profile defines repository {} twice",
                    credential.name
                );
            }
        }
        if self.runners.is_empty() {
            bail!("Linux CI profile must define at least one runner");
        }
        if let Some(windows) = &self.windows {
            windows.validate()?;
            self.credential(&windows.repository)?;
        }
        let mut seen = BTreeSet::new();
        let mut scopes = BTreeMap::new();
        let mut gitlab_tokens = BTreeSet::new();
        for runner in &self.runners {
            runner.validate()?;
            match &runner.target {
                RunnerTarget::Github { repository } => {
                    self.credential(repository)?;
                }
                RunnerTarget::Gitlab {
                    url,
                    project,
                    token_file,
                    ca_file,
                } => {
                    let origin = reqwest::Url::parse(url).context("invalid GitLab server URL")?;
                    if origin.scheme() != "https"
                        || !origin.username().is_empty()
                        || origin.password().is_some()
                        || origin.query().is_some()
                        || origin.fragment().is_some()
                        || *project == 0
                        || !token_file.is_absolute()
                        || ca_file.as_ref().is_some_and(|path| !path.is_absolute())
                    {
                        bail!(
                            "GitLab workers require an HTTPS server, positive project and absolute credential paths"
                        );
                    }
                    if !gitlab_tokens.insert(token_file) {
                        bail!("GitLab workers cannot share a runner credential file");
                    }
                }
            }
            if !seen.insert(runner.name.as_str()) {
                bail!("Linux CI profile defines runner {} twice", runner.name);
            }
            let binding = (runner.cache_trust, &runner.sccache_s3_env_file);
            if let Some(previous) = scopes.insert(&runner.cache_scope, binding)
                && previous != binding
            {
                bail!(
                    "Linux CI cache scope {} binds different credentials or trust levels",
                    runner.cache_scope
                );
            }
        }
        Container::validate_cache_paths(self)
    }

    pub(crate) fn build_cache_budget_bytes(&self) -> Result<u64> {
        parse_build_cache_size(&self.build_cache_size)
            .context("Linux CI profile build_cache_size is invalid")
    }

    /// The credential a runner or guest registers with, by the repository it
    /// names. Unknown names fail here rather than reaching GitHub as a 404.
    pub(crate) fn credential(&self, repository: &str) -> Result<&RepositoryCredential> {
        self.repositories
            .iter()
            .find(|credential| credential.name == repository)
            .with_context(|| {
                format!("Linux CI profile has no credential for repository {repository}")
            })
    }

    pub(crate) fn runner(&self, name: &str) -> Result<&LinuxRunner> {
        self.runners
            .iter()
            .find(|runner| runner.name == name)
            .with_context(|| format!("Linux CI profile has no runner named {name}"))
    }
}

impl GitlabManager {
    fn validate(&self) -> Result<()> {
        if !self.service.ends_with(".service") || !is_simple_token(&self.service) {
            bail!("GitLab manager must name its owned systemd service");
        }
        if !self.binary.is_absolute()
            || !self.config_file.is_absolute()
            || self.binary.to_string_lossy().contains(char::is_whitespace)
            || self
                .config_file
                .to_string_lossy()
                .contains(char::is_whitespace)
        {
            bail!("GitLab manager binary and configuration paths must be absolute");
        }
        if !self
            .helper_image
            .split_once("@sha256:")
            .is_some_and(|(image, digest)| {
                !image.is_empty()
                    && digest.len() == 64
                    && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            bail!("GitLab helper image must name its immutable SHA-256 repository digest");
        }
        Ok(())
    }
}

impl RepositoryCredential {
    fn validate(&self) -> Result<()> {
        if !valid_repository(&self.name) {
            bail!(
                "Linux CI profile repository {} must read owner/name",
                self.name
            );
        }
        if !self.token_file.is_absolute() {
            bail!(
                "Linux CI profile repository {} must name its token file by absolute path",
                self.name
            );
        }
        Ok(())
    }
}

impl WindowsGuest {
    /// Check Windows 11 minimum resources and guest registration settings.
    fn validate(&self) -> Result<()> {
        if !self.sccache_s3_env_file.is_absolute() {
            bail!("the Windows guest must name its S3 cache environment by absolute path");
        }
        if !is_simple_token(&self.name) {
            bail!("Linux CI profile's Windows guest name is unusable");
        }
        if self.vcpus < 2 || self.memory_mib < 4096 || self.disk_gib < 64 {
            bail!("the Windows guest needs at least 2 vCPUs, 4 GiB, and 64 GiB");
        }
        if !is_simple_token(&self.network) {
            bail!("the Windows guest's network name is unusable");
        }
        if self.labels.is_empty() || self.labels.iter().any(|label| !is_simple_token(label)) {
            bail!("the Windows guest has an unusable label");
        }
        Ok(())
    }
}

impl LinuxRunner {
    /// The aggregate worker ceiling in bytes.
    pub(super) fn memory_bytes(&self) -> Result<u64> {
        let value = self.memory.as_str();
        let last = value.chars().last().context("runner memory is empty")?;
        let (number, multiplier) = match last {
            'k' | 'K' => (&value[..value.len() - 1], 1024_u64),
            'm' | 'M' => (&value[..value.len() - 1], 1024_u64.pow(2)),
            'g' | 'G' => (&value[..value.len() - 1], 1024_u64.pow(3)),
            't' | 'T' => (&value[..value.len() - 1], 1024_u64.pow(4)),
            '0'..='9' => (value, 1),
            _ => bail!("runner memory requires integer bytes or a K/M/G/T suffix"),
        };
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            bail!("runner memory requires a positive integer");
        }
        let bytes = number
            .parse::<u64>()?
            .checked_mul(multiplier)
            .context("runner memory overflows bytes")?;
        if bytes == 0 {
            bail!("runner memory must be positive");
        }
        i64::try_from(bytes).context("runner memory exceeds the Docker size range")?;
        Ok(bytes)
    }

    fn validate(&self) -> Result<()> {
        if self
            .build_slots_root
            .as_ref()
            .is_some_and(|root| !root.is_absolute())
        {
            bail!("Linux CI runner build_slots_root must be an absolute path");
        }
        if self
            .build_slots_root
            .as_ref()
            .is_some_and(|root| has_traversal(root))
        {
            bail!("Linux CI runner build_slots_root must not contain traversal");
        }
        scope_bucket(&self.cache_scope)
            .with_context(|| format!("Linux CI runner {} has an invalid cache scope", self.name))?;
        if !is_simple_token(&self.name) {
            bail!("Linux CI runner name contains unsupported characters");
        }
        self.memory_bytes()
            .with_context(|| format!("Linux CI runner {} has an invalid memory size", self.name))?;
        if self.cpus == 0 {
            bail!(
                "Linux CI runner {} must bound its CPU and memory",
                self.name
            );
        }
        if !self.sccache_s3_env_file.is_absolute() {
            bail!(
                "Linux CI runner {} must name its S3 cache environment by absolute path",
                self.name
            );
        }
        if self.labels.is_empty() || self.labels.iter().any(|label| !is_simple_token(label)) {
            bail!("Linux CI runner {} has an unusable label", self.name);
        }
        if self.devices.iter().any(|device| !device.is_absolute()) {
            bail!("Linux CI runner {} names a relative device", self.name);
        }
        Ok(())
    }

    /// The systemd unit and container both carry the runner's own name.
    pub(crate) fn service(&self) -> String {
        format!("kithara-ci-{}.service", self.name)
    }

    pub(crate) fn labels(&self) -> String {
        self.labels.join(",")
    }
}

/// Docker accepts any CIDR here. Parsing checks that a malformed profile cannot
/// widen the generated firewall rules.
pub(super) fn parse_subnet(value: &str) -> Result<(Ipv4Addr, u32)> {
    let (address, prefix) = value
        .split_once('/')
        .with_context(|| format!("Linux CI profile subnet {value} is not a CIDR block"))?;
    let address: Ipv4Addr = address
        .parse()
        .with_context(|| format!("Linux CI profile subnet {value} has no IPv4 address"))?;
    let prefix: u32 = prefix
        .parse()
        .with_context(|| format!("Linux CI profile subnet {value} has no prefix length"))?;
    if !(8..=30).contains(&prefix) {
        bail!("Linux CI profile subnet {value} must have a prefix between 8 and 30");
    }
    Ok((address, prefix))
}

fn valid_repository(value: &str) -> bool {
    value
        .split_once('/')
        .is_some_and(|(owner, name)| is_simple_token(owner) && is_simple_token(name))
}

fn has_traversal(path: &Path) -> bool {
    path.components()
        .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
}

fn require_absolute_cache_path(path: &Path, label: &str) -> Result<()> {
    if !path.is_absolute() {
        bail!("Linux CI profile {label} must be an absolute path");
    }
    if has_traversal(path) {
        bail!("Linux CI profile {label} must not contain traversal");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;

    use super::*;

    /// An installed profile predating the budget must still load. The binary
    /// ships before profiles update, so refusing would stop cleanup on hosts.
    #[test]
    fn a_profile_without_a_build_cache_size_still_loads() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("linux-host.toml");
        let source =
            crate::testing::workspace::root().join("xtask/tests/fixtures/ci-linux-host.toml");
        let text = fs::read_to_string(&source).expect("fixture profile");
        let without: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("build_cache_size"))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without).expect("write profile");

        assert_eq!(
            LinuxHost::load(&path)
                .expect("profile loads")
                .build_cache_size,
            default_build_cache_size()
        );
    }

    /// Installed profiles predate the compiler cache's store, and the binary
    /// reaches every host before its profile does.
    #[test]
    fn a_profile_without_a_compiler_cache_size_still_loads() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("linux-host.toml");
        let source =
            crate::testing::workspace::root().join("xtask/tests/fixtures/ci-linux-host.toml");
        let text = fs::read_to_string(&source).expect("fixture profile");
        let without: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("compiler_cache_size"))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without).expect("write profile");

        assert_eq!(
            LinuxHost::load(&path)
                .expect("profile loads")
                .compiler_cache_size,
            default_compiler_cache_size()
        );
    }

    /// Installed profiles predate the cleanup deadline, and the binary reaches
    /// every host before its profile does.
    #[test]
    fn a_profile_without_a_cleanup_deadline_still_loads() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("linux-host.toml");
        let source =
            crate::testing::workspace::root().join("xtask/tests/fixtures/ci-linux-host.toml");
        let text = fs::read_to_string(&source).expect("fixture profile");
        let without: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("cleanup_deadline_seconds"))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without).expect("write profile");

        assert_eq!(
            LinuxHost::load(&path)
                .expect("profile loads")
                .cleanup_deadline_seconds,
            default_cleanup_deadline_seconds()
        );
    }

    /// A deadline of zero would be written into the unit as no deadline.
    #[test]
    fn a_cleanup_deadline_of_zero_is_refused() {
        let mut host = host_fixture();
        host.cleanup_deadline_seconds = 0;

        assert!(host.validate().is_err());

        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("linux-host.toml");
        fs::write(&path, minimal_profile("cleanup_deadline_seconds = 0\n")).expect("write profile");
        let error = LinuxHost::load(&path).expect_err("zero deadline must fail");
        assert_eq!(
            error.to_string(),
            "Linux CI profile cleanup_deadline_seconds must be positive"
        );
    }

    /// Missing profiles fail as the shared read diagnostic, not a silent default.
    #[test]
    fn a_missing_profile_fails_as_a_read_error() {
        let path = PathBuf::from("/no/such/linux-host.toml");
        let error = LinuxHost::load(&path).expect_err("missing profile must fail");
        assert_eq!(
            error.to_string(),
            format!("read Linux CI profile: {}", path.display())
        );
    }

    /// Malformed TOML fails as the shared parse diagnostic before validation.
    #[test]
    fn a_malformed_profile_fails_as_a_parse_error() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("linux-host.toml");
        fs::write(&path, "[network").expect("write profile");
        let error = LinuxHost::load(&path).expect_err("malformed profile must fail");
        assert_eq!(
            error.to_string(),
            format!("parse Linux CI profile: {}", path.display())
        );
    }

    /// Minimal valid shape with one GitHub runner; `extra` injects overrides.
    fn minimal_profile(extra: &str) -> String {
        format!(
            r#"
cache_root = "/var/lib/kithara-ci"
image_cache_env_file = "/etc/kithara-ci/cache/images.env"
network = "kithara-ci"
subnet = "172.16.240.0/24"
free_bytes_for_a_job = 1
{extra}
[[repositories]]
name = "octocat/kithara"
token_file = "/etc/kithara-ci/tokens/octocat.token"

[[runners]]
name = "kithara-ci-octocat"
sccache_s3_env_file = "/etc/kithara-ci/cache/octocat.env"
cache_trust = "review"
cache_scope = "review"
cpus = 1
memory = "1g"
labels = ["self-hosted"]

[runners.target]
provider = "github"
repository = "octocat/kithara"
"#
        )
    }

    /// kache reads the budget as whole gigabytes; anything else would reach
    /// every container and fail the first compile of each job.
    #[test]
    fn a_compiler_cache_size_is_whole_gigabytes() {
        for size in ["0G", "50GB", "", "1.5G"] {
            let mut host = host_fixture();
            host.compiler_cache_size = size.to_owned();

            assert!(host.validate().is_err(), "{size:?}");
        }
    }

    /// A profile shaped like the machines this command provisions: one plain
    /// runner and one that reaches the hardware a plain one must not.
    pub(crate) fn host_fixture() -> LinuxHost {
        LinuxHost::load(
            &crate::testing::workspace::root().join("xtask/tests/fixtures/ci-linux-host.toml"),
        )
        .expect("the fixture profile must load")
    }

    #[test]
    fn gitlab_only_profiles_require_no_github_repository_or_credential() {
        assert!(gitlab_fixture().repositories.is_empty());
    }

    pub(crate) fn gitlab_fixture() -> LinuxHost {
        LinuxHost::load(
            &crate::testing::workspace::root()
                .join("xtask/tests/fixtures/ci-linux-gitlab-host.toml"),
        )
        .expect("GitLab-only profile")
    }

    #[test]
    fn native_provider_and_project_bindings_are_required_and_unambiguous() {
        for fault in 0..10 {
            let mut raw = toml::Value::try_from(gitlab_fixture()).unwrap();
            match fault {
                0 => {
                    raw["runners"][0]["target"]
                        .as_table_mut()
                        .unwrap()
                        .remove("provider");
                }
                1 => raw["runners"][0]["target"]["provider"] = "unknown".into(),
                2 => {
                    raw["runners"][0]["target"]
                        .as_table_mut()
                        .unwrap()
                        .remove("project");
                }
                3 => {
                    raw["runners"][0]["target"]
                        .as_table_mut()
                        .unwrap()
                        .insert("repository".to_owned(), "octocat/kithara".into());
                }
                4 => {
                    raw.as_table_mut().unwrap().remove("gitlab");
                }
                5 => raw["gitlab"]["binary"] = "gitlab-runner".into(),
                6 => raw["gitlab"]["helper_image"] = "helper:latest".into(),
                7 => raw["runners"][0]["target"]["project"] = 0.into(),
                8 => {
                    raw["runners"][1]["target"]["token_file"] =
                        raw["runners"][0]["target"]["token_file"].clone();
                }
                _ => {
                    raw["repositories"] =
                        toml::Value::try_from(host_fixture()).unwrap()["repositories"].clone();
                }
            }
            assert!(
                !raw.try_into::<LinuxHost>()
                    .is_ok_and(|host| host.validate().is_ok()),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn gitlab_targets_reject_relative_credentials_and_url_credentials() {
        for url in [
            "http://gitlab.example",
            "https://user:password@gitlab.example",
            "https://gitlab.example?token=secret",
        ] {
            let mut host = gitlab_fixture();
            let RunnerTarget::Gitlab {
                url: configured, ..
            } = &mut host.runners[0].target
            else {
                panic!("GitLab fixture");
            };
            *configured = url.to_owned();
            assert!(host.validate().is_err());
        }
        let mut host = gitlab_fixture();
        let RunnerTarget::Gitlab { token_file, .. } = &mut host.runners[0].target else {
            panic!("GitLab fixture");
        };
        *token_file = "token.json".into();
        assert!(host.validate().is_err());
    }

    #[test]
    fn the_fixture_profile_matches_the_machine_contract() {
        let host = host_fixture();
        assert!(host.runner("kithara-ci-octocat").is_ok());
        assert!(host.runner("absent").is_err());
    }

    #[test]
    fn compiler_store_root_requires_an_absolute_path() {
        let mut host = host_fixture();
        host.compiler_cache_root = Some("relative-store".into());

        let error = host.validate().expect_err("relative compiler store");

        assert!(
            error
                .to_string()
                .contains("compiler_cache_root must be an absolute path")
        );
        host.compiler_cache_root = Some("/compiler-store/../compiler-store".into());
        let error = host.validate().expect_err("compiler store traversal");
        assert!(
            error
                .to_string()
                .contains("compiler_cache_root must not contain traversal")
        );
    }

    #[test]
    fn runner_slot_root_is_optional_and_absolute() {
        let mut host = host_fixture();
        assert!(
            host.runners
                .iter()
                .all(|runner| runner.build_slots_root.is_none())
        );
        host.runners[0].build_slots_root = Some("relative-slots".into());
        assert!(host.validate().is_err());
        host.runners[0].build_slots_root = Some("/lane-slots".into());
        host.validate().expect("absolute slot root");
        let loaded: LinuxHost = toml::from_str(&toml::to_string(&host).unwrap()).unwrap();
        loaded.validate().expect("slot root profile round trip");
        assert_eq!(
            loaded.runners[0].build_slots_root,
            host.runners[0].build_slots_root
        );
        assert!(loaded.runners[1].build_slots_root.is_none());

        let cache = PathBuf::from("/ci");
        for (compiler, slots, scope, ok) in [
            (None, None, "review", true),
            (Some("/compiler-store".into()), None, "review", true),
            (Some(cache.clone()), None, "review", true),
            (None, Some("/lane-slots".into()), "review", true),
            (
                Some(cache.clone()),
                Some("/lane-slots".into()),
                "target",
                true,
            ),
            (
                Some(cache.clone()),
                Some(cache.join("scope")),
                "target",
                false,
            ),
            (
                Some(cache.clone()),
                Some(cache.join("kache")),
                "target",
                false,
            ),
            (Some(cache.join("builds")), None, "review", false),
            (Some(cache.clone()), Some(cache.clone()), "scope", false),
            (Some(cache.join("lanes")), None, "review", false),
            (None, Some("/lane-slots/../other".into()), "review", false),
        ] {
            let mut host = host_fixture();
            host.cache_root = cache.clone();
            host.compiler_cache_root = compiler;
            host.runners[0].build_slots_root = slots;
            scope.clone_into(&mut host.runners[0].cache_scope);
            if ok {
                host.validate().expect("disjoint cache layout");
            } else {
                assert!(host.validate().is_err(), "{scope}");
            }
        }
    }

    /// A job told it needs no room would be admitted onto a full volume.
    #[test]
    fn a_job_room_of_zero_is_refused() {
        let mut host = host_fixture();
        host.free_bytes_for_a_job = 0;

        assert!(host.validate().is_err());
    }

    /// The wait is matched to the claim a dead job leaves, as on the Mac.
    #[test]
    fn a_profile_without_a_job_room_wait_waits_as_the_mac_does() {
        assert_eq!(
            host_fixture().job_room_wait_seconds,
            default_job_room_wait_seconds()
        );
    }

    #[test]
    fn a_cache_scope_cannot_bind_different_credentials() {
        let mut host = host_fixture();
        host.runners[1].sccache_s3_env_file = "/etc/kithara-ci/cache/network.env".into();
        let error = host
            .validate()
            .expect_err("a scope must have one credential file");
        assert!(
            error
                .to_string()
                .contains("binds different credentials or trust")
        );
    }

    #[test]
    fn a_cache_scope_cannot_bind_different_trust_levels() {
        let mut host = host_fixture();
        host.runners[1].cache_trust = CacheTrust::Trusted;
        let error = host
            .validate()
            .expect_err("a scope must have one trust level");
        assert!(
            error
                .to_string()
                .contains("binds different credentials or trust")
        );
    }

    #[test]
    fn a_cache_scope_cannot_escape_the_host_cache_root() {
        let mut host = host_fixture();
        "../network".clone_into(&mut host.runners[0].cache_scope);
        assert!(host.validate().is_err());
    }

    /// The point of the split: one machine, two repositories, and each runner
    /// reaching the token of the repository it named - neither is the default.
    #[test]
    fn a_runner_registers_with_the_repository_it_names() {
        let host = host_fixture();
        for (runner, expected, token) in [
            (
                "kithara-ci-octocat",
                "octocat/kithara",
                "/etc/kithara-ci/tokens/octocat.token",
            ),
            (
                "kithara-ci-hubot",
                "hubot/kithara",
                "/etc/kithara-ci/tokens/hubot.token",
            ),
        ] {
            let RunnerTarget::Github { repository } = &host.runner(runner).unwrap().target else {
                panic!("GitHub fixture");
            };
            let credential = host.credential(repository).unwrap();
            assert_eq!(credential.name, expected);
            assert_eq!(credential.token_file, Path::new(token));
        }
    }

    /// A runner naming a repository the machine holds no token for must fail
    /// while the profile is read. Left to run, it would mint a registration
    /// against whatever credential happened to be at hand.
    #[test]
    fn a_runner_naming_an_unknown_repository_is_rejected() {
        let mut host = host_fixture();
        host.runners[0].target = RunnerTarget::Github {
            repository: "someone/else".to_owned(),
        };
        let error = host
            .validate()
            .expect_err("an unknown repository must fail");
        assert!(
            error.to_string().contains("someone/else"),
            "the error must name the repository that has no credential: {error}"
        );
    }

    #[test]
    fn one_repository_declared_twice_is_rejected() {
        let mut host = host_fixture();
        let duplicate = host.repositories[0].clone();
        host.repositories.push(duplicate);
        let error = host.validate().expect_err("a duplicate must fail");
        assert!(
            error.to_string().contains("twice"),
            "the error must say the repository is declared twice: {error}"
        );
    }

    #[test]
    fn a_repository_must_name_its_token_by_absolute_path() {
        let mut host = host_fixture();
        host.repositories[0].token_file = PathBuf::from("github.token");
        let error = host
            .validate()
            .expect_err("a relative token file must fail");
        assert!(
            error.to_string().contains("absolute"),
            "the error must say the path has to be absolute: {error}"
        );
    }

    #[test]
    fn subnets_are_bounded() {
        assert!(parse_subnet("172.16.240.0/24").is_ok());
        assert!(parse_subnet("172.16.240.0").is_err());
        assert!(parse_subnet("172.16.240.0/4").is_err());
        assert!(parse_subnet("not-an-address/24").is_err());
    }

    #[test]
    fn repositories_name_an_owner() {
        assert!(valid_repository("octocat/kithara"));
        assert!(!valid_repository("kithara"));
        assert!(!valid_repository("owner/kithara/extra"));
        assert!(!valid_repository("owner/../etc"));
    }
}
