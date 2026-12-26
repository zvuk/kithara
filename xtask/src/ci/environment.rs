use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path as FsPath, PathBuf},
};

use anyhow::{Context, Result, bail};
use kithara_devtools::Ctx;
use serde::{Deserialize, Serialize};

use super::{
    build_cache,
    build_dir::{LaneTarget, Target},
    cache::missing_defaults,
    config::CiConfig,
    kache::{KacheJob, LocalStore},
    run::CacheGroup,
};
use crate::{consts, job::is_gitlab};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CacheTrust {
    Quarantine,
    Review,
    Trusted,
}

impl CacheTrust {
    pub(super) const ALL: [Self; 3] = [Self::Quarantine, Self::Review, Self::Trusted];

    pub(super) fn from_environment() -> Result<Self> {
        Self::read(&process_var)
    }

    /// Reads `KITHARA_CACHE_TRUST`; defaults to `quarantine`.
    pub(super) fn read(var: &dyn Fn(&str) -> Option<OsString>) -> Result<Self> {
        let Some(value) = var("KITHARA_CACHE_TRUST") else {
            return Ok(Self::Quarantine);
        };
        match value.to_str() {
            Some("quarantine") => Ok(Self::Quarantine),
            Some("review") => Ok(Self::Review),
            Some("trusted") => Ok(Self::Trusted),
            _ => bail!(
                "unsupported KITHARA_CACHE_TRUST value: {}",
                value.to_string_lossy()
            ),
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Quarantine => "quarantine",
            Self::Review => "review",
            Self::Trusted => "trusted",
        }
    }
}

fn parse_decimal_id(name: &str, value: &str) -> Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("{name} must be a decimal integer");
    }
    value
        .parse()
        .with_context(|| format!("{name} must be a decimal integer"))
}

fn lease_owner(job_id: Option<&str>, pid: u32) -> Result<String> {
    if let Some(job_id) = job_id {
        Ok(format!("job-{}", parse_decimal_id("CI_JOB_ID", job_id)?))
    } else {
        Ok(format!("pid-{pid}"))
    }
}

pub(crate) fn job_owner() -> Result<String> {
    let job_id = if is_gitlab() {
        Some(env::var("CI_JOB_ID").context("CI_JOB_ID must identify the GitLab job")?)
    } else {
        None
    };
    lease_owner(job_id.as_deref(), std::process::id())
}

fn cache_lease(cache_root: &FsPath) -> Result<PathBuf> {
    Ok(cache_root.join(".kithara-ci-leases").join(job_owner()?))
}

fn kache_local_root(shared: &FsPath, var: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if let Some(root) = var(consts::KACHE_LOCAL_ROOT_ENV) {
        let root = PathBuf::from(root);
        anyhow::ensure!(root.is_absolute(), "compiler-cache root must be absolute");
        return Ok(root);
    }
    anyhow::ensure!(
        !ci_in(var),
        "CI executor must configure {} on its local filesystem",
        consts::KACHE_LOCAL_ROOT_ENV
    );
    Ok(shared.to_path_buf())
}

struct SccachePaths {
    directory: PathBuf,
    cache_size: String,
}

impl SccachePaths {
    fn for_job(cache_root: &FsPath, config: &CiConfig) -> Self {
        Self {
            directory: cache_root.join("sccache"),
            cache_size: config.host.sccache_size.clone(),
        }
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct CiEnvironment {
    #[field(get, vis = "pub(crate)")]
    shared_root: PathBuf,
    pub(crate) cache_root: PathBuf,
    pub(crate) swiftpm_cache: PathBuf,
    pub(crate) temp: PathBuf,
    leases: [PathBuf; 2],
    #[field(get, vis = "pub(crate)")]
    kache: KacheJob,
    /// Holds the build directory lease so reclaim jobs skip it.
    /// Bytes still count against the ceiling.
    #[field(get, vis = "pub(crate)")]
    target: Target,
    _pipeline_checkout: Option<kithara_devtools::lease::Lease>,
    vars: BTreeMap<OsString, OsString>,
}

impl CiEnvironment {
    pub(crate) fn prepare(
        ctx: &Ctx,
        config: &CiConfig,
        cache_group: CacheGroup,
        lane: LaneTarget<'_>,
    ) -> Result<Self> {
        config.validate()?;
        open_files::raise_limit()?;
        let project_root =
            env::var_os("CI_PROJECT_DIR").map_or_else(|| ctx.root.clone(), PathBuf::from);
        let home = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .context("HOME or USERPROFILE must be set")?;
        let shared_root = prepare_shared_root(config, cache_group, &home)?;

        let trust = CacheTrust::from_environment()?;
        let pipeline_checkout = super::host::mac::hold_pipeline_checkout(
            config,
            &super::process::Process::new(&project_root, BTreeMap::new()),
        )?;
        tracing::info!(trust = trust.as_str(), "resolved compiler-cache trust");
        let platform = format!("{}-{}", env::consts::OS, env::consts::ARCH);
        let cache_root = shared_root.join(trust.as_str()).join(&platform);
        // Lease the build directory before any reclaim runs.
        let target = Target::enter(&project_root, lane, &process_var)?;
        if is_ci() {
            let volume = match &target {
                Target::Alias { build, .. } => build.path(),
                Target::Named(_) => &project_root,
            };
            ensure_room_for_a_job(config, volume)?;
        }

        let sccache = SccachePaths::for_job(&cache_root, config);
        let gradle_home = cache_root.join("gradle");
        let fixture_cache = shared_root.join(trust.as_str()).join("fixtures");
        let leases = [cache_lease(&cache_root)?, cache_lease(&fixture_cache)?];
        let npm_cache = cache_root.join("npm");
        let swiftpm_cache = cache_root.join("swiftpm");
        let temp = scratch_root().join(trust.as_str());

        for directory in [
            &cache_root,
            &gradle_home,
            &fixture_cache,
            &npm_cache,
            &swiftpm_cache,
            &temp,
        ] {
            fs::create_dir_all(directory)
                .with_context(|| format!("creating CI directory {}", directory.display()))?;
        }
        fs::create_dir_all(&sccache.directory)
            .with_context(|| format!("creating CI directory {}", sccache.directory.display()))?;
        for lease in &leases {
            let lease_root = lease
                .parent()
                .context("CI cache lease must have a parent directory")?;
            fs::create_dir_all(lease_root)
                .with_context(|| format!("creating CI lease directory {}", lease_root.display()))?;
        }
        let mut vars = BTreeMap::new();
        set_path(&mut vars, &home, config)?;
        insert(&mut vars, "KITHARA_CACHE_TRUST", trust.as_str());
        insert(&mut vars, "CARGO_INCREMENTAL", "0");
        if let Some(dir) = target.cargo_dir() {
            insert(&mut vars, "CARGO_TARGET_DIR", dir);
        }
        if cfg!(target_os = "linux")
            && let Target::Alias { alias, build } = &target
        {
            super::native_build::configure(&mut vars, build.path(), alias, &process_var)?;
        }
        // Use Cargo's anonymous git client; Linux containers lack credentials
        // for system git.
        insert(
            &mut vars,
            "CARGO_NET_GIT_FETCH_WITH_CLI",
            if cfg!(target_os = "macos") {
                "true"
            } else {
                "false"
            },
        );
        // Use `lld` on Linux to match the GitHub fleet container.
        if cfg!(target_os = "linux") {
            for (name, value) in consts::LINUX_LINKER_ENV {
                insert(&mut vars, name, value);
            }
        }
        insert(&mut vars, "GRADLE_USER_HOME", gradle_home);
        // Keep beat models beside fixtures so fetched models do not trigger
        // Cargo rebuilds as newer than embedded inputs.
        insert(
            &mut vars,
            "KITHARA_BEAT_MODEL_CACHE",
            fixture_cache.join("beat-models"),
        );
        insert(&mut vars, "KITHARA_FIXTURE_CACHE", fixture_cache);
        insert(
            &mut vars,
            "KITHARA_NIGHTLY_TOOLCHAIN",
            &config.pins.nightly_toolchain,
        );
        insert(&mut vars, "npm_config_cache", npm_cache);
        insert(
            &mut vars,
            "RUSTUP_HOME",
            env::var_os("RUSTUP_HOME").unwrap_or_else(|| home.join(".rustup").into_os_string()),
        );
        insert_sccache_environment(
            &mut vars,
            &sccache,
            &project_root,
            ctx.config.tools.program("sccache"),
        );
        let kache_root = kache_local_root(&shared_root, &process_var)?;
        let kache_store = kache_root
            .join(trust.as_str())
            .join(&platform)
            .join("kache");
        let kache = KacheJob::prepare(
            &temp.join("kache").join(job_owner()?),
            Some(LocalStore {
                directory: &kache_store,
                max_size: &sccache.cache_size,
            }),
        )?;
        for (name, value) in kache.environment(&ctx.config.tools) {
            insert(&mut vars, name, value);
        }
        insert(&mut vars, "SWIFTPM_CACHE_PATH", &swiftpm_cache);
        insert(&mut vars, "TMPDIR", &temp);
        insert(
            &mut vars,
            "WASM_SLIM_TOOLCHAIN",
            &config.pins.nightly_toolchain,
        );
        if cfg!(windows) {
            insert(&mut vars, "TEMP", &temp);
            insert(&mut vars, "TMP", &temp);
        }

        if cfg!(target_os = "macos") {
            insert_android_environment(&mut vars, config);
        }

        for lease in &leases {
            fs::write(lease, format!("pid={}\n", std::process::id()))
                .with_context(|| format!("creating CI cache lease {}", lease.display()))?;
        }

        Ok(Self {
            shared_root,
            cache_root,
            swiftpm_cache,
            temp,
            leases,
            kache,
            target,
            _pipeline_checkout: pipeline_checkout,
            vars,
        })
    }

    /// Restores the target before its checkout claim starts.
    ///
    /// # Errors
    ///
    /// Fails if restoration or the source claim fails.
    pub(crate) fn claim_after<T>(
        &mut self,
        checkout: &FsPath,
        restore: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let checkout =
            env::var_os("CI_PROJECT_DIR").map_or_else(|| checkout.to_path_buf(), PathBuf::from);
        self.target.claim_after(&checkout, restore)
    }

    pub(super) fn report_target(&self, checkout: &FsPath) -> Result<PathBuf> {
        self.target.report_root(checkout, is_ci())
    }

    pub(crate) fn vars(&self) -> BTreeMap<OsString, OsString> {
        self.vars.clone()
    }
}

impl Drop for CiEnvironment {
    fn drop(&mut self) {
        for lease in &self.leases {
            let _ = fs::remove_file(lease);
        }
    }
}

/// Local directory outside the checkout with a short path for Unix sockets
/// (`SUN_LEN`). Avoids virtiofs shares, which cannot bind sockets.
pub(crate) fn scratch_root() -> PathBuf {
    PathBuf::from("/tmp/kithara-ci")
}

#[cfg(unix)]
mod open_files {
    use anyhow::{Context, Result};
    use nix::sys::resource::{Resource, getrlimit, setrlimit};

    use crate::consts;

    pub(super) fn raise_limit() -> Result<()> {
        let (soft, hard) =
            getrlimit(Resource::RLIMIT_NOFILE).context("reading the file descriptor limit")?;
        let target = hard.min(consts::OPEN_FILES);
        if soft >= target {
            return Ok(());
        }
        setrlimit(Resource::RLIMIT_NOFILE, target, hard)
            .context("raising the file descriptor limit")?;
        Ok(())
    }
}

#[cfg(not(unix))]
mod open_files {
    use anyhow::Result;

    /// Windows has no per-process handle limit to raise.
    pub(super) fn raise_limit() -> Result<()> {
        Ok(())
    }
}

fn shared_root(config: &CiConfig, cache_group: CacheGroup) -> PathBuf {
    if let Some(root) = env::var_os("KITHARA_CI_CACHE_ROOT") {
        return PathBuf::from(root);
    }
    match cache_group {
        CacheGroup::Macos => config.host.cache_root_macos.clone(),
        CacheGroup::Linux => config.host.cache_root_linux.clone(),
        CacheGroup::Windows => config.host.cache_root_windows.clone(),
        CacheGroup::Host => config.host.host_root.join("cache"),
    }
}

fn prepare_shared_root(
    config: &CiConfig,
    cache_group: CacheGroup,
    home: &FsPath,
) -> Result<PathBuf> {
    let configured = shared_root(config, cache_group);
    let root = if configured.is_dir() {
        configured
    } else if is_ci() {
        bail!("shared CI cache is not mounted at {}", configured.display());
    } else {
        home.join(".cache/kithara-ci")
    };
    fs::create_dir_all(&root)
        .with_context(|| format!("creating CI cache root {}", root.display()))?;
    Ok(root)
}

fn is_ci() -> bool {
    ci_in(&process_var)
}

pub(crate) fn ci_in(var: &dyn Fn(&str) -> Option<OsString>) -> bool {
    var("CI").is_some_and(|value| !value.is_empty())
}

pub(super) fn process_var(name: &str) -> Option<OsString> {
    env::var_os(name)
}

fn ensure_room_for_a_job(config: &CiConfig, volume: &FsPath) -> Result<()> {
    let workspaces = gitlab_workspaces(config.host.build_root());
    let cache = config.host.host_root.join("cache");
    let targets = build_cache::budget_roots(&workspaces, &cache)?;
    build_cache::enforce_budget(&targets, config.host.build_cache_budget_bytes()?)?;
    build_cache::admit(
        volume,
        &[&workspaces],
        &|| build_cache::budget_roots(&workspaces, &cache),
        config.host.free_bytes_for_a_job(),
        config.host.job_room_wait(),
    )
}

fn gitlab_workspaces(build_root: &FsPath) -> PathBuf {
    build_root.join("workspaces/gitlab")
}

fn set_path(
    vars: &mut BTreeMap<OsString, OsString>,
    home: &FsPath,
    config: &CiConfig,
) -> Result<()> {
    let mut paths = vec![home.join(".cargo/bin")];
    if cfg!(target_os = "macos") {
        paths.extend([
            config.host.host_root.join("toolchains/shared-bin"),
            config.host.android_home.join("cmdline-tools/latest/bin"),
            config.host.android_home.join("emulator"),
            config.host.android_home.join("platform-tools"),
            config.host.brew_root.join("bin"),
        ]);
    }
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    let joined = env::join_paths(paths).context("joining CI PATH")?;
    vars.insert(OsString::from("PATH"), joined);
    Ok(())
}

fn insert(
    vars: &mut BTreeMap<OsString, OsString>,
    name: impl AsRef<OsStr>,
    value: impl Into<OsString>,
) {
    vars.insert(name.as_ref().to_os_string(), value.into());
}

/// Fills missing sccache environment keys and sets `wrapper` as the cache
/// name so `cc-rs` uses it for build-script C compiles.
fn insert_sccache_environment(
    vars: &mut BTreeMap<OsString, OsString>,
    paths: &SccachePaths,
    project_root: &FsPath,
    wrapper: &str,
) {
    insert(vars, "RUSTC_WRAPPER", wrapper);
    insert(vars, "SCCACHE_BASEDIRS", project_root);
    insert(vars, "SCCACHE_CACHE_SIZE", &paths.cache_size);
    insert(vars, "SCCACHE_DIR", &paths.directory);
    insert(vars, "SCCACHE_IDLE_TIMEOUT", consts::SCCACHE_IDLE_TIMEOUT);
    for (name, value) in missing_defaults(|name| env::var(name).ok()) {
        insert(vars, name, value);
    }
}

fn insert_android_environment(vars: &mut BTreeMap<OsString, OsString>, config: &CiConfig) {
    let android_user_home = config.host.host_root.join("toolchains/android-user");
    insert(vars, "ANDROID_HOME", &config.host.android_home);
    insert(
        vars,
        "ANDROID_NDK_HOME",
        config
            .host
            .android_home
            .join("ndk")
            .join(&config.pins.android_ndk_version),
    );
    insert(vars, "ANDROID_USER_HOME", &android_user_home);
    insert(vars, "ANDROID_AVD_HOME", android_user_home.join("avd"));
    let java_home = config.host.java_home();
    if java_home.is_dir() {
        insert(vars, "JAVA_HOME", &java_home);
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    #[cfg(unix)]
    use kithara_devtools::common::project::ProjectConfig;

    use super::*;

    fn reclaim(root: &FsPath) -> usize {
        let roots =
            build_cache::budget_roots(&gitlab_workspaces(root), &root.join("cache")).unwrap();
        build_cache::reclaim_at_least(&roots, u64::MAX).unwrap();
        roots.len()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_jobs_can_resolve_provisioned_shared_tools() {
        let config = super::super::config::fixture();
        let mut vars = BTreeMap::new();

        set_path(&mut vars, FsPath::new("/ci-home"), &config).unwrap();

        let paths = env::split_paths(vars.get(OsStr::new("PATH")).unwrap()).collect::<Vec<_>>();
        assert!(
            paths.contains(&config.host.host_root.join("toolchains/shared-bin")),
            "CI PATH omits provisioned shared tools: {paths:?}"
        );
    }

    #[test]
    fn the_windows_cache_group_uses_the_compiler_cache() {
        let config = super::super::config::fixture();

        let root = FsPath::new("C:/cache/review/windows-x86_64");
        let paths = SccachePaths::for_job(root, &config);
        assert_eq!(paths.directory, root.join("sccache"));
        assert_eq!(paths.cache_size, config.host.sccache_size);
    }

    #[test]
    fn windows_targets_use_the_compiler_cache_for_every_lane() {
        let config = super::super::config::fixture();
        let root = FsPath::new("/cache");

        let paths = SccachePaths::for_job(root, &config);
        assert_eq!(paths.directory, root.join("sccache"));
    }

    #[test]
    fn lease_names_use_the_job_or_local_process() {
        assert_eq!(lease_owner(Some("29"), 41).unwrap(), "job-29");
        assert_eq!(lease_owner(None, 41).unwrap(), "pid-41");
        assert!(lease_owner(Some("../29"), 41).is_err());
    }

    #[test]
    fn a_job_compiles_through_one_cache_at_the_profiles_budget() {
        let config = super::super::config::fixture();
        let root = FsPath::new("/cache/review/macos-aarch64");

        let paths = SccachePaths::for_job(root, &config);

        assert_eq!(paths.directory, root.join("sccache"));
        assert_eq!(paths.cache_size, config.host.sccache_size);
    }

    #[cfg(unix)]
    fn compiles_through_kache(
        vars: &BTreeMap<OsString, OsString>,
        ctx: &Ctx,
        config: &CiConfig,
        cache_root: &std::path::Path,
    ) -> PathBuf {
        assert_eq!(
            vars.get(OsStr::new("RUSTC_WRAPPER"))
                .map(OsString::as_os_str),
            Some(OsStr::new(ctx.config.tools.program("kache")))
        );
        assert_eq!(
            vars.get(OsStr::new("KACHE_FALLBACK"))
                .map(OsString::as_os_str),
            Some(OsStr::new(ctx.config.tools.program("sccache")))
        );
        let kache_config = PathBuf::from(
            vars.get(OsStr::new("KACHE_CONFIG"))
                .expect("a job tells kache where its configuration is"),
        );
        let kache: toml::Table =
            toml::from_str(&fs::read_to_string(&kache_config).unwrap()).unwrap();
        assert_eq!(
            kache["cache"]["local_store"].as_str().map(PathBuf::from),
            Some(cache_root.join("kache")),
            "what a job compiled stays for the next job of its trust"
        );
        assert_eq!(
            kache["cache"]["local_max_size"].as_str(),
            Some(config.host.sccache_size.as_str())
        );
        assert!(
            kache["cache"].get("remote").is_none(),
            "the remote is the runner's, named in kache's host layer"
        );
        assert!(
            kache_config.starts_with(scratch_root()),
            "kache's socket is bound on local storage"
        );
        kache_config
    }

    #[cfg(unix)]
    fn assert_prepared_gitlab_lane_cache_paths(trust: &str) {
        let root = PathBuf::from(env::var_os(consts::CACHE_ROOT).unwrap());
        let project = PathBuf::from(env::var_os("CI_PROJECT_DIR").unwrap());
        let alias =
            PathBuf::from(env::var_os("CARGO_TARGET_DIR").unwrap()).join(consts::BUILD_ALIAS);
        let ctx = Ctx::new(project.clone(), ProjectConfig::default());
        let mut config = super::super::config::fixture();
        // Require one byte less than quota on the test volume.
        config.host.reject_bytes = config.host.quota_bytes - 1;

        let environment = CiEnvironment::prepare(
            &ctx,
            &config,
            CacheGroup::Macos,
            LaneTarget {
                name: "apple-lint",
                window: consts::DAY,
            },
        )
        .unwrap();
        let vars = environment.vars();
        assert_eq!(
            vars.get(OsStr::new("KITHARA_NIGHTLY_TOOLCHAIN"))
                .map(OsString::as_os_str),
            Some(OsStr::new(&config.pins.nightly_toolchain))
        );
        let build = fs::read_link(&alias).unwrap();

        assert_eq!(
            vars.get(OsStr::new("KITHARA_CACHE_TRUST"))
                .map(OsString::as_os_str),
            Some(OsStr::new(trust))
        );
        assert_eq!(
            vars.get(OsStr::new("CARGO_TARGET_DIR")),
            Some(alias.as_os_str().to_owned()).as_ref(),
            "Cargo is told the alias, the one path every lane's compilations share"
        );
        assert_eq!(build.parent(), alias.parent());
        assert_eq!(
            fs::canonicalize(project.join("target")).unwrap(),
            fs::canonicalize(&build).unwrap(),
            "artifact paths name the checkout's target"
        );
        assert!(
            xtask::lease::PROTOCOL.evict(&build).unwrap().is_none(),
            "the job holds the directory it builds in"
        );
        for name in [
            "CARGO_HOME",
            "SCCACHE_SERVER_UDS",
            "CARGO_UNSTABLE_MTIME_ON_USE",
        ] {
            assert!(
                !vars.contains_key(OsStr::new(name)),
                "{name} is the executor's to name, or nobody's"
            );
        }
        let platform = format!("{}-{}", env::consts::OS, env::consts::ARCH);
        let cache_root = root.join(trust).join(platform);
        let kache_config = compiles_through_kache(&vars, &ctx, &config, &cache_root);
        assert_eq!(
            vars.get(OsStr::new("SCCACHE_DIR")).map(OsString::as_os_str),
            Some(cache_root.join("sccache").as_os_str())
        );
        assert_eq!(
            vars.get(OsStr::new("SCCACHE_CACHE_SIZE"))
                .map(OsString::as_os_str),
            Some(OsStr::new(&config.host.sccache_size))
        );
        assert_eq!(
            vars.get(OsStr::new("SCCACHE_IDLE_TIMEOUT"))
                .map(OsString::as_os_str),
            Some(OsStr::new(consts::SCCACHE_IDLE_TIMEOUT))
        );
        // Missing prefix in host config still receives the default prefix.
        assert_eq!(
            vars.get(OsStr::new("SCCACHE_S3_KEY_PREFIX"))
                .map(OsString::as_os_str),
            Some(OsStr::new("sccache"))
        );
        assert!(!vars.contains_key(OsStr::new("SCCACHE_REGION")));
        assert_eq!(
            vars.get(OsStr::new("KITHARA_FIXTURE_CACHE"))
                .map(OsString::as_os_str),
            Some(root.join(trust).join("fixtures").as_os_str())
        );
        let models = vars
            .get(OsStr::new("KITHARA_BEAT_MODEL_CACHE"))
            .expect("a job is told where the beat models live");
        assert!(
            PathBuf::from(models).starts_with(root.join(trust)),
            "{models:?} is not in the shared cache of the job's trust"
        );
        let lease = cache_root.join(".kithara-ci-leases/job-29");
        assert!(lease.is_file());
        let fixture_lease = root.join(trust).join("fixtures/.kithara-ci-leases/job-29");
        assert!(
            fixture_lease.is_file(),
            "fixture readers must outlive host cleanup"
        );
        drop(environment);
        assert!(
            !kache_config.exists(),
            "a finished job's daemon directory is gone"
        );
        assert!(!lease.exists());
        assert!(!fixture_lease.exists());
        assert!(
            xtask::lease::PROTOCOL.evict(&build).unwrap().is_some(),
            "a finished job leaves its build to the budget"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_gitlab_lane_builds_beside_its_checkout_behind_the_alias() {
        const EXPECTED_TRUST: &str = "KITHARA_PREPARED_EXPECTED_TRUST";
        if env::var_os(consts::LANE_PREPARED).is_some() {
            let trust = env::var(EXPECTED_TRUST).unwrap();
            assert_prepared_gitlab_lane_cache_paths(&trust);
            return;
        }

        for trust in [Some("review"), None] {
            let directory = tempfile::tempdir().unwrap();
            let project = directory
                .path()
                .join("workspaces/gitlab/runner/0/disrupt/kithara");
            fs::create_dir_all(&project).unwrap();
            let init = Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&project)
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE")
                .status()
                .unwrap();
            assert!(init.success());
            let root = project.with_file_name(".kithara.target");
            let mut command = Command::new(env::current_exe().unwrap());
            command
                .arg("a_gitlab_lane_builds_beside_its_checkout_behind_the_alias")
                .arg("--nocapture")
                .env(consts::LANE_PREPARED, "1")
                .env(consts::CACHE_ROOT, directory.path())
                .env("KITHARA_CI_CACHE_ROOT", directory.path())
                .env(consts::KACHE_LOCAL_ROOT_ENV, directory.path())
                .env(EXPECTED_TRUST, trust.unwrap_or("quarantine"))
                .env("SCCACHE_BUCKET", "kithara-review")
                .env("SCCACHE_ENDPOINT", "http://kithara-ci-cache:9000")
                .env("SCCACHE_REGION", "us-east-1")
                .env_remove("SCCACHE_S3_KEY_PREFIX")
                .env("CI", "true")
                .env("GITLAB_CI", "true")
                .env("CI_PROJECT_DIR", &project)
                .env("CARGO_TARGET_DIR", &root)
                .env("CI_RUNNER_ID", "999")
                .env("CI_CONCURRENT_ID", "1")
                .env("CI_JOB_ID", "29")
                .env("CI_JOB_URL", "https://gitlab.example/-/jobs/29")
                .env("HOME", directory.path().join("home"))
                .env_remove("CARGO_HOME")
                // GitLab executors omit BUILD_SLOTS_DIR; local Linux runners set it.
                .env_remove(consts::BUILD_SLOTS_ENV)
                .env_remove("SCCACHE_SERVER_UDS")
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE");
            if let Some(trust) = trust {
                command.env("KITHARA_CACHE_TRUST", trust);
            } else {
                command.env_remove("KITHARA_CACHE_TRUST");
            }
            let output = command.output().unwrap();

            assert!(
                output.status.success(),
                "child failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_prepare_never_publishes_a_cache_lease() {
        if env::var_os(consts::FAILED_PREPARE).is_some() {
            let root = PathBuf::from(env::var_os(consts::CACHE_ROOT).unwrap());
            let project = root.join("project");
            fs::create_dir_all(&project).unwrap();
            let ctx = Ctx::new(project, ProjectConfig::default());
            let config = super::super::config::fixture();

            let lane = LaneTarget {
                name: "lint",
                window: consts::DAY,
            };
            let Err(error) = CiEnvironment::prepare(&ctx, &config, CacheGroup::Macos, lane) else {
                panic!("prepare unexpectedly succeeded");
            };
            assert!(error.to_string().contains("joining CI PATH"));
            let cache_root =
                root.join("review")
                    .join(format!("{}-{}", env::consts::OS, env::consts::ARCH));
            assert!(!cache_root.join(".kithara-ci-leases/job-30").exists());
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .arg("failed_prepare_never_publishes_a_cache_lease")
            .arg("--nocapture")
            .env(consts::FAILED_PREPARE, "1")
            .env(consts::CACHE_ROOT, directory.path())
            .env("KITHARA_CI_CACHE_ROOT", directory.path())
            .env("KITHARA_CACHE_TRUST", "review")
            .env("GITLAB_CI", "true")
            .env("CI_CONCURRENT_ID", "0")
            .env("CI_JOB_ID", "30")
            .env("HOME", directory.path().join("invalid:home"))
            .env_remove("CI")
            .env_remove("CI_PROJECT_DIR")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn cache_trust_is_strict() {
        assert_eq!(CacheTrust::Review.as_str(), "review");
        assert_eq!(CacheTrust::Quarantine.as_str(), "quarantine");
        assert_eq!(CacheTrust::Trusted.as_str(), "trusted");
    }

    #[test]
    fn cache_trust_defaults_to_quarantine_and_refuses_unknown_values() {
        let named = |value: &'static str| {
            move |name: &str| -> Option<OsString> {
                (name == "KITHARA_CACHE_TRUST").then(|| OsString::from(value))
            }
        };

        assert_eq!(
            CacheTrust::read(&|_: &str| -> Option<OsString> { None }).unwrap(),
            CacheTrust::Quarantine
        );
        assert_eq!(
            CacheTrust::read(&named("review")).unwrap(),
            CacheTrust::Review
        );
        assert_eq!(
            CacheTrust::read(&named("quarantine")).unwrap(),
            CacheTrust::Quarantine
        );
        assert_eq!(
            CacheTrust::read(&named("trusted")).unwrap(),
            CacheTrust::Trusted
        );
        let error = CacheTrust::read(&named("public")).unwrap_err();
        assert!(
            error.to_string().contains("public"),
            "the error must name the value: {error}"
        );
    }

    #[cfg(unix)]
    fn build_beside_a_checkout(root: &FsPath, id: &str) -> PathBuf {
        let checkout = root.join("workspaces/gitlab/runner-a/0/disrupt/kithara");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("Cargo.toml"), "[package]\n").unwrap();
        let build_root = checkout.with_file_name(".kithara.target");
        let unit = build_root.join(id).join("debug");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("artifact"), vec![0_u8; 400_000]).unwrap();
        std::os::unix::fs::symlink(id, build_root.join(consts::BUILD_ALIAS)).unwrap();
        build_root.join(id)
    }

    #[cfg(unix)]
    #[test]
    fn the_gate_reclaims_caches_before_deciding_there_is_no_room() {
        let root = tempfile::tempdir().unwrap();
        let build = build_beside_a_checkout(root.path(), "lint");

        reclaim(root.path());

        assert!(
            !build.join("debug/artifact").exists(),
            "an evictable build cache must be reclaimed, not left for the timer"
        );
    }

    #[test]
    fn the_gate_reclaims_the_slots_the_previous_layout_keeps() {
        let root = tempfile::tempdir().unwrap();
        let build = root
            .path()
            .join("cache")
            .join(consts::PREVIOUS_TARGET_SLOTS)
            .join("macos-aarch64-lane-lint-0/cargo/debug");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("artifact"), [0_u8; 8]).unwrap();

        reclaim(root.path());

        assert!(!build.exists(), "an idle slot of main's must be reclaimed");
    }

    /// Cargo drops `.cargo-lock` before tests run, so the lease prevents
    /// reclaim jobs from deleting live test binaries.
    #[cfg(unix)]
    #[test]
    fn a_leased_build_directory_is_left_alone_by_a_sibling_job() {
        let root = tempfile::tempdir().unwrap();
        let build = build_beside_a_checkout(root.path(), "lint");

        let held = xtask::lease::PROTOCOL
            .hold(&build)
            .expect("the running job claims its build");

        reclaim(root.path());

        assert!(
            build.join("debug/artifact").exists(),
            "a cache a job is building into must survive another job's reclaim"
        );
        drop(held);

        reclaim(root.path());

        assert!(
            !build.join("debug/artifact").exists(),
            "once the job is gone its cache is evictable again"
        );
    }

    #[test]
    fn a_refused_job_names_the_volume_it_builds_on() {
        let volume = tempfile::tempdir().unwrap();
        let builds = tempfile::tempdir().unwrap();
        let mut config = super::super::config::fixture();
        config.host.quota_bytes = u64::MAX;
        config.host.reject_bytes = 0;
        config.host.job_room_wait_seconds = 0;
        config.host.build_root = Some(builds.path().to_path_buf());

        let error = ensure_room_for_a_job(&config, volume.path())
            .expect_err("no volume has u64::MAX bytes free");

        assert!(
            error
                .to_string()
                .contains(&volume.path().display().to_string()),
            "the refusal must name the volume the job builds on: {error}"
        );
    }

    #[test]
    fn a_workspace_root_that_does_not_exist_has_nothing_to_reclaim() {
        let root = tempfile::tempdir().unwrap();

        let reclaimed_from = reclaim(root.path());

        assert_eq!(reclaimed_from, 0);
    }
}
