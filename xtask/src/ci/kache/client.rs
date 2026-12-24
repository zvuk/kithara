use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use kithara_devtools::common::tools::ToolsConfig;
use serde_json::Value;
use tracing::{info, warn};
use xtask::ci::bootstrap;

use crate::{
    child,
    ci::{
        capacity::{self, Accounting, StoreAccounting},
        config::CiConfig,
        environment::CacheTrust,
        process::Process,
    },
    consts,
};

/// A foreground maintenance daemon belongs to this process group, never a job's runtime.
struct MaintenanceDaemon {
    child: Option<Child>,
}

impl MaintenanceDaemon {
    fn finish(&mut self) -> Result<()> {
        if let Some(child) = self.child.as_mut()
            && child.try_wait()?.is_none()
        {
            child::terminate(child, Duration::from_secs(2))?;
        }
        drop(self.child.take());
        Ok(())
    }

    fn start(
        process: &Process,
        command: &mut Command,
        runtime: &Path,
        deadline: Instant,
    ) -> Result<Self> {
        child::isolate(command);
        let mut daemon = Self {
            child: process.spawn(command, "start owned maintenance kache daemon")?,
        };
        if let Some(child) = &mut daemon.child {
            while !runtime.join("daemon.sock").exists() {
                ensure!(
                    child.try_wait()?.is_none(),
                    "maintenance daemon exited before readiness"
                );
                ensure!(
                    Instant::now() < deadline,
                    "maintenance daemon readiness exceeded its deadline"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(daemon)
    }
}

impl Drop for MaintenanceDaemon {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            warn!(%error, "owned maintenance daemon could not be reaped");
        }
    }
}

/// The kache one CI job compiles through.
///
/// The job writes its config, socket, and events in a private directory. kache
/// reads the remote from the runner host layer for that scope. Job keys
/// override that layer only where specified. Job files disable daemon index
/// maintenance, auto GC and target cleanup.
pub(crate) struct KacheJob {
    directory: tempfile::TempDir,
}

/// Where a job keeps what it compiled, and how much of it.
pub(crate) struct LocalStore<'a> {
    pub(crate) directory: &'a Path,
    pub(crate) max_size: &'a str,
}

impl KacheJob {
    pub(crate) fn prepare(directory: &Path, store: Option<LocalStore<'_>>) -> Result<Self> {
        fs::create_dir_all(directory)
            .with_context(|| format!("creating cache session parent {}", directory.display()))?;
        let job = Self {
            directory: tempfile::Builder::new()
                .prefix("daemon-")
                .tempdir_in(directory)
                .context("create an owned compiler-cache session")?,
        };
        let runtime = job.directory.path().join("runtime");
        fs::create_dir_all(&runtime)
            .with_context(|| format!("creating kache's directory {}", runtime.display()))?;
        let mut cache = toml::Table::new();
        cache.insert("explain_miss".into(), true.into());
        cache.insert("prefetch_enabled".into(), false.into());
        disable_shared_store_maintenance(&mut cache);
        cache.insert("runtime_dir".into(), path_value(&runtime)?);
        cache.insert(
            "daemon_idle_timeout_secs".into(),
            consts::KACHE_DAEMON_IDLE_SECS.into(),
        );
        if let Some(store) = store {
            cache.insert("local_store".into(), path_value(store.directory)?);
            cache.insert("local_max_size".into(), store.max_size.into());
        }
        let mut config = toml::Table::new();
        config.insert("cache".into(), cache.into());
        fs::write(job.config(), toml::to_string(&config)?)
            .with_context(|| format!("writing {}", job.config().display()))?;
        Ok(job)
    }

    /// Configures kache as the wrapper and sccache behind it. cc-rs wraps
    /// build-script C compiles automatically. `CMake` uses kache as a compiler
    /// launcher so the recorded compiler stays unchanged across jobs.
    ///
    /// Compiles see no CI system. Otherwise kache blocks writes outside
    /// protected pushes, including fork branches. Scope credentials control
    /// where a job can write.
    pub(crate) fn environment(&self, tools: &ToolsConfig) -> [(&'static str, OsString); 8] {
        [
            ("CMAKE_CXX_COMPILER_LAUNCHER", tools.program("kache").into()),
            ("CMAKE_C_COMPILER_LAUNCHER", tools.program("kache").into()),
            ("GITHUB_ACTIONS", OsString::new()),
            ("GITLAB_CI", OsString::new()),
            ("KACHE_CONFIG", self.config().into_os_string()),
            (
                "KACHE_RUNTIME_DIR",
                self.directory.path().join("runtime").into_os_string(),
            ),
            ("KACHE_FALLBACK", tools.program("sccache").into()),
            ("RUSTC_WRAPPER", tools.program("kache").into()),
        ]
    }

    /// Stops the job's daemon, which first stores what it still holds
    /// queued: kache uploads after the compile that produced an entry has
    /// returned. A stop that fails costs the next job those entries, not
    /// this one its outcome.
    pub(crate) fn stop(&self, process: &Process, tools: &ToolsConfig) {
        let mut command = process.command(tools.program("kache"));
        command
            .args(["daemon", "stop"])
            .env("KACHE_CONFIG", self.config());
        if let Err(error) = process.run_command(&mut command, "stop the job's kache daemon") {
            warn!(
                error = format!("{error:#}"),
                "kache stopped before it stored everything this lane compiled"
            );
        }
    }

    pub(crate) fn verify_remote(&self, process: &Process, tools: &ToolsConfig) -> Result<()> {
        let mut command = process.command(tools.program("kache"));
        let runtime = self.directory.path().join("runtime");
        command
            .env("KACHE_CONFIG", self.config())
            .env("KACHE_RUNTIME_DIR", &runtime);
        if process.is_recording() {
            command.args(["daemon", "start"]);
            return process.run_command(&mut command, "start compiler-cache statistics");
        }
        let started = Instant::now();
        let stats = bootstrap::statistics(&mut command, &runtime);
        process.time(
            "verify the compiler cache remote",
            started.elapsed(),
            stats.is_ok(),
        );
        require_remote(&stats?)
    }

    fn config(&self) -> PathBuf {
        self.directory.path().join("config.toml")
    }
}

pub(crate) fn statistics(process: &Process, tools: &ToolsConfig) -> Result<String> {
    let runtime = process
        .environment_path("KACHE_RUNTIME_DIR")
        .context("compiler-cache statistics require the job runtime")?;
    let mut command = process.command(tools.program("kache"));
    let started = Instant::now();
    let result = bootstrap::statistics(&mut command, &runtime).map_err(Into::into);
    process.time("kache statistics", started.elapsed(), result.is_ok());
    result
}

pub(crate) fn require_remote(stats: &str) -> Result<()> {
    bootstrap::require_remote(stats).map_err(Into::into)
}

/// Collect every local compiler store of the host, and account for what each
/// one holds beside the target it is configured with.
/// Guest locks do not exclude host writers on the shared volume.
pub(crate) fn reclaim_local_stores(
    config: &CiConfig,
    process: &Process,
) -> Result<Vec<StoreAccounting>> {
    let cache = config.host.host_root.join("cache");
    if !cache.is_dir() {
        return Ok(Vec::new());
    }
    let cache = cache.canonicalize().context("resolving host cache root")?;
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let mut accounted = Vec::new();
    let deadline = Instant::now() + config.host.cleanup_deadline();
    for scope in CacheTrust::ALL
        .into_iter()
        .map(CacheTrust::as_str)
        .chain(["bootstrap"])
    {
        let scope = cache.join(scope);
        if !scope.is_dir() {
            continue;
        }
        ensure!(
            !scope.is_symlink(),
            "cache scope is a symlink: {}",
            scope.display()
        );
        let native = scope.join(&platform);
        ensure!(
            !native.is_symlink(),
            "cache platform is a symlink: {}",
            native.display()
        );
        let store = native.join(consts::KACHE_DIR);
        if !store.join("index.db").is_file() {
            continue;
        }
        ensure!(
            !store.is_symlink()
                && !store.join("index.db").is_symlink()
                && store.canonicalize()?.starts_with(&cache),
            "compiler store is outside its owned cache path: {}",
            store.display()
        );
        let name = scope
            .file_name()
            .unwrap_or(scope.as_os_str())
            .to_string_lossy()
            .into_owned();
        accounted.push(StoreAccounting {
            scope: name,
            accounting: match reclaim_store(process, &store, &config.host.sccache_size,
                deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(60))) {
                Ok(accounting) => accounting,
                Err(error) => {
                    warn!(path = %store.display(), %error, "compiler store was not collected; continuing with other scopes");
                    Accounting::default()
                }
            },
        });
    }
    Ok(accounted)
}

fn reclaim_store(
    process: &Process,
    store: &Path,
    max_size: &str,
    budget: Duration,
) -> Result<Accounting> {
    ensure!(
        !budget.is_zero(),
        "compiler-cache maintenance deadline exhausted"
    );
    let deadline = Instant::now() + budget;
    #[cfg(unix)]
    let directory = tempfile::Builder::new()
        .prefix("kithara-gc-")
        .tempdir_in("/tmp")?;
    #[cfg(not(unix))]
    let directory = tempfile::tempdir()?;
    let job = KacheJob::prepare(
        &directory.path().join("kache"),
        Some(LocalStore {
            directory: store,
            max_size,
        }),
    )?;
    let runtime = job.directory.path().join("runtime");
    let command = |args: &[&str]| {
        let mut command = process.command("kache");
        command
            .env_clear()
            .envs(process.environment_var("PATH").map(|path| ("PATH", path)))
            .env("HOME", directory.path())
            .env("KACHE_CONFIG", job.config())
            .env("KACHE_RUNTIME_DIR", &runtime)
            .env("KACHE_AUTO_GC", "0")
            .env("KACHE_INDEX_AUTO_COMPACT", "0")
            .env("KACHE_LOCAL_ONLY", "1")
            .args(args);
        command
    };
    let mut daemon = MaintenanceDaemon::start(
        process,
        command(&["daemon", "run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        &runtime,
        deadline.min(Instant::now() + Duration::from_secs(5)),
    )?;
    let result = process.capture_bounded_command(
        &mut command(&["gc", "--json"]),
        "collect the local compiler store",
        deadline.saturating_duration_since(Instant::now()),
        65_536,
    );
    let stopped = process.capture_bounded_command(
        &mut command(&["daemon", "stop"]),
        "stop the maintenance kache daemon",
        deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5)),
        65_536,
    );
    finish_collection(&mut daemon, store, result, stopped)
}

fn finish_collection(
    daemon: &mut MaintenanceDaemon,
    store: &Path,
    result: Result<String>,
    stopped: Result<String>,
) -> Result<Accounting> {
    if let Err(error) = stopped {
        warn!(%error, "maintenance stop request failed; terminating its owned foreground group");
    }
    daemon.finish()?;
    let report =
        result.with_context(|| format!("collecting compiler store {}", store.display()))?;
    let report: Value =
        serde_json::from_str(&report).context("decode compiler-cache collection report")?;
    ensure!(
        report["success"] == true,
        "compiler-cache collection did not succeed"
    );
    ensure!(
        report["skipped"] == false,
        "compiler-cache GC is busy or skipped; no collection was completed"
    );
    info!(path = %store.display(), "requested local compiler store collection completed");
    Ok(capacity::store_accounting(&report))
}

/// The kache host layer set by `KACHE_HOST_CONFIG`. It names the fallback store
/// and the remote matching the credentials in `environment`.
///
/// The remote must live in a file. kache strips env-only remotes from spawned
/// daemons that outlive the compile, stopping uploads. Job config overrides
/// keys selectively, keeping custom stores on this remote. Credentials stay in
/// the inherited environment.
///
/// Disable daemon index maintenance, auto GC and target cleanup.
/// Host cleanup owns size budgets and respects build leases.
pub(crate) fn host_config(
    environment: &BTreeMap<String, String>,
    store: &Path,
    max_size: &str,
) -> Result<String> {
    let value = |name: &str| {
        environment
            .get(name)
            .with_context(|| format!("the cache environment has no {name}"))
            .map(String::as_str)
    };
    let mut remote = toml::Table::new();
    remote.insert("type".into(), "s3".into());
    remote.insert("bucket".into(), value("SCCACHE_BUCKET")?.into());
    remote.insert("endpoint".into(), value("SCCACHE_ENDPOINT")?.into());
    remote.insert("region".into(), value("SCCACHE_REGION")?.into());
    remote.insert("prefix".into(), consts::KACHE_PREFIX.into());
    let mut cache = toml::Table::new();
    cache.insert("local_store".into(), path_value(store)?);
    cache.insert("local_max_size".into(), max_size.into());
    cache.insert("prefetch_enabled".into(), false.into());
    disable_shared_store_maintenance(&mut cache);
    cache.insert("remote".into(), remote.into());
    let mut config = toml::Table::new();
    config.insert("cache".into(), cache.into());
    Ok(toml::to_string(&config)?)
}

fn path_value(path: &Path) -> Result<toml::Value> {
    Ok(path
        .to_str()
        .with_context(|| format!("{} is not UTF-8", path.display()))?
        .into())
}

fn disable_shared_store_maintenance(cache: &mut toml::Table) {
    cache.insert("index_auto_compact".into(), false.into());
    cache.insert("auto_gc".into(), false.into());
    cache.insert("auto_clean_orphaned_targets".into(), false.into());
    cache.insert("auto_clean_unused_units_days".into(), 0.into());
    cache.insert("auto_clean_outdated_units".into(), false.into());
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn ci_requires_a_connected_writable_s3_cache() {
        let ready = serde_json::json!({"remote":"s3://scope/kache", "daemon_connected":true, "daemon_remote_readonly":false});
        assert!(require_remote(&ready.to_string()).is_ok());
        for (field, value) in [
            ("remote", Value::Null),
            ("remote", serde_json::json!("filesystem://local")),
            ("daemon_connected", serde_json::json!(false)),
            ("daemon_remote_readonly", serde_json::json!(true)),
            ("daemon_remote_readonly", Value::Null),
        ] {
            let mut invalid = ready.clone();
            invalid[field] = value;
            assert!(require_remote(&invalid.to_string()).is_err(), "{field}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn collection_refuses_a_store_aliased_outside_the_cache() {
        let directory = tempfile::tempdir().unwrap();
        let external = directory.path().join("external");
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("index.db"), "keep").unwrap();
        let platform = directory.path().join("cache/trusted").join(format!(
            "{}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        fs::create_dir_all(&platform).unwrap();
        std::os::unix::fs::symlink(&external, platform.join("kache")).unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.host_root = directory.path().to_path_buf();
        let process =
            Process::recording(directory.path(), crate::ci::process::Recording::default());

        assert!(reclaim_local_stores(&config, &process).is_err());
        assert!(process.recorded().unwrap().steps().is_empty());
        assert_eq!(
            fs::read_to_string(external.join("index.db")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn collection_refuses_an_aliased_platform_even_inside_the_cache() {
        let directory = tempfile::tempdir().unwrap();
        let scope = directory.path().join("cache/trusted");
        let foreign = scope.join("foreign/kache");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("index.db"), "keep").unwrap();
        std::os::unix::fs::symlink(
            scope.join("foreign"),
            scope.join(format!(
                "{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            )),
        )
        .unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.host_root = directory.path().to_path_buf();
        let process =
            Process::recording(directory.path(), crate::ci::process::Recording::default());

        let error = reclaim_local_stores(&config, &process).unwrap_err();
        assert!(error.to_string().contains("platform"), "{error:#}");
        assert!(process.recorded().unwrap().steps().is_empty());
        assert_eq!(
            fs::read_to_string(foreign.join("index.db")).unwrap(),
            "keep"
        );
    }

    fn store_environment(bucket: &str) -> BTreeMap<String, String> {
        [
            ("SCCACHE_BUCKET", bucket),
            ("SCCACHE_ENDPOINT", "http://kithara-ci-cache:9000"),
            ("SCCACHE_REGION", consts::CACHE_REGION),
            ("AWS_ACCESS_KEY_ID", "key-id"),
            ("AWS_SECRET_ACCESS_KEY", "secret-key"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    /// The file is readable by every job the runner serves; the credentials
    /// stay in the environment, which the daemon inherits.
    #[test]
    fn a_runners_kache_file_carries_no_credentials() {
        let rendered = host_config(
            &store_environment("kithara-review"),
            Path::new("/cache/kache/store"),
            "50G",
        )
        .unwrap();

        assert!(!rendered.contains("key-id"), "{rendered}");
        assert!(!rendered.contains("secret-key"), "{rendered}");
    }

    #[test]
    fn sessions_for_one_job_never_replace_each_others_runtime() {
        let directory = tempfile::tempdir().unwrap();
        let shared = directory.path().join("job");
        fs::create_dir_all(&shared).unwrap();
        let unrelated = shared.join("unrelated");
        fs::write(&unrelated, "keep").unwrap();

        let first = KacheJob::prepare(&shared, None).unwrap();
        let second = KacheJob::prepare(&shared, None).unwrap();
        assert_ne!(first.config(), second.config());
        assert!(first.config().is_file());
        assert!(second.config().is_file());
        assert_eq!(fs::read_to_string(&unrelated).unwrap(), "keep");
        let second_path = second.directory.path().to_path_buf();
        drop(second);
        assert!(!second_path.exists());
        assert!(first.config().is_file());
        drop(first);
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep");
    }

    #[test]
    fn a_finished_job_leaves_nothing_of_its_own_behind() {
        let directory = tempfile::tempdir().unwrap();
        let own = directory.path().join("job");

        let job = KacheJob::prepare(&own, None).unwrap();
        let owned = job.directory.path().to_path_buf();
        drop(job);

        assert!(!owned.exists());
    }

    #[cfg(unix)]
    fn child_pid(child: &Child) -> i32 {
        i32::try_from(child.id()).unwrap()
    }

    #[cfg(unix)]
    fn spawn_sleeper() -> Child {
        let mut command = Command::new("sleep");
        command
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        child::isolate(&mut command);
        command.spawn().unwrap()
    }

    #[cfg(unix)]
    fn assert_reaped(pid: i32) {
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH),
            "owned child {pid} is still running"
        );
    }

    #[cfg(unix)]
    fn stop_child(child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Finish reaps the owned maintenance child. A foreign child stays alive.
    #[cfg(unix)]
    #[test]
    fn finish_reaps_only_the_owned_maintenance_child() {
        let mut foreign = spawn_sleeper();
        let owned = spawn_sleeper();
        let owned_pid = child_pid(&owned);
        let mut daemon = MaintenanceDaemon { child: Some(owned) };

        daemon.finish().unwrap();

        assert_reaped(owned_pid);
        assert!(foreign.try_wait().unwrap().is_none());
        stop_child(&mut foreign);
    }

    /// Drop reaps the owned maintenance child.
    #[cfg(unix)]
    #[test]
    fn drop_reaps_the_owned_maintenance_child() {
        let owned = spawn_sleeper();
        let owned_pid = child_pid(&owned);
        drop(MaintenanceDaemon { child: Some(owned) });
        assert_reaped(owned_pid);
    }

    #[cfg(unix)]
    #[test]
    fn collection_completion_reaps_its_child_and_checks_the_gc_result() {
        for stop_failed in [false, true] {
            for (report, accepted) in [
                (Ok(r#"{"success":true,"skipped":false}"#.to_owned()), true),
                (Ok(r#"{"success":true,"skipped":true}"#.to_owned()), false),
                (Ok(r#"{"success":false,"skipped":false}"#.to_owned()), false),
                (Ok("invalid JSON".to_owned()), false),
                (
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "GC timeout").into()),
                    false,
                ),
            ] {
                let owned = spawn_sleeper();
                let pid = child_pid(&owned);
                let mut daemon = MaintenanceDaemon { child: Some(owned) };
                let stopped = if stop_failed {
                    Err(anyhow::anyhow!("stop failed"))
                } else {
                    Ok(String::new())
                };
                let result = finish_collection(&mut daemon, Path::new("store"), report, stopped);
                assert_eq!(result.is_ok(), accepted, "stop failed: {stop_failed}");
                assert_reaped(pid);
            }
        }
    }
}
