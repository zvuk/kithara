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

pub(crate) fn last_build_summary(
    process: &Process,
    tools: &ToolsConfig,
    format: Option<&str>,
) -> Result<String> {
    const LAST_BUILD_SUMMARY_LIMIT: usize = 64 * 1024;
    let mut command = process.command(tools.program("kache"));
    command
        .args(["stats", "--last-build", "--redact"])
        .env("GITHUB_ACTIONS", "")
        .env("GITLAB_CI", "");
    if let Some(format) = format {
        command.args(["--format", format]);
    }
    process.capture_bounded_command(
        &mut command,
        "kache last-build summary",
        Duration::from_secs(15),
        LAST_BUILD_SUMMARY_LIMIT,
    )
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
    use std::{collections::BTreeMap, ffi::OsStr};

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
    fn maintenance_process(root: &Path) -> Process {
        let mut paths = vec![root.to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        Process::new(
            root,
            BTreeMap::from([
                ("PATH".into(), std::env::join_paths(paths).unwrap()),
                ("KACHE_CACHE_DIR".into(), "/unexpected/store".into()),
                ("KACHE_SOCKET_PATH".into(), "/unexpected/daemon.sock".into()),
            ]),
        )
    }

    #[cfg(unix)]
    #[test]
    fn collection_uses_the_host_size_without_the_remote_or_a_jobs_runtime() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        fs::create_dir_all(&store).unwrap();
        let observed = directory.path().join("observed.toml");
        let stopped = directory.path().join("stopped");
        let program = directory.path().join("kache");
        crate::testing::install_script(
            &program,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n\
                 'gc --json') test \"$KACHE_LOCAL_ONLY\" = 1 || exit 2; \
                 test -z \"${{KACHE_CACHE_DIR+x}}\" || exit 2; \
                 test -z \"${{KACHE_SOCKET_PATH+x}}\" || exit 2; \
                 cp \"$KACHE_CONFIG\" '{}'; printf '%s' '{{\"success\":true,\"skipped\":false}}' ;;\n\
                 'daemon run') mkdir -p \"$KACHE_RUNTIME_DIR\"; touch \"$KACHE_RUNTIME_DIR/daemon.sock\"; exec sleep 30 ;;\n\
                 'daemon stop') touch '{}' ;;\n*) exit 3 ;;\nesac\n",
                observed.display(),
                stopped.display(),
            ),
        );
        let process = maintenance_process(directory.path());

        reclaim_store(&process, &store, "2G", Duration::from_secs(2)).unwrap();

        let observed: toml::Table = toml::from_str(&fs::read_to_string(observed).unwrap()).unwrap();
        assert_eq!(observed["cache"]["local_store"].as_str(), store.to_str());
        assert_eq!(observed["cache"]["local_max_size"].as_str(), Some("2G"));
        assert!(!observed["cache"].as_table().unwrap().contains_key("remote"));
        assert!(stopped.is_file());
        let runtime = observed["cache"]["runtime_dir"].as_str().unwrap();
        assert!(
            runtime.len() < 80,
            "leave room for Darwin's socket and control suffixes"
        );
        assert!(!Path::new(runtime).exists());
        assert!(store.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn collection_failures_are_reported_after_stopping_the_maintenance_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("kache");
        let stopped = directory.path().join("stopped");
        let process = maintenance_process(directory.path());
        for result in ["exit 7", "exit 9"] {
            crate::testing::install_script(
                &program,
                &format!(
                    "#!/bin/sh\ncase \"$*\" in\n'gc --json') {result} ;;\n\
                     'daemon run') mkdir -p \"$KACHE_RUNTIME_DIR\"; touch \"$KACHE_RUNTIME_DIR/daemon.sock\"; exec sleep 30 ;;\n\
                 'daemon stop') touch '{}' ;;\n*) exit 3 ;;\nesac\n",
                    stopped.display(),
                ),
            );

            assert!(
                reclaim_store(&process, directory.path(), "2G", Duration::from_secs(2)).is_err()
            );
            assert!(stopped.is_file());
            fs::remove_file(&stopped).unwrap();
        }
    }

    /// Records store usage beside the configured target. Eviction amounts can
    /// come only from measured bytes.
    #[cfg(unix)]
    #[test]
    fn collection_accounts_what_the_store_reports() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        fs::create_dir_all(&store).unwrap();
        let stopped = directory.path().join("stopped");
        let program = directory.path().join("kache");
        crate::testing::install_script(
            &program,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n\
                 'gc --json') printf '%s' '{{\"success\":true,\"skipped\":false,\"disk\":{{\"store_bytes\":100,\"store_limit_bytes\":500}},\
                 \"entries_dropped\":2}}' ;;\n\
                 'daemon run') mkdir -p \"$KACHE_RUNTIME_DIR\"; touch \"$KACHE_RUNTIME_DIR/daemon.sock\"; exec sleep 30 ;;\n\
                 'daemon stop') touch '{}' ;;\n*) exit 3 ;;\nesac\n",
                stopped.display(),
            ),
        );
        let process = maintenance_process(directory.path());

        let accounting = reclaim_store(&process, &store, "2G", Duration::from_secs(2)).unwrap();

        assert_eq!(
            accounting,
            Accounting {
                configured_target_bytes: Some(500),
                physical_bytes: Some(100),
                logical_bytes: None,
                protected_bytes: None,
                reclaimable_bytes: None,
            }
        );
    }

    /// Unreadable store accounting leaves all values unknown. A failed read is
    /// not a failed collection, and no value can be marked measured.
    #[cfg(unix)]
    #[test]
    fn a_store_reporting_no_accounting_keeps_its_values_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        fs::create_dir_all(&store).unwrap();
        let stopped = directory.path().join("stopped");
        let program = directory.path().join("kache");
        crate::testing::install_script(
            &program,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n\
                 'gc --json') printf '%s' '{{\"success\":true,\"skipped\":false}}' ;;\n\
                 'daemon run') mkdir -p \"$KACHE_RUNTIME_DIR\"; touch \"$KACHE_RUNTIME_DIR/daemon.sock\"; exec sleep 30 ;;\n\
                 'daemon stop') touch '{}' ;;\n*) exit 3 ;;\nesac\n",
                stopped.display(),
            ),
        );
        let process = maintenance_process(directory.path());

        let accounting = reclaim_store(&process, &store, "2G", Duration::from_secs(2)).unwrap();

        assert_eq!(accounting, Accounting::default());
    }

    /// Every store is accounted under the cache scope it keeps, so a reading
    /// of the record says which trust's store it is looking at.
    #[cfg(unix)]
    #[test]
    fn collection_accounts_every_store_under_its_cache_scope() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory
            .path()
            .join("cache")
            .join("trusted")
            .join(format!(
                "{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
            .join(consts::KACHE_DIR);
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index.db"), "keep").unwrap();
        let stopped = directory.path().join("stopped");
        let program = directory.path().join("kache");
        crate::testing::install_script(
            &program,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n\
                 'gc --json') printf '%s' '{{\"success\":true,\"skipped\":false,\"disk\":{{}}}}' ;;\n\
                 'daemon run') mkdir -p \"$KACHE_RUNTIME_DIR\"; touch \"$KACHE_RUNTIME_DIR/daemon.sock\"; exec sleep 30 ;;\n\
                 'daemon stop') touch '{}' ;;\n*) exit 3 ;;\nesac\n",
                stopped.display(),
            ),
        );
        let mut config = crate::ci::config::fixture();
        config.host.host_root = directory.path().to_path_buf();
        let process = maintenance_process(directory.path());

        let accounted = reclaim_local_stores(&config, &process).unwrap();

        assert_eq!(accounted.len(), 1);
        assert_eq!(accounted[0].scope, "trusted");
    }

    #[cfg(unix)]
    #[test]
    fn busy_gc_timeout_and_stop_failure_release_only_the_owned_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("kache");
        let pid_file = directory.path().join("daemon.pid");
        let process = maintenance_process(directory.path());
        for (gc, budget, completed) in [
            (
                "printf '%s' '{\"success\":true,\"skipped\":true}'",
                Duration::from_secs(2),
                false,
            ),
            ("sleep 30", Duration::from_millis(100), false),
            (
                "printf '%s' '{\"success\":true,\"skipped\":false}'",
                Duration::from_secs(2),
                true,
            ),
        ] {
            crate::testing::install_script(
                &program,
                &format!(
                    "#!/bin/sh\ncase \"$*\" in\n\
                 'daemon run') mkdir -p \"$KACHE_RUNTIME_DIR\"; printf '%s' \"$$\" > '{}'; \
                 touch \"$KACHE_RUNTIME_DIR/daemon.sock\"; exec sleep 30 ;;\n\
                 'gc --json') test \"$KACHE_AUTO_GC\" = 0 || exit 4; {gc} ;;\n\
                 'daemon stop') exit 1 ;;\n*) exit 3 ;;\nesac\n",
                    pid_file.display()
                ),
            );
            let result = reclaim_store(&process, directory.path(), "2G", budget);
            assert_eq!(result.is_ok(), completed, "{result:?}");
            let pid = fs::read_to_string(&pid_file)
                .unwrap()
                .parse::<i32>()
                .unwrap();
            assert!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err(),
                "the owned foreground daemon must be reaped even after timeout/stop failure"
            );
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

    fn written(job: &KacheJob) -> toml::Table {
        toml::from_str(&fs::read_to_string(job.config()).unwrap()).unwrap()
    }

    /// The runner sets the remote in kache's host layer, which job files
    /// override per key. Setting it here would duplicate the bucket name for
    /// lanes only.
    #[test]
    fn a_jobs_own_file_leaves_the_remote_to_its_runner() {
        let directory = tempfile::tempdir().unwrap();

        let job = KacheJob::prepare(&directory.path().join("job"), None).unwrap();

        let config = written(&job);
        let cache = config["cache"].as_table().unwrap();
        assert!(!cache.contains_key("remote"), "{cache:?}");
        assert!(!cache.contains_key("local_store"), "{cache:?}");
        assert_eq!(cache["prefetch_enabled"].as_bool(), Some(false));
        assert_eq!(cache["auto_clean_orphaned_targets"].as_bool(), Some(false));
        assert_eq!(cache["auto_clean_unused_units_days"].as_integer(), Some(0));
        assert_eq!(cache["auto_clean_outdated_units"].as_bool(), Some(false));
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

    /// kache drops a remote named only in the environment from the daemon it
    /// starts itself, so the daemon would run local-only and upload nothing.
    /// The host layer is a file the daemon reads, so every compile a runner
    /// serves shares through the scope's bucket, whatever command started it.
    #[test]
    fn a_runners_compiles_share_through_its_scopes_bucket() {
        for bucket in ["kithara-trusted", "kithara-review"] {
            let rendered = host_config(
                &store_environment(bucket),
                Path::new("/cache/kache/store"),
                "50G",
            )
            .unwrap();

            let config: toml::Table = toml::from_str(&rendered).unwrap();
            let cache = config["cache"].as_table().unwrap();
            assert_eq!(cache["local_store"].as_str(), Some("/cache/kache/store"));
            assert_eq!(cache["local_max_size"].as_str(), Some("50G"));
            assert_eq!(cache["auto_clean_orphaned_targets"].as_bool(), Some(false));
            assert_eq!(cache["auto_clean_unused_units_days"].as_integer(), Some(0));
            assert_eq!(cache["auto_clean_outdated_units"].as_bool(), Some(false));
            assert_eq!(
                cache.get("prefetch_enabled").and_then(toml::Value::as_bool),
                Some(false)
            );
            let remote = cache["remote"].as_table().unwrap();
            assert_eq!(remote["type"].as_str(), Some("s3"), "{bucket}");
            assert_eq!(remote["bucket"].as_str(), Some(bucket));
            assert_eq!(
                remote["endpoint"].as_str(),
                Some("http://kithara-ci-cache:9000")
            );
            assert_eq!(remote["region"].as_str(), Some(consts::CACHE_REGION));
            assert_eq!(remote["prefix"].as_str(), Some(consts::KACHE_PREFIX));
        }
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
    fn a_job_without_a_store_keeps_what_it_compiles_to_itself() {
        let directory = tempfile::tempdir().unwrap();
        let store_root = directory.path().join("store");

        let job = KacheJob::prepare(
            &directory.path().join("job"),
            Some(LocalStore {
                directory: &store_root,
                max_size: "4G",
            }),
        )
        .unwrap();

        let config = written(&job);
        let cache = config["cache"].as_table().unwrap();
        assert!(!cache.contains_key("remote"));
        assert_eq!(cache["local_store"].as_str(), store_root.to_str());
        assert_eq!(cache["local_max_size"].as_str(), Some("4G"));
        assert_eq!(
            cache["runtime_dir"].as_str().map(PathBuf::from),
            Some(job.directory.path().join("runtime"))
        );
    }

    /// A cancelled job is killed before it can stop its daemon, which kache
    /// detaches from the job; only the daemon itself can end it then.
    #[test]
    fn a_daemon_whose_job_never_stops_it_exits_once_idle() {
        let directory = tempfile::tempdir().unwrap();

        let job = KacheJob::prepare(&directory.path().join("job"), None).unwrap();

        let config = written(&job);
        let timeout = config["cache"]["daemon_idle_timeout_secs"].as_integer();
        assert!(timeout.is_some_and(|seconds| seconds > 0), "{timeout:?}");
    }

    /// `CMake` uses kache as a compiler launcher, never as its compiler.
    /// Changing the compiler invalidates the cache and drops `cmake-rs` flags
    /// such as `-fPIC`.
    #[test]
    fn a_job_compiles_through_kache_and_hands_on_to_sccache() {
        let directory = tempfile::tempdir().unwrap();
        let tools = ToolsConfig::default();
        let job = KacheJob::prepare(&directory.path().join("job"), None).unwrap();

        let environment = job.environment(&tools);

        assert_eq!(
            environment,
            [
                (
                    "CMAKE_CXX_COMPILER_LAUNCHER",
                    OsString::from(tools.program("kache"))
                ),
                (
                    "CMAKE_C_COMPILER_LAUNCHER",
                    OsString::from(tools.program("kache"))
                ),
                ("GITHUB_ACTIONS", OsString::new()),
                ("GITLAB_CI", OsString::new()),
                ("KACHE_CONFIG", job.config().into_os_string()),
                (
                    "KACHE_RUNTIME_DIR",
                    job.directory.path().join("runtime").into_os_string()
                ),
                ("KACHE_FALLBACK", OsString::from(tools.program("sccache"))),
                ("RUSTC_WRAPPER", OsString::from(tools.program("kache"))),
            ]
        );
    }

    /// kache keeps jobs read-only outside protected-branch pushes, which blocks
    /// fork branches. Scope credentials decide what a job can write.
    #[test]
    fn kache_sees_no_ci_system_whose_policy_would_keep_a_job_read_only() {
        let directory = tempfile::tempdir().unwrap();
        let job = KacheJob::prepare(&directory.path().join("job"), None).unwrap();

        let environment = job.environment(&ToolsConfig::default());

        for marker in ["GITHUB_ACTIONS", "GITLAB_CI"] {
            assert_eq!(
                environment
                    .iter()
                    .find(|(name, _)| *name == marker)
                    .map(|(_, value)| value.as_os_str()),
                Some(OsStr::new("")),
                "{marker}"
            );
        }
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
}
