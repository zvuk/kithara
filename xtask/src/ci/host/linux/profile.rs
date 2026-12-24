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
    use super::*;

    pub(crate) fn runner(name: &str, cpus: u32, labels: &[&str]) -> LinuxRunner {
        LinuxRunner {
            name: name.to_owned(),
            target: RunnerTarget::Github {
                repository: "example/kithara".to_owned(),
            },
            sccache_s3_env_file: PathBuf::from("/synthetic/runner.env"),
            cache_trust: CacheTrust::Review,
            cache_scope: "synthetic".to_owned(),
            build_slots_root: None,
            cpus,
            cpu_affinity: Vec::new(),
            memory: "1g".to_owned(),
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            devices: Vec::new(),
            groups: Vec::new(),
            flavor: RunnerFlavor::Plain,
        }
    }

    pub(crate) fn host(runners: Vec<LinuxRunner>) -> LinuxHost {
        LinuxHost {
            bounded_writeback: false,
            build_cache_size: "1GB".to_owned(),
            cache_root: PathBuf::from("/synthetic/cache"),
            compiler_cache_root: None,
            image_cache_env_file: PathBuf::from("/synthetic/images.env"),
            compiler_cache_size: "1G".to_owned(),
            cleanup_deadline_seconds: 1,
            network: "synthetic".to_owned(),
            subnet: "10.0.0.0/24".to_owned(),
            private_egress: Vec::new(),
            free_bytes_for_a_job: 1,
            job_room_wait_seconds: 1,
            repositories: vec![RepositoryCredential {
                name: "example/kithara".to_owned(),
                token_file: PathBuf::from("/synthetic/token"),
            }],
            runners,
            gitlab: None,
            windows: None,
        }
    }

    fn synthetic_host() -> LinuxHost {
        host(vec![runner("ordinary", 1, &["ordinary"])])
    }

    fn gitlab_runner(name: &str, token_file: &str) -> LinuxRunner {
        let mut runner = runner(name, 1, &["ordinary"]);
        runner.target = RunnerTarget::Gitlab {
            url: "https://gitlab.example".to_owned(),
            project: 1,
            token_file: PathBuf::from(token_file),
            ca_file: None,
        };
        runner
    }

    fn synthetic_gitlab_host() -> LinuxHost {
        let mut host = host(vec![gitlab_runner("gitlab-a", "/synthetic/gitlab-a.json")]);
        host.repositories.clear();
        host.gitlab = Some(GitlabManager {
            service: "synthetic.service".to_owned(),
            binary: PathBuf::from("/synthetic/gitlab-runner"),
            config_file: PathBuf::from("/synthetic/gitlab.toml"),
            helper_image: format!("synthetic/helper@sha256:{}", "a".repeat(64)),
        });
        host
    }

    /// Load the GitHub host profile that the remaining safety tests use.
    pub(crate) fn host_fixture() -> LinuxHost {
        LinuxHost::load(
            &crate::testing::workspace::root().join("xtask/tests/fixtures/ci-linux-host.toml"),
        )
        .expect("the fixture profile must load")
    }

    /// Load the GitLab-only host profile that the remaining safety tests use.
    pub(crate) fn gitlab_fixture() -> LinuxHost {
        LinuxHost::load(
            &crate::testing::workspace::root()
                .join("xtask/tests/fixtures/ci-linux-gitlab-host.toml"),
        )
        .expect("GitLab-only profile")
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
    fn gitlab_runners_cannot_share_a_credential_file() {
        let mut host = gitlab_fixture();
        for runner in &mut host.runners {
            let RunnerTarget::Gitlab { token_file, .. } = &mut runner.target else {
                panic!("GitLab fixture");
            };
            *token_file = PathBuf::from("/credentials/shared.json");
        }
        let error = host
            .validate()
            .expect_err("each GitLab runner must use a separate credential file");
        assert!(
            error
                .to_string()
                .contains("cannot share a runner credential file"),
            "{error:#}"
        );
    }

    #[test]
    fn a_cache_scope_cannot_bind_different_credentials_or_trust() {
        for trust_mismatch in [false, true] {
            let mut host = host_fixture();
            if trust_mismatch {
                host.runners[1].sccache_s3_env_file = host.runners[0].sccache_s3_env_file.clone();
                host.runners[0].cache_trust = CacheTrust::Review;
                host.runners[1].cache_trust = CacheTrust::Quarantine;
            } else {
                host.runners[1].sccache_s3_env_file = "/etc/kithara-ci/cache/network.env".into();
            }
            let error = host
                .validate()
                .expect_err("a scope must have one trust level and credential file");
            assert!(
                error
                    .to_string()
                    .contains("binds different credentials or trust"),
                "trust mismatch {trust_mismatch}: {error:#}"
            );
        }
    }

    #[test]
    fn a_cache_scope_cannot_escape_the_host_cache_root() {
        let mut host = host_fixture();
        "../network".clone_into(&mut host.runners[0].cache_scope);
        assert!(host.validate().is_err());
    }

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
    fn a_cleanup_deadline_of_zero_is_refused() {
        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the deadline mutation");
        host.cleanup_deadline_seconds = 0;

        let error = host
            .validate()
            .expect_err("a zero cleanup deadline must fail");
        assert!(
            error.to_string().contains("cleanup_deadline_seconds"),
            "{error:#}"
        );
    }

    #[test]
    fn a_compiler_cache_size_is_whole_gigabytes() {
        synthetic_host()
            .validate()
            .expect("synthetic host must pass before the cache-size mutation");
        for size in ["0G", "50GB", "", "1.5G"] {
            let mut host = synthetic_host();
            host.compiler_cache_size = size.to_owned();

            assert!(host.validate().is_err(), "{size:?}");
        }
    }

    #[test]
    fn a_linux_host_rejects_an_empty_or_invalid_build_cache_size() {
        synthetic_host()
            .validate()
            .expect("synthetic host must pass before the build-cache mutation");
        for size in ["", "25GiB", "0GB", "twenty-five"] {
            let mut host = synthetic_host();
            host.build_cache_size = size.to_owned();

            assert!(host.validate().is_err(), "{size:?}");
        }
    }

    #[test]
    fn a_job_room_of_zero_is_refused() {
        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the free-space mutation");
        host.free_bytes_for_a_job = 0;

        let error = host
            .validate()
            .expect_err("a job that needs no free space must fail");
        assert!(
            error.to_string().contains("free_bytes_for_a_job"),
            "{error:#}"
        );
    }

    #[test]
    fn one_repository_declared_twice_is_rejected() {
        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the duplicate repository");
        let duplicate = host.repositories[0].clone();
        host.repositories.push(duplicate);

        let error = host.validate().expect_err("a duplicate must fail");
        assert!(
            error.to_string().contains("twice"),
            "the error must say the repository is declared twice: {error}"
        );
    }

    #[test]
    fn cache_root_requires_an_absolute_path() {
        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the cache_root mutation");
        host.cache_root = "relative-cache".into();
        let error = host.validate().expect_err("relative cache_root");
        assert!(
            error
                .to_string()
                .contains("cache_root must be an absolute path"),
            "{error:#}"
        );

        host.cache_root = "/synthetic/cache/../cache".into();
        let error = host.validate().expect_err("cache_root traversal");
        assert!(
            error
                .to_string()
                .contains("cache_root must not contain traversal"),
            "{error:#}"
        );
    }

    #[test]
    fn compiler_store_root_requires_an_absolute_path() {
        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the compiler store mutation");
        host.compiler_cache_root = Some("/synthetic/compiler".into());
        host.validate()
            .expect("an absolute compiler store beside the cache root is valid");

        host.compiler_cache_root = Some("relative-store".into());
        let error = host.validate().expect_err("relative compiler store");
        assert!(
            error
                .to_string()
                .contains("compiler_cache_root must be an absolute path"),
            "{error:#}"
        );

        host.compiler_cache_root = Some("/synthetic/compiler/../compiler".into());
        let error = host.validate().expect_err("compiler store traversal");
        assert!(
            error
                .to_string()
                .contains("compiler_cache_root must not contain traversal"),
            "{error:#}"
        );
    }

    #[test]
    fn runner_slot_root_is_optional_and_absolute() {
        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the slot-root mutation");
        assert!(host.runners[0].build_slots_root.is_none());

        host.runners[0].build_slots_root = Some("/synthetic/slots".into());
        host.validate().expect("absolute slot root");

        host.runners[0].build_slots_root = Some("relative-slots".into());
        let error = host.validate().expect_err("relative slot root");
        assert!(
            error
                .to_string()
                .contains("build_slots_root must be an absolute path"),
            "{error:#}"
        );

        host.runners[0].build_slots_root = Some("/synthetic/slots/../slots".into());
        let error = host.validate().expect_err("slot root traversal");
        assert!(
            error
                .to_string()
                .contains("build_slots_root must not contain traversal"),
            "{error:#}"
        );
    }

    #[test]
    fn gitlab_project_id_must_be_positive() {
        let mut host = synthetic_gitlab_host();
        host.validate()
            .expect("synthetic GitLab host must pass before the project mutation");
        let RunnerTarget::Gitlab { project, .. } = &mut host.runners[0].target else {
            panic!("GitLab runner");
        };
        *project = 0;

        let error = host
            .validate()
            .expect_err("a zero GitLab project must fail");
        assert!(error.to_string().contains("positive project"), "{error:#}");
    }

    #[test]
    fn subnets_are_bounded() {
        assert!(parse_subnet("10.0.0.0/24").is_ok());
        assert!(parse_subnet("10.0.0.0").is_err());
        assert!(parse_subnet("10.0.0.0/4").is_err());
        assert!(parse_subnet("10.0.0.0/31").is_err());
        assert!(parse_subnet("not-an-address/24").is_err());

        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the subnet mutation");
        for subnet in ["10.0.0.0", "10.0.0.0/4", "10.0.0.0/31", "not-an-address/24"] {
            host.subnet = subnet.to_owned();
            assert!(host.validate().is_err(), "{subnet}");
        }
    }

    #[test]
    fn repositories_name_an_owner() {
        assert!(valid_repository("example/kithara"));
        assert!(!valid_repository("kithara"));
        assert!(!valid_repository("owner/kithara/extra"));
        assert!(!valid_repository("owner/../etc"));

        let mut host = synthetic_host();
        host.validate()
            .expect("synthetic host must pass before the repository mutation");
        for name in ["kithara", "owner/kithara/extra", "owner/../etc"] {
            host.repositories[0].name = name.to_owned();
            host.runners[0].target = RunnerTarget::Github {
                repository: name.to_owned(),
            };
            let error = host.validate().expect_err("repository syntax");
            assert!(
                error.to_string().contains("must read owner/name"),
                "{name}: {error:#}"
            );
        }
    }
}
