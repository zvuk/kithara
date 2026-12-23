use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Output,
};

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use kithara_devtools::{
    Ctx,
    common::{project::ProjectConfig, tools::ToolsConfig},
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::{
    build_dir::{LaneTarget, Target},
    cache::evidence,
    config::CiConfig,
    environment::{CiEnvironment, process_var},
    kache::KacheJob,
    lane::report::Capture,
    process::{Process, Recording},
    verdict,
};
use crate::{
    config::{CiLaneConfig, KitharaExt},
    consts,
};

/// One CI job. Lanes are narrow so a job can retry, skip, or be read alone.
/// The job name identifies the failed step rather than burying it in an hour
/// of output. Lanes needing the same build repeat it against the warm target
/// directory. That is cheaper than passing artifacts between jobs.
///
/// The remaining variants are programs, not plain invocations. They take
/// workspace context to produce artifacts or hold resources open for a run.
/// Everything else is `Declared` and lives in `.config/xtask.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Lane {
    AppleSwiftTest,
    AppleIosTest,
    ReleaseXcframework,
    ReleaseDocs,
    ReleaseWasm,
    ReleaseAndroid,
    ReleasePublish,
    Verdict,
    Declared {
        name: String,
        cache_group: CacheGroup,
    },
}

/// Which shared cache a lane leases. Lanes sharing an executor share its cache,
/// so this follows the runner a job is tagged for, not the operating system it
/// happens to observe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CacheGroup {
    Macos,
    Linux,
    Windows,
    Host,
}

impl CacheGroup {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Host => "host",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Self::Macos, Self::Linux, Self::Windows, Self::Host]
            .into_iter()
            .find(|group| group.as_str() == name)
    }
}

impl Lane {
    /// The residual lanes, by the name a pipeline schedules them under. They
    /// are matched before the configuration is consulted, so a declared lane
    /// cannot shadow one of them.
    pub(crate) const RESIDUAL: [Self; 8] = [
        Self::AppleSwiftTest,
        Self::AppleIosTest,
        Self::ReleaseXcframework,
        Self::ReleaseDocs,
        Self::ReleaseWasm,
        Self::ReleaseAndroid,
        Self::ReleasePublish,
        Self::Verdict,
    ];

    /// The name a pipeline schedules this lane under.
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::AppleSwiftTest => "apple-swift-test",
            Self::AppleIosTest => "apple-ios-test",
            Self::ReleaseXcframework => "release-xcframework",
            Self::ReleaseDocs => "release-docs",
            Self::ReleaseWasm => "release-wasm",
            Self::ReleaseAndroid => "release-android",
            Self::ReleasePublish => "release-publish",
            Self::Verdict => "verdict",
            Self::Declared { name, .. } => name,
        }
    }

    /// A lane name from the command line, against the lanes this repository
    /// has. An unknown one fails here rather than on the runner, and
    /// says what it could have been.
    pub(crate) fn parse(name: &str, lanes: &BTreeMap<String, CiLaneConfig>) -> Result<Self> {
        if let Some(lane) = Self::RESIDUAL
            .into_iter()
            .find(|known| known.name() == name)
        {
            return Ok(lane);
        }
        if let Some(declared) = lanes.get(name) {
            let cache_group = CacheGroup::parse(&declared.cache_group)
                .with_context(|| format!("ext.ci.lanes.{name}.cache_group is not a cache group"))?;
            return Ok(Self::Declared {
                name: name.to_owned(),
                cache_group,
            });
        }
        bail!("`{name}` is not a CI lane; this repository has {}", {
            let residual = Self::RESIDUAL;
            let mut names: Vec<&str> = residual.iter().map(Self::name).collect();
            names.extend(lanes.keys().map(String::as_str));
            names.sort_unstable();
            names.join(", ")
        })
    }

    pub(crate) const fn cache_group(&self) -> CacheGroup {
        match self {
            Self::AppleSwiftTest
            | Self::AppleIosTest
            | Self::ReleaseXcframework
            | Self::ReleaseDocs
            | Self::ReleaseWasm => CacheGroup::Macos,
            Self::Verdict => CacheGroup::Linux,
            Self::ReleaseAndroid | Self::ReleasePublish => CacheGroup::Host,
            Self::Declared { cache_group, .. } => *cache_group,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PipelineKind {
    Bench,
    Branch,
    Platforms,
    MergeRequest,
    Quarantine,
    Main,
    Nightly,
    Weekly,
    Release,
}

impl PipelineKind {
    /// The name a pipeline sets `KITHARA_PIPELINE_KIND` to, which is also the
    /// name a lane's `kinds` entry uses. Spelled here rather than derived from
    /// clap so it borrows for the program's life; `lane_config.rs` pins it
    /// against `PIPELINE_KINDS`.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Bench => "bench",
            Self::Branch => "branch",
            Self::Platforms => "platforms",
            Self::MergeRequest => "merge-request",
            Self::Quarantine => "quarantine",
            Self::Main => "main",
            Self::Nightly => "nightly",
            Self::Weekly => "weekly",
            Self::Release => "release",
        }
    }

    /// Whether this kind is a full run, not one narrowed to a change. Branch,
    /// merge-request, and quarantine pipelines cover what one change can
    /// affect.
    pub(crate) const fn is_full(self) -> bool {
        matches!(
            self,
            Self::Platforms | Self::Main | Self::Nightly | Self::Weekly | Self::Release
        )
    }
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// CI lane to run, as `.config/xtask.toml` and the pipeline name it.
    lane: String,
    /// Pipeline policy used by lanes with fast and full variants.
    #[arg(
        long,
        env = "KITHARA_PIPELINE_KIND",
        value_enum,
        default_value = "merge-request"
    )]
    kind: PipelineKind,
    /// Packaging profile from `ext.release.packages`. Defaults to the strict
    /// release path, so a caller that forgets one is not silently weakened.
    #[arg(long, default_value = "release")]
    package: String,
    /// Delivery channel from `ext.release.channels`.
    #[arg(long, default_value = "release")]
    channel: String,
    /// Report what the lane would require and run, without running it.
    #[arg(long)]
    dry_run: bool,
}

fn sccache_server_is_stopped(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> bool {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    code == Some(consts::SCCACHE_COMMAND_ERROR)
        && stdout.trim() == consts::SCCACHE_STOP_MESSAGE
        && stderr.contains(consts::SCCACHE_CONNECT_ERROR)
        && (consts::CONNECTION_REFUSED_CODE.is_some_and(|code| stderr.contains(code))
            || consts::SCCACHE_MISSING_UDS_CODE.is_some_and(|code| stderr.contains(code)))
}

fn sccache_server_already_stopped(output: &Output) -> bool {
    sccache_server_is_stopped(output.status.code(), &output.stdout, &output.stderr)
}

fn retire_sccache_server(process: &Process, tools: &ToolsConfig) -> Result<()> {
    process.ensure(
        tools.program("sccache"),
        &["--stop-server"],
        "retire the compiler cache",
        sccache_server_already_stopped,
    )
}

/// Run compiler-cache setup and cleanup around the lane's work.
fn execute_lane(
    process: &Process,
    tools: &ToolsConfig,
    kache: Option<&KacheJob>,
    lane: &str,
    dispatch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let result = (|| {
        if kache.is_some() {
            retire_sccache_server(process, tools)?;
            process.run(
                tools.program("sccache"),
                &["--start-server"],
                "start the compiler cache",
            )?;
        }
        if let Some(kache) = kache
            && ["CI_JOB_ID", "GITHUB_RUN_ID"].iter().any(|name| {
                process
                    .environment_var(name)
                    .is_some_and(|value| !value.is_empty())
            })
        {
            kache.verify_remote(process, tools)?;
        }
        dispatch()
    })();
    if let Some(kache) = kache {
        note_compiler_cache(process, tools, crate::job::is_github(), lane);
        kache.stop(process, tools);
    }
    result
}

/// Run a lane with cache evidence around it. Report where `xtask` came from
/// first, and step plus cache costs after the last step.
///
/// Both job entry points need this. `ci run` prepares the environment itself,
/// while `ci lane` receives one from the executor. Reporting from only one
/// would describe half the fleet.
pub(crate) fn journalled(
    process: &mut Process,
    lane: &str,
    dispatch: impl FnOnce(&mut Process) -> Result<()>,
) -> Result<()> {
    if !process.is_recording() {
        evidence::clear(process, lane);
    }
    let (event, detail) = crate::self_cache::provenance();
    process.note_cache("xtask self-cache", event, detail);
    let result = dispatch(process);
    process.report_journal(lane);
    result
}

/// Say what the compiler cache carried for the lane.
///
/// kache reports its daemon events, and sccache reports counts for handed-on
/// work. A cache that stores nothing resembles a working one except for cold
/// build times. Only write errors show that compiled outputs will be missing
/// for the next job. That count is raised to the job summary instead of a
/// 30-row table.
pub(crate) fn note_compiler_cache(
    process: &Process,
    tools: &ToolsConfig,
    on_github: bool,
    lane: &str,
) {
    if process.is_recording() {
        return;
    }
    let primary = crate::ci::kache::statistics(process, tools);
    let (event, detail) = primary.as_ref().map_or_else(
        |error| {
            warn!("kache statistics unavailable: {error:#}");
            (
                CompilerCache::Unreadable,
                "kache statistics unavailable".into(),
            )
        },
        |stats| kache_note(stats),
    );
    process.note_cache("compiler cache", event.name(), detail);
    let sccache = tools.program("sccache");
    let fallback = process.capture_bounded(
        sccache,
        &["--show-stats"],
        "sccache statistics",
        consts::CACHE_EVIDENCE_INPUT_LIMIT,
    );
    let (event, detail) = fallback.as_ref().map_or_else(
        |error| {
            warn!("sccache statistics unavailable: {error:#}");
            (
                CompilerCache::Unreadable,
                "sccache statistics unavailable".into(),
            )
        },
        |stats| compiler_cache_note(stats),
    );
    if event == CompilerCache::WriteFailed {
        warn!(%detail, "the compiler cache could not store what this lane compiled");
        if on_github {
            println!(
                "::warning title=Compiler cache::{detail}: what this lane compiled was not \
                 stored, so the next job compiles it again"
            );
        }
    }
    process.note_cache("compiler cache fallback", event.name(), detail);
    if evidence::retain(process, tools, &primary, &fallback, lane).is_err() {
        warn!("cache evidence unavailable; the lane outcome is unchanged");
    }
}

/// What the compiler cache did for a lane, as its counts tell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompilerCache {
    /// Some of what the lane compiled was already there.
    Reused,
    /// Nothing the lane compiled was there.
    Miss,
    /// The lane asked for nothing, so the counts say nothing about the cache.
    Idle,
    /// What the lane compiled was not stored for the next job.
    WriteFailed,
    /// The counts could not be read.
    Unreadable,
}

impl CompilerCache {
    const fn name(self) -> &'static str {
        match self {
            Self::Reused => "reused",
            Self::Miss => "miss",
            Self::Idle => "idle",
            Self::WriteFailed => "write failed",
            Self::Unreadable => "unreadable",
        }
    }
}

/// The journal entry for what `kache stats --json` counted.
fn kache_note(stats: &str) -> (CompilerCache, String) {
    let counts = serde_json::from_str::<serde_json::Value>(stats).ok();
    let count = |name: &str| counts.as_ref()?.get(name)?.as_u64();
    let (Some(local), Some(prefetched), Some(remote), Some(misses)) = (
        count("local_hits"),
        count("prefetch_hits"),
        count("remote_hits"),
        count("misses"),
    ) else {
        return (
            CompilerCache::Unreadable,
            "kache counted no hits or misses".to_owned(),
        );
    };
    let remote = remote.saturating_add(prefetched);
    let event = if local.saturating_add(remote) > 0 {
        CompilerCache::Reused
    } else if misses > 0 {
        CompilerCache::Miss
    } else {
        CompilerCache::Idle
    };
    (
        event,
        format!("{local} local hits, {remote} remote hits, {misses} misses"),
    )
}

/// The journal entry for what `sccache --show-stats` counted.
fn compiler_cache_note(stats: &str) -> (CompilerCache, String) {
    let count = |label| evidence::sccache_count(stats, label);
    let (Some(hits), Some(misses), Some(failed)) = (
        count("Cache hits"),
        count("Cache misses"),
        count("Cache write errors"),
    ) else {
        return (
            CompilerCache::Unreadable,
            "sccache counted no hits, misses or write errors".to_owned(),
        );
    };
    let event = if failed > 0 {
        CompilerCache::WriteFailed
    } else if hits > 0 {
        CompilerCache::Reused
    } else if misses > 0 {
        CompilerCache::Miss
    } else {
        CompilerCache::Idle
    };
    (
        event,
        format!("{hits} hits, {misses} misses, {failed} write errors"),
    )
}

pub(crate) fn run(args: &RunArgs, ctx: &Ctx) -> Result<()> {
    if args.dry_run {
        return execute(args, ctx);
    }
    let outcome = verdict::clear(&ctx.root, &args.lane).and_then(|()| execute(args, ctx));
    if outcome.is_err()
        && let Err(error) = verdict::mark_failed(&ctx.root, &args.lane)
    {
        warn!(%error, lane = %args.lane, "could not mark this lane's failure");
    }
    outcome
}

fn execute(args: &RunArgs, ctx: &Ctx) -> Result<()> {
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    // The lane name is checked against this repository's lanes before anything
    // reads the executor, so a typo answers with the list of lanes rather than
    // with whatever the machine is missing.
    let lane = Lane::parse(&args.lane, &ext.ci.lanes)?;
    let host_config = env::var_os("KITHARA_CI_HOST_CONFIG")
        .map(PathBuf::from)
        .context(
            "KITHARA_CI_HOST_CONFIG must point at the host profile installed on this executor",
        )?;
    let ci_config = CiConfig::load(&host_config, &ctx.root.join(&ext.ci.pins))?;
    ci_config.pins.validate_tool_pins(&ctx.config.tools)?;
    let mut environment = CiEnvironment::prepare(
        ctx,
        &ci_config,
        lane.cache_group(),
        LaneTarget {
            name: &args.lane,
            window: ext.ci.lane_unit_window(),
        },
    )?;
    info!(
        lane = %args.lane,
        kind = ?args.kind,
        cache_root = %environment.cache_root.display(),
        "CI environment prepared"
    );
    let swiftpm_cache = environment.swiftpm_cache.clone();
    let temp = environment.temp.clone();
    if args.dry_run {
        return report_lane(
            &lane,
            args.kind,
            &ctx.root,
            &ci_config,
            &ctx.config,
            &swiftpm_cache,
            &ext.ci.lanes,
        );
    }
    let mut report = None;
    let mut process = Process::new(&ctx.root, environment.vars())
        .with_toolchain(&ci_config.pins.stable_toolchain);
    let snapshot_key = match &lane {
        Lane::Declared { name, .. } => ext.ci.lanes.get(name).map_or(Ok(None), |lane| {
            super::lane::declared::target_snapshot_key(name, &process, lane)
        }),
        _ => Ok(None),
    };
    // sccache is a daemon, and a running one keeps the cache directory it was
    // started with - a client inherits the server's configuration, not its
    // own. An executor that outlives a job therefore carries the previous
    // job's cache location into this one, and a stale location that no longer
    // exists fails every compilation while reporting only that a C compiler
    // exited 254. Retire the server so it restarts with what this job asked
    // for; the cache on disk is untouched. Shared-host Unix sockets need one
    // explicit start before Cargo's parallel compilers can race to start it.
    let announced = verdict::produced_report(&args.lane)
        .map(|produced| {
            environment
                .report_target(&ctx.root)
                .map(|target| target.join(produced))
        })
        .transpose()?;
    let outcome = journalled(&mut process, &args.lane, |process| {
        let target_snapshot_to_publish = environment.claim_after(&ctx.root, || {
            snapshot_key?
                .map(|key| {
                    super::lane::declared::restore_target_layer(process, &ctx.config.tools, key)
                })
                .transpose()
                .map(Option::flatten)
        });
        // A snapshot can contain an old report. Clear it after restore returns.
        let dispatch = || {
            let target_snapshot_to_publish = target_snapshot_to_publish?;
            report = declared_report(
                &lane,
                &ext.ci.lanes,
                environment.target(),
                &ctx.root,
                &process_var,
            )?;
            if let Some(report) = &report {
                process.envs(report.env());
            }
            execute_lane(
                process,
                &ctx.config.tools,
                Some(environment.kache()),
                &args.lane,
                || {
                    match lane {
                        Lane::ReleaseXcframework => super::release::xcframework(
                            process,
                            ctx,
                            &ext,
                            &temp,
                            &args.package,
                            args.kind,
                        ),
                        Lane::ReleaseDocs => super::release::docs(process, ctx, &ext),
                        Lane::ReleaseWasm => super::release::wasm(process, ctx, &ext),
                        Lane::ReleaseAndroid => super::release::build_android(process, ctx, &ext),
                        Lane::ReleasePublish => {
                            super::release::publish(process, ctx, &ext, &args.channel)
                        }
                        Lane::Verdict => verdict::lane(
                            &ctx.root,
                            environment.shared_root(),
                            args.kind,
                            &ext.ci,
                            &ctx.config.test,
                        ),
                        ref lane => command_lane(
                            lane,
                            args.kind,
                            process,
                            &ci_config,
                            &ctx.config,
                            &swiftpm_cache,
                            &ext.ci.lanes,
                        ),
                    }
                    .and_then(|()| {
                        if let Some(fingerprint) = target_snapshot_to_publish.as_deref() {
                            super::lane::declared::publish_target_layer(
                                process,
                                &ctx.config.tools,
                                fingerprint,
                            )?;
                        }
                        Ok(())
                    })
                },
            )
        };
        match announced {
            Some(raw) => verdict::with_report(&ctx.root, &args.lane, &raw, dispatch),
            None => dispatch(),
        }
    });
    // Handed over before the environment, and with it the build, is released.
    if let Some(report) = report {
        report.finish(outcome.is_err());
    }
    outcome
}

/// The report a declared lane captures for a run in the build it holds.
fn declared_report(
    lane: &Lane,
    lanes: &BTreeMap<String, CiLaneConfig>,
    target: &Target,
    root: &Path,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<Capture>> {
    let Lane::Declared { name, .. } = lane else {
        return Ok(None);
    };
    lanes.get(name).map_or(Ok(None), |declared| {
        Capture::for_lane(declared, target, root, var)
    })
}

/// What the lane would ask of the executor, without asking. Answers "what does
/// this job run" from a laptop.
fn report_lane(
    lane: &Lane,
    kind: PipelineKind,
    root: &Path,
    ci_config: &CiConfig,
    project: &ProjectConfig,
    swiftpm_cache: &Path,
    lanes: &BTreeMap<String, CiLaneConfig>,
) -> Result<()> {
    let process = Process::recording(root, executor_replies(&project.tools))
        .with_toolchain(&ci_config.pins.stable_toolchain);
    let outcome = command_lane(
        lane,
        kind,
        &process,
        ci_config,
        project,
        swiftpm_cache,
        lanes,
    );
    let recorded = process
        .recorded()
        .context("a recording process keeps its recording")?;
    if let Err(error) = &outcome {
        println!("refused: {error}");
    }
    for step in recorded.steps() {
        println!("{} {}", step.program, step.args.join(" "));
    }
    outcome
}

/// What a recorded lane gets when it asks the executor something. It gets
/// enough to pass checks, plus stand-ins where only a real run produces an
/// identity.
fn executor_replies(tools: &ToolsConfig) -> Recording {
    Recording::default()
        .with_reply(
            &[tools.program("xcodebuild")],
            "Xcode 99.1\nBuild version 99A1",
        )
        .with_reply(&[tools.program("xcrun"), "simctl", "create"], "<simulator>")
        .with_reply(
            &[
                tools.program("xcrun"),
                "--sdk",
                "iphonesimulator",
                "--show-sdk-path",
            ],
            "<ios-sdk>",
        )
}

/// Every lane that resolves to commands on the executor.
///
/// `release` and `verdict` are absent on purpose. They take workspace context
/// and produce artifacts such as checksums, release tags, or the verdict
/// journal. They are programs rather than invocations, so the caller handles
/// them.
fn command_lane(
    lane: &Lane,
    kind: PipelineKind,
    process: &Process,
    ci_config: &CiConfig,
    project: &ProjectConfig,
    swiftpm_cache: &Path,
    lanes: &BTreeMap<String, CiLaneConfig>,
) -> Result<()> {
    let tools = &project.tools;
    match lane {
        Lane::ReleaseXcframework
        | Lane::ReleaseDocs
        | Lane::ReleaseWasm
        | Lane::ReleaseAndroid
        | Lane::ReleasePublish
        | Lane::Verdict => bail!("{lane:?} produces artifacts and is not a command lane"),
        Lane::AppleSwiftTest => super::lane::apple::swift_test(process, tools, swiftpm_cache),
        // The simulator set belongs to the executor's user, which other
        // projects' lanes may share, so the device is named for both.
        Lane::AppleIosTest => super::lane::apple::ios_test(
            process,
            ci_config,
            tools,
            &format!("{}-{}", project.project.name, lane.name()),
        ),
        Lane::Declared { name, .. } => {
            let declared = lanes.get(name).with_context(|| {
                format!("ext.ci.lanes.{name} is not declared in .config/xtask.toml")
            })?;
            super::lane::declared::run(name, process, declared, &ci_config.pins, tools, kind, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::OsString,
        fs,
    };
    #[cfg(unix)]
    use std::{env, path::Path};

    use clap::{Parser, ValueEnum};
    use kithara_devtools::common::tools::ToolsConfig;
    use tempfile::TempDir;

    #[cfg(unix)]
    use super::declared_report;
    use super::{
        super::{config::fixture, kache::KacheJob, process::Step},
        CacheGroup, CiConfig, CompilerCache, Lane, PipelineKind, command_lane, compiler_cache_note,
        evidence, execute_lane, executor_replies, journalled, kache_note,
        sccache_server_is_stopped,
    };
    #[cfg(unix)]
    use crate::ci::build_dir::Target;
    use crate::{
        Cli,
        ci::process::Process,
        config::{CiLaneConfig, KitharaExt},
        consts,
    };

    #[cfg(unix)]
    mod restored_reports {
        use std::{path::PathBuf, process::Command};

        use kithara_devtools::Ctx;

        use super::*;

        fn restored_report_fixture(root: &Path) -> Ctx {
            let config = fixture();
            fs::create_dir(root.join(".config")).unwrap();
            fs::create_dir(root.join("cache")).unwrap();
            config
                .pins
                .stage(&root.join(".config/ci-pins.toml"))
                .unwrap()
                .persist()
                .unwrap();
            config
                .host
                .stage(&root.join("host.toml"))
                .unwrap()
                .persist()
                .unwrap();
            fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
            let publisher = root.join("publisher");
            let report = super::super::verdict::produced_report("apple-test").unwrap();
            let old = publisher.join(report);
            fs::create_dir_all(old.parent().unwrap()).unwrap();
            fs::write(old, "<testsuites><testsuite name=\"previous-job\"><testcase name=\"old\"/></testsuite></testsuites>").unwrap();
            fs::create_dir(publisher.join("debug")).unwrap();
            fs::write(publisher.join("debug/restored"), "compiled artifacts").unwrap();
            let archive = root.join("legacy.tar");
            let status = Command::new("tar")
                .args(["--create", "--zstd", "--file"])
                .arg(&archive)
                .arg("--directory")
                .arg(&publisher)
                .arg(".")
                .status()
                .unwrap();
            assert!(status.success());
            let checksum = crate::digest::file_sha256(&archive).unwrap();
            let rc = root.join("rc");
            crate::testing::install_script(
                &rc,
                &format!(
                    r#"#!/bin/sh
case "$1" in
alias) exit 0 ;;
--json) printf '%s' '{{"items":[{{"key":"target-snapshots/legacy/{checksum}.tar","size_bytes":1,"is_dir":false}}],"truncated":false}}' ;;
get) cp '{archive}' "$3" ;;
*) exit 2 ;;
esac
"#,
                    archive = archive.display()
                ),
            );
            let cache = root.join("cache-failure");
            crate::testing::install_script(
                &cache,
                &format!(
                    "#!/bin/sh\nprintf 'cache called\\n' >> '{}'\nexit 7\n",
                    root.join("cache-called").display()
                ),
            );
            let os = env::consts::OS;
            let mut ctx = Ctx::new(
                root.to_path_buf(),
                toml::from_str(&format!(
                    r#"
[ext.ci]
pins = ".config/ci-pins.toml"
[ext.ci.lanes.apple-test]
cache_group = "host"
label = "restored report fixture"
os = "{os}"
program = "touch"
role = "gate"
timeout_minutes = 1
target_snapshot = "apple-test"
[[ext.ci.lanes.apple-test.steps]]
label = "must not run"
args = ["never-run"]
"#
                ))
                .unwrap(),
            );
            let mut tools = toml::Table::new();
            for (role, program) in [("sccache", &cache), ("kache", &cache), ("rc", &rc)] {
                tools.insert(
                    role.to_owned(),
                    toml::Table::from_iter([(
                        "program".to_owned(),
                        program.to_str().unwrap().into(),
                    )])
                    .into(),
                );
            }
            ctx.config.tools = tools.try_into().unwrap();
            ctx
        }

        #[test]
        fn an_early_dispatch_failure_never_stages_restored_junit() {
            const CHILD: &str = "KITHARA_RESTORED_JUNIT_TEST";
            let Some(root) = env::var_os(CHILD).map(PathBuf::from) else {
                let root = tempfile::tempdir().unwrap();
                let toolchains = env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
                    PathBuf::from(env::var_os("HOME").unwrap())
                        .join(".rustup")
                        .into_os_string()
                });
                let output = Command::new(env::current_exe().unwrap())
                    .args(["--exact", "ci::run::tests::restored_reports::an_early_dispatch_failure_never_stages_restored_junit", "--nocapture"])
                    .env(CHILD, root.path())
                    .env("HOME", root.path().join("home"))
                    .env("RUSTUP_HOME", toolchains)
                    .env("CARGO_HOME", root.path().join("cargo"))
                    .env("CARGO_TARGET_DIR", root.path().join("target"))
                    .env("KITHARA_CI_HOST_CONFIG", root.path().join("host.toml"))
                    .env("KITHARA_CI_CACHE_ROOT", root.path().join("cache"))
                    .env(consts::KACHE_LOCAL_ROOT_ENV, root.path().join("cache"))
                    .env("KITHARA_CACHE_TRUST", "quarantine")
                    .env("SCCACHE_BUCKET", "kithara-review")
                    .env("SCCACHE_ENDPOINT", "http://cache:9000")
                    .env("AWS_ACCESS_KEY_ID", "key")
                    .env("AWS_SECRET_ACCESS_KEY", "secret")
                    .env_remove("CI")
                    .env_remove("GITLAB_CI")
                    .env_remove("CI_PROJECT_DIR")
                    .env_remove("CI_JOB_ID")
                    .env_remove("GITHUB_RUN_ID")
                    .env_remove("GITHUB_ACTIONS")
                    .output().unwrap();
                assert!(
                    output.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                return;
            };
            let ctx = restored_report_fixture(&root);
            let args = super::super::RunArgs {
                lane: "apple-test".to_owned(),
                kind: PipelineKind::Branch,
                package: "release".to_owned(),
                channel: "release".to_owned(),
                dry_run: false,
            };

            let error = super::super::run(&args, &ctx).unwrap_err();

            assert!(
                format!("{error:#}").contains("retire the compiler cache"),
                "{error:#}"
            );
            assert!(root.join("target/debug/restored").is_file());
            assert!(root.join("cache-called").is_file());
            assert!(!root.join("never-run").exists());
            let reports = root.join(consts::REPORT_DIR);
            assert!(reports.join("apple-test.failed").is_file());
            assert!(
                !reports.join("apple-test.xml").exists(),
                "restored JUnit must not become current evidence"
            );
            assert!(
                !root
                    .join("target")
                    .join(super::super::verdict::produced_report("apple-test").unwrap())
                    .exists()
            );
        }
    }

    /// `sccache --show-stats` as a lane's server prints it, with the counts
    /// it kept.
    fn stats(hits: u32, misses: u32, write_errors: u32) -> String {
        format!(
            "Compile requests                    1898\n\
             Cache hits                          {hits}\n\
             Cache hits (Rust)                    885\n\
             Cache misses                          {misses}\n\
             Cache misses (Rust)                    3\n\
             Cache hits rate                    99.15 %\n\
             Cache write errors                    {write_errors}\n\
             Cache errors                           0\n"
        )
    }

    #[test]
    fn a_lane_says_what_the_compiler_cache_carried() {
        assert_eq!(
            compiler_cache_note(&stats(1746, 15, 0)),
            (
                CompilerCache::Reused,
                "1746 hits, 15 misses, 0 write errors".to_owned()
            )
        );
    }

    /// A cache that cannot store outputs resembles a working one in every
    /// other metric. Two days of full builds went unnoticed that way.
    #[test]
    fn a_cache_that_could_not_store_its_misses_is_named_a_failure() {
        assert_eq!(
            compiler_cache_note(&stats(1746, 15, 15)).0,
            CompilerCache::WriteFailed
        );
    }

    #[test]
    fn a_lane_that_found_nothing_it_compiled_is_named_a_miss() {
        assert_eq!(compiler_cache_note(&stats(0, 15, 0)).0, CompilerCache::Miss);
    }

    /// Zero hits of zero lookups is no evidence the cache carried anything.
    #[test]
    fn a_lane_that_compiled_nothing_is_not_named_reused() {
        assert_eq!(compiler_cache_note(&stats(0, 0, 0)).0, CompilerCache::Idle);
    }

    /// `kache stats --json` as a job's daemon answers it, with the counts of
    /// that job's own events.
    fn kache_stats(local: u32, remote: u32, misses: u32) -> String {
        serde_json::json!({
            "schema_version": 1,
            "command": "stats",
            "success": true,
            "local_hits": local,
            "prefetch_hits": 0,
            "remote_hits": remote,
            "misses": misses,
        })
        .to_string()
    }

    #[test]
    fn a_lane_says_where_kache_found_what_it_reused() {
        assert_eq!(
            kache_note(&kache_stats(40, 2, 15)),
            (
                CompilerCache::Reused,
                "40 local hits, 2 remote hits, 15 misses".to_owned()
            )
        );
        assert_eq!(kache_note(&kache_stats(0, 0, 15)).0, CompilerCache::Miss);
        assert_eq!(kache_note(&kache_stats(0, 0, 0)).0, CompilerCache::Idle);
    }

    #[test]
    fn kache_statistics_without_counts_are_named_unreadable() {
        assert_eq!(
            kache_note("kache: daemon unavailable").0,
            CompilerCache::Unreadable
        );
    }

    #[test]
    fn statistics_without_counts_are_named_unreadable() {
        assert_eq!(
            compiler_cache_note("sccache: error: connection refused").0,
            CompilerCache::Unreadable
        );
    }

    /// The checkout a lane resolves against. Routing reads the filesystem:
    /// `apple-ios-test` converts a result bundle only when one exists.
    /// Resolving against the repository would depend on old files in
    /// `target/`. Executors keep that directory between jobs, so the bundle
    /// stayed present and recordings drifted.
    fn checkout() -> TempDir {
        let checkout = tempfile::tempdir().expect("create a resolution checkout");
        fs::copy(
            crate::testing::workspace::root().join("Cargo.toml"),
            checkout.path().join("Cargo.toml"),
        )
        .expect("copy the workspace manifest into the resolution checkout");
        checkout
    }

    /// A checkout with the producer artifact and the simulator result bundle.
    fn checkout_with_apple_artifacts() -> TempDir {
        let checkout = checkout();
        fs::create_dir_all(checkout.path().join("apple/KitharaFFIInternal.xcframework"))
            .expect("install the producer framework");
        fs::create_dir_all(checkout.path().join(".ci-artifacts/ios/ios-test.xcresult"))
            .expect("leave a result bundle behind");
        checkout
    }

    /// One lane resolved in one pipeline kind: the program and arguments of
    /// each step it asks for, or the reason it refuses the kind.
    fn resolve(name: &str, kind: PipelineKind) -> (Result<(), String>, Vec<Step>) {
        let checkout = checkout();
        let root = checkout.path();
        let ci_config = fixture();
        let ext = KitharaExt::load(&crate::testing::workspace::root())
            .expect("the project config parses");
        let project = kithara_devtools::common::project::ProjectConfig::load(
            &crate::testing::workspace::root(),
        )
        .expect("the project config loads");
        let lane = Lane::parse(name, &ext.ci.lanes).expect("the lane is declared");
        let process = Process::recording(root, executor_replies(&project.tools));
        let outcome = command_lane(
            &lane,
            kind,
            &process,
            &ci_config,
            &project,
            &root.join("target/swiftpm"),
            &ext.ci.lanes,
        )
        .map_err(|error| error.to_string());
        let steps = process
            .recorded()
            .expect("a recording process records")
            .steps()
            .to_vec();
        (outcome, steps)
    }

    /// The step a lane exists to run, as opposed to the version probes and
    /// preflight it runs first.
    fn gate(name: &str, kind: PipelineKind) -> (Vec<String>, String) {
        let (outcome, steps) = resolve(name, kind);
        outcome.expect("the lane accepts this kind");
        let step = steps
            .into_iter()
            .find(|step| step.program == "just")
            .expect("the lane runs a just recipe");
        (step.args, step.label)
    }

    #[test]
    fn android_baseline_builds_fresh_without_requiring_sdk_tools_on_path() {
        let pins = fixture().pins;
        let (outcome, steps) = resolve("android-test", PipelineKind::Platforms);
        outcome.unwrap();
        assert_eq!(
            steps
                .iter()
                .map(|step| (step.program.as_str(), step.args.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "<require os>",
                    ["macos", "linux"].map(str::to_owned).to_vec()
                ),
                (
                    "<require tools>",
                    [
                        "cargo",
                        "curl",
                        "ffmpeg",
                        "java",
                        "just",
                        "make",
                        "pkg-config",
                        "tar"
                    ]
                    .map(str::to_owned)
                    .to_vec()
                ),
                (
                    "rustup",
                    [
                        "component",
                        "list",
                        "--installed",
                        "--toolchain",
                        pins.nightly_toolchain.as_str()
                    ]
                    .map(str::to_owned)
                    .to_vec()
                ),
                (
                    "rustup",
                    [
                        "toolchain",
                        "install",
                        pins.nightly_toolchain.as_str(),
                        "--profile",
                        "minimal",
                        "--component",
                        "rustfmt",
                        "--component",
                        "clippy",
                        "--component",
                        "rust-src",
                        "--target",
                        "wasm32-unknown-unknown",
                        "--no-self-update",
                    ]
                    .map(str::to_owned)
                    .to_vec()
                ),
                (
                    "just",
                    ["platform", "android", "clippy"]
                        .map(str::to_owned)
                        .to_vec()
                ),
                (
                    "just",
                    vec![
                        "platform".to_owned(),
                        "android".to_owned(),
                        "test".to_owned(),
                        "--avd".to_owned(),
                        pins.android_avd
                    ]
                ),
            ]
        );
    }

    #[test]
    fn both_ci_executors_select_the_android_test_lane() {
        let github = fs::read_to_string(
            crate::testing::workspace::root().join(".github/workflows/android.yml"),
        )
        .unwrap();
        let gitlab =
            fs::read_to_string(crate::testing::workspace::root().join(".gitlab/ci/android.yml"))
                .unwrap();
        assert!(github.contains("run: just ci lane android-test --kind platforms"));
        let ci =
            fs::read_to_string(crate::testing::workspace::root().join(".github/workflows/ci.yml"))
                .unwrap();
        assert!(ci.contains("' android-test '"));
        assert!(ci.contains("uses: ./.github/workflows/android.yml"));
        assert!(gitlab.contains("- just ci run android-test"));
        assert!(gitlab.contains("- .ci-artifacts/junit/android-test.xml"));
    }

    #[test]
    fn the_benchmark_preflight_workflow_passes_data_only_in_the_lane_environment() {
        let workflows = crate::testing::workspace::root().join(".github/workflows");
        let dispatch = fs::read_to_string(workflows.join("dispatch.yml")).unwrap();
        let run = fs::read_to_string(workflows.join("run.yml")).unwrap();
        let lane = fs::read_to_string(workflows.join("lane.yml")).unwrap();
        let path = "inputs.bench_preflight";
        assert!(dispatch.contains("&& '-preflight' || ''"));
        assert!(
            dispatch.contains("cancel-in-progress: ${{ (inputs.bench_preflight || '') == '' }}")
        );
        let (_, deep) = dispatch.split_once("\n  deep:\n").unwrap();
        assert_eq!(
            deep.matches("bench_preflight: ${{ inputs.bench_preflight || '' }}")
                .count(),
            1
        );
        let (main, dependent) = run.split_once("\n  dependent:\n").unwrap();
        assert!(main.contains("bench_preflight: ${{ inputs.bench_preflight }}"));
        assert!(!dependent.contains(path));
        let (_, step) = lane.split_once("- name: Run the lane\n").unwrap();
        let (environment, shell) = step.split_once("        run: |\n").unwrap();
        assert!(environment.contains("BENCH_PREFLIGHT: ${{ inputs.bench_preflight }}"));
        assert_eq!(lane.matches(path).count(), 1);
        assert!(!shell.contains(path));
        assert!(shell.contains(r#"if [ -n "$BENCH_TARGET" ] && [ -z "$BENCH_PREFLIGHT" ]; then export RUN_BENCHMARKS=1; fi"#));
    }

    /// Windows runs no `ci lane`: its guest keeps one build directory, and a
    /// called workflow inherits no environment from its caller, so the workflow
    /// names it. Left unset, the job builds in the checkout, which
    /// `actions/checkout` wipes every run, and recompiles the workspace.
    #[test]
    fn the_windows_workflow_names_the_build_directory_it_keeps() {
        let text = fs::read_to_string(
            crate::testing::workspace::root().join(".github/workflows/windows.yml"),
        )
        .unwrap();
        assert!(
            text.contains(r"CARGO_TARGET_DIR: C:\kithara-ci\target"),
            "windows.yml builds in the checkout, which every run wipes"
        );
    }

    #[test]
    fn apple_suite_scope() {
        for kind in [
            PipelineKind::MergeRequest,
            PipelineKind::Quarantine,
            PipelineKind::Main,
            PipelineKind::Platforms,
            PipelineKind::Nightly,
            PipelineKind::Release,
        ] {
            let (args, _) = gate("apple-test", kind);
            assert_eq!(
                args,
                [
                    "test",
                    "run",
                    "--lane=apple",
                    "--platform=apple",
                    "--features=kithara-app/system-log",
                    "--flash=on",
                    "--no-block=on",
                    "--profile",
                    "ci",
                ]
            );
            let (outcome, steps) = resolve("apple-test", kind);
            outcome.unwrap();
            let just_steps: Vec<_> = steps.iter().filter(|step| step.program == "just").collect();
            assert_eq!(just_steps.len(), 2);
            assert_eq!(just_steps[1].args, ["test", "run", "--lane=apple-doc"]);
        }
        for kind in [
            PipelineKind::Main,
            PipelineKind::Platforms,
            PipelineKind::Nightly,
            PipelineKind::Release,
        ] {
            let (args, _) = gate("apple-test-flash-off", kind);
            assert_eq!(
                args,
                [
                    "test",
                    "run",
                    "--lane=apple",
                    "--platform=apple",
                    "--flash=off",
                    "--profile",
                    "ci",
                ]
            );
        }
    }

    /// Branch pushes and draft pull requests are not judged in full. The Mac
    /// host ran the whole Apple suite for each one. A draft runs the gate
    /// command over the draft scope.
    #[test]
    fn a_branch_runs_the_apple_gate_over_the_draft_scope() {
        let (args, _) = gate("apple-test", PipelineKind::Branch);

        assert_eq!(
            args,
            [
                "test",
                "run",
                "--draft",
                "--lane=apple",
                "--platform=apple",
                "--selection-output=.ci-artifacts/junit/apple-test.selection.json",
                "--features=kithara-app/system-log",
                "--flash=on",
                "--no-block=on",
                "--profile",
                "ci"
            ]
        );
    }

    #[test]
    fn weekly_pipelines_do_not_claim_to_run_the_apple_suite() {
        let (outcome, _) = resolve("apple-test", PipelineKind::Weekly);

        assert_eq!(
            outcome.unwrap_err(),
            "weekly pipelines do not run the Apple suite"
        );
    }

    /// Saying a lane does not run on this pipeline answers a pipeline
    /// question. It needs no platform check, no tool lookup, and no version
    /// probe.
    #[test]
    fn a_refused_kind_asks_the_machine_for_nothing() {
        let (_, steps) = resolve("apple-test", PipelineKind::Weekly);

        assert_eq!(steps, Vec::new());
    }

    #[test]
    fn apple_lint_scope() {
        for kind in [
            PipelineKind::Branch,
            PipelineKind::MergeRequest,
            PipelineKind::Quarantine,
            PipelineKind::Main,
            PipelineKind::Platforms,
            PipelineKind::Nightly,
            PipelineKind::Release,
        ] {
            let (args, label) = gate("apple-lint", kind);
            assert_eq!(
                args,
                [
                    "check",
                    "clippy",
                    "--lane=apple",
                    "--apple-cfg",
                    "--features=kithara-integration-tests/analysis,kithara-app/system-log",
                ]
            );
            assert_eq!(label, "Apple Clippy gate");
        }
        for kind in [
            PipelineKind::Main,
            PipelineKind::Platforms,
            PipelineKind::Nightly,
        ] {
            assert_eq!(
                gate("apple-msrv", kind).0,
                ["check", "workspace", "--lane=apple"]
            );
        }
    }

    #[test]
    fn apple_test_utils_is_retired() {
        assert!(Lane::parse("apple-test-utils", &declared_lanes()).is_err());
    }

    /// The conversion runs off what a simulator run leaves behind, so a
    /// checkout without a result bundle asks `xcresulttool` for nothing.
    #[test]
    fn a_checkout_without_a_result_bundle_converts_nothing() {
        let (outcome, steps) = resolve("apple-ios-test", PipelineKind::Main);

        assert_eq!(outcome, Ok(()));
        assert!(
            steps
                .iter()
                .all(|step| step.args.first().is_none_or(|tool| tool != "xcresulttool"))
        );
    }

    #[test]
    fn a_checkout_with_a_result_bundle_converts_ios_results() {
        let checkout = checkout_with_apple_artifacts();
        let root = checkout.path();
        let ci_config = fixture();
        let project = kithara_devtools::common::project::ProjectConfig::load(
            &crate::testing::workspace::root(),
        )
        .expect("the project config loads");
        let recording = executor_replies(&project.tools).with_reply(
            &[project.tools.program("xcrun"), "xcresulttool"],
            include_str!("../../tests/fixtures/xcresult-tests.json"),
        );
        let process =
            Process::recording(root, recording).with_toolchain(&ci_config.pins.stable_toolchain);

        let outcome = command_lane(
            &Lane::AppleIosTest,
            PipelineKind::Main,
            &process,
            &ci_config,
            &project,
            &root.join("target/swiftpm"),
            &BTreeMap::new(),
        );

        assert!(outcome.is_ok(), "{outcome:?}");
        let steps = process.recorded().expect("a recording process records");
        let xcrun = project.tools.program("xcrun");
        assert!(steps.steps().iter().any(|step| {
            step.program == xcrun && step.args.first().map(String::as_str) == Some("xcresulttool")
        }));
    }

    fn assert_lane_steps_pinned(
        name: &str,
        kind_name: &str,
        steps: &[Step],
        ci_config: &CiConfig,
        tools: &ToolsConfig,
    ) {
        let is_msrv_lane = matches!(name, "apple-msrv" | "linux-msrv");
        let just_program = tools.program("just");
        let xcodebuild_program = tools.program("xcodebuild");
        let mut has_command_step = false;
        let mut has_msrv_check_step = false;
        for step in steps {
            if step.program.starts_with("<require ") {
                continue;
            }
            let toolchain = step.env.get("RUSTUP_TOOLCHAIN");
            let is_nightly_query = step.label == "list installed Rust components";
            let is_nightly_install = step.label == "complete the pinned nightly toolchain";
            if step.program == "rustup" && (is_nightly_query || is_nightly_install) {
                assert_eq!(toolchain, Some(&ci_config.pins.stable_toolchain));
                let pin = ci_config.pins.nightly_toolchain.as_str();
                let expected = if is_nightly_query {
                    vec!["component", "list", "--installed", "--toolchain", pin]
                } else {
                    vec![
                        "toolchain",
                        "install",
                        pin,
                        "--profile",
                        "minimal",
                        "--component",
                        "rustfmt",
                        "--component",
                        "clippy",
                        "--component",
                        "rust-src",
                        "--target",
                        "wasm32-unknown-unknown",
                        "--no-self-update",
                    ]
                };
                assert_eq!(
                    step.args.iter().map(String::as_str).collect::<Vec<_>>(),
                    expected,
                    "{name} / {kind_name}: nightly preparation must use the exact pinned command"
                );
            } else {
                has_command_step = true;
                let is_apple_prereq = name == "apple-msrv" && step.program == xcodebuild_program;
                let is_just_check = step.program == just_program
                    && step.args.first().map(String::as_str) == Some("check");
                let expected_toolchain = if is_msrv_lane && !is_apple_prereq {
                    if is_just_check {
                        has_msrv_check_step = true;
                    }
                    &ci_config.pins.msrv_toolchain
                } else {
                    &ci_config.pins.stable_toolchain
                };
                assert_eq!(
                    toolchain,
                    Some(expected_toolchain),
                    "{name} / {kind_name}: {} has unexpected toolchain pin",
                    step.label
                );
            }
            for arg in &step.args {
                assert!(
                    !arg.contains(consts::ROOT_PLACEHOLDER) && !arg.contains(consts::PIN_PREFIX),
                    "{name} / {kind_name}: unexpanded placeholder in arg `{arg}`"
                );
            }
            for (key, value) in &step.env {
                assert!(
                    !value.contains(consts::ROOT_PLACEHOLDER)
                        && !value.contains(consts::PIN_PREFIX),
                    "{name} / {kind_name}: unexpanded placeholder in {key}=`{value}`"
                );
            }
        }
        assert!(
            has_command_step,
            "{name} / {kind_name}: expected at least one command step"
        );
        if is_msrv_lane {
            assert!(
                has_msrv_check_step,
                "{name} / {kind_name}: expected at least one MSRV `just check` step"
            );
        }
    }

    #[test]
    fn every_command_lane_resolves_cleanly_with_its_toolchain_pin() {
        let ci_config = fixture();
        let ext = KitharaExt::load(&crate::testing::workspace::root())
            .expect("the project config parses");
        let project = kithara_devtools::common::project::ProjectConfig::load(
            &crate::testing::workspace::root(),
        )
        .expect("the project config loads");
        let checkout = checkout_with_apple_artifacts();
        let root = checkout.path();

        for name in every_lane() {
            let lane = Lane::parse(&name, &ext.ci.lanes).expect("every lane parses");
            let is_non_command_residual = matches!(
                lane,
                Lane::ReleaseXcframework
                    | Lane::ReleaseDocs
                    | Lane::ReleaseWasm
                    | Lane::ReleaseAndroid
                    | Lane::ReleasePublish
                    | Lane::Verdict
            );
            for kind in PipelineKind::value_variants() {
                let kind_name = kind
                    .to_possible_value()
                    .expect("every kind has a name")
                    .get_name()
                    .to_owned();
                let recording = executor_replies(&project.tools).with_reply(
                    &[project.tools.program("xcrun"), "xcresulttool"],
                    include_str!("../../tests/fixtures/xcresult-tests.json"),
                );
                let process = Process::recording(root, recording)
                    .with_toolchain(&ci_config.pins.stable_toolchain);
                let outcome = command_lane(
                    &lane,
                    *kind,
                    &process,
                    &ci_config,
                    &project,
                    &root.join("target/swiftpm"),
                    &ext.ci.lanes,
                );
                let recorded = process.recorded().expect("a recording process records");
                let steps = recorded.steps();

                if is_non_command_residual {
                    assert!(
                        outcome.is_err(),
                        "{name} / {kind_name} should not resolve as a command lane"
                    );
                    assert!(steps.is_empty(), "{name} / {kind_name} recorded steps");
                    continue;
                }
                if let Some(reason) = ext
                    .ci
                    .lanes
                    .get(&name)
                    .and_then(|declared| declared.kinds_refused.get(&kind_name))
                {
                    let error = outcome
                        .expect_err("refused pipeline kind must fail")
                        .to_string();
                    assert!(
                        error.contains(reason),
                        "{name} / {kind_name}: `{error}` does not contain `{reason}`"
                    );
                    assert!(steps.is_empty(), "{name} / {kind_name} recorded steps");
                    continue;
                }
                assert!(outcome.is_ok(), "{name} / {kind_name}: {outcome:?}");
                assert_lane_steps_pinned(&name, &kind_name, steps, &ci_config, &project.tools);
            }
        }
    }

    /// Lane names cross a language boundary: the enum is Rust, the schedule is
    /// pipeline YAML, and nothing but this test connects them. Renaming a lane
    /// without renaming its job used to fail in CI, on the runner, minutes in.
    fn scheduled_lanes() -> BTreeSet<String> {
        let directory = crate::testing::workspace::root().join(".gitlab/ci");
        let mut lanes = BTreeSet::new();
        for entry in fs::read_dir(&directory).expect("pipeline directory is readable") {
            let path = entry.expect("pipeline entry is readable").path();
            let text = fs::read_to_string(&path).expect("pipeline file is UTF-8");
            for invocation in ["ci run ", "ci lane "] {
                lanes.extend(
                    text.split(invocation)
                        .skip(1)
                        .filter_map(|rest| rest.split_whitespace().next())
                        .map(str::to_string),
                );
            }
        }
        lanes
    }

    #[test]
    fn a_named_ci_job_checks_the_remote_before_dispatch() {
        for readonly in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let bin = directory.path().join("bin");
            crate::testing::install_double(&bin, "sccache");
            crate::testing::install_double(&bin, "kache");
            let trace = directory.path().join("trace");
            let stats = serde_json::json!({
                "remote": "s3://fixture/kache",
                "daemon_connected": true,
                "daemon_remote_readonly": readonly,
                "local_hits": 0,
                "remote_hits": 0,
                "prefetch_hits": 0,
                "misses": 0,
            });
            let mut process = Process::new(
                directory.path(),
                BTreeMap::from([
                    (OsString::from("PATH"), bin.into_os_string()),
                    (OsString::from("CI_JOB_ID"), OsString::from("42")),
                    (
                        OsString::from("KACHE_RUNTIME_DIR"),
                        directory.path().join("kache/runtime").into_os_string(),
                    ),
                    (OsString::from("GITHUB_RUN_ID"), OsString::new()),
                    (OsString::from("KITHARA_TEST_RULES"), OsString::new()),
                    (
                        OsString::from("KITHARA_TEST_STDOUT"),
                        stats.to_string().into(),
                    ),
                    (
                        OsString::from("KITHARA_TEST_TRACE"),
                        trace.clone().into_os_string(),
                    ),
                ]),
            );
            let kache = KacheJob::prepare(&directory.path().join("kache"), None).unwrap();
            let outcome = journalled(&mut process, "recorded", |process| {
                execute_lane(
                    process,
                    &ToolsConfig::default(),
                    Some(&kache),
                    "recorded",
                    || {
                        let mut events = fs::read_to_string(&trace)?;
                        events.push_str("lane\n");
                        fs::write(&trace, events)?;
                        Ok(())
                    },
                )
            });
            assert_eq!(outcome.is_ok(), !readonly, "{outcome:?}");
            let events = fs::read_to_string(trace).unwrap();
            if readonly {
                assert!(!events.lines().any(|line| line == "lane"));
            } else {
                assert!(events.contains("daemon start\nlane\n"), "{events}");
            }
        }
    }

    #[test]
    fn sccache_lifecycle_precedes_real_lane_dispatch() {
        const READY: &str = "--stop-server\n--start-server\nlane\ndaemon start\n--show-stats\nstats --full --json\nexplain --json\ndaemon stop\n";

        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        crate::testing::install_double(&bin, "sccache");
        crate::testing::install_double(&bin, "kache");
        let trace = directory.path().join("trace");

        let kache = KacheJob::prepare(&directory.path().join("kache"), None).unwrap();

        for (scenario, uses_kache, expected_trace) in [
            ("success", true, READY),
            ("already-stopped", true, READY),
            // What kache did not upload is lost to the next job, not to this
            // one: the lane's own outcome stands.
            ("daemon-stop-failure", true, READY),
            ("lane-failure", true, READY),
            ("report-failure", true, READY),
            ("stats-failure", true, READY),
            (
                "stop-failure",
                true,
                "--stop-server\ndaemon start\n--show-stats\nstats --full --json\nexplain --json\ndaemon stop\n",
            ),
            (
                "start-failure",
                true,
                "--stop-server\n--start-server\ndaemon start\n--show-stats\nstats --full --json\nexplain --json\ndaemon stop\n",
            ),
            ("success", false, "lane\n"),
        ] {
            let _ = fs::remove_file(&trace);
            let artifacts = directory.path().join(".ci-artifacts");
            let _ = fs::remove_dir_all(&artifacts);
            if scenario == "report-failure" {
                fs::write(&artifacts, "prevent evidence creation").unwrap();
            }
            let mut vars = BTreeMap::from([
                (OsString::from("CI_JOB_ID"), OsString::new()),
                (OsString::from("GITHUB_RUN_ID"), OsString::new()),
                (
                    OsString::from("KACHE_RUNTIME_DIR"),
                    directory.path().join("kache/runtime").into_os_string(),
                ),
                (OsString::from("PATH"), bin.clone().into_os_string()),
                (
                    OsString::from("KITHARA_TEST_SCENARIO"),
                    OsString::from(scenario),
                ),
                (
                    OsString::from("KITHARA_TEST_TRACE"),
                    trace.clone().into_os_string(),
                ),
                (
                    OsString::from("KITHARA_TEST_RULES"),
                    OsString::from(
                        "sccache:--stop-server:stop-failure=7,\
                         sccache:--start-server:start-failure=8,\
                         sccache:--stop-server:already-stopped=2,\
                         kache:daemon:daemon-stop-failure=1,\
                         kache:stats:stats-failure=9,\
                         kache:explain:stats-failure=9",
                    ),
                ),
            ]);
            if scenario == "already-stopped" {
                let refused = consts::SCCACHE_MISSING_UDS_CODE
                    .or(consts::CONNECTION_REFUSED_CODE)
                    .expect("this platform names an error code for a server that is not listening");
                vars.insert(
                    OsString::from("KITHARA_TEST_STDOUT"),
                    OsString::from("Stopping sccache server...\n"),
                );
                vars.insert(
                    OsString::from("KITHARA_TEST_STDERR"),
                    OsString::from(format!(
                        "sccache: error: couldn't connect to server\n\
                         sccache: caused by: no server was listening {refused}\n"
                    )),
                );
            }
            let mut process = Process::new(directory.path(), vars);

            let outcome = journalled(&mut process, "recorded", |process| {
                execute_lane(
                    process,
                    &ToolsConfig::default(),
                    uses_kache.then_some(&kache),
                    "recorded",
                    || {
                        let mut sequence = fs::read_to_string(&trace).unwrap_or_default();
                        sequence.push_str("lane\n");
                        fs::write(&trace, sequence)?;
                        if matches!(scenario, "lane-failure" | "report-failure") {
                            anyhow::bail!("original lane failure");
                        }
                        Ok(())
                    },
                )
            });

            let succeeds = matches!(
                scenario,
                "success" | "already-stopped" | "daemon-stop-failure" | "stats-failure"
            );
            assert_eq!(outcome.is_ok(), succeeds, "{scenario}: {outcome:?}");
            if matches!(scenario, "lane-failure" | "report-failure") {
                assert_eq!(outcome.unwrap_err().to_string(), "original lane failure");
            }
            if scenario == "report-failure" {
                fs::remove_file(&artifacts).unwrap();
            } else {
                assert_eq!(
                    evidence::report_path(&process, "recorded")
                        .unwrap()
                        .is_file(),
                    uses_kache
                );
            }
            assert_eq!(
                fs::read_to_string(&trace).unwrap(),
                expected_trace,
                "{scenario}"
            );
        }
    }

    #[test]
    fn gitlab_setup_leaves_the_lane_target_path_unclaimed() {
        let root = crate::testing::workspace::root();
        let common = fs::read_to_string(root.join(".gitlab/ci/common.yml"))
            .expect("the shared pipeline definition is readable");

        assert!(!common.contains("target/xtask-self-cache"));
        assert!(!common.contains("before_script:"));
    }

    #[test]
    fn verdict_uses_the_linux_cache_group() {
        assert_eq!(Lane::Verdict.cache_group(), CacheGroup::Linux);
    }

    #[test]
    fn manual_platform_dispatch_has_its_own_pipeline_kind() {
        let root = crate::testing::workspace::root();
        let pipeline = fs::read_to_string(root.join(".gitlab-ci.yml"))
            .expect("the parent pipeline definition is readable");
        let (_, after_platforms) = pipeline
            .split_once("dispatch:platforms:")
            .expect("the platform dispatcher exists");
        let (platforms, _) = after_platforms
            .split_once("dispatch:main:")
            .expect("the main dispatcher follows the platform dispatcher");

        assert!(platforms.contains("KITHARA_PIPELINE_KIND: platforms"));
        assert!(!platforms.contains("KITHARA_PIPELINE_KIND: main"));
    }

    #[test]
    fn platform_runs_schedule_verification_and_integration_lanes() {
        let root = crate::testing::workspace::root();
        let common = fs::read_to_string(root.join(".gitlab/ci/common.yml"))
            .expect("the shared pipeline definition is readable");

        for (name, next) in [
            (".rules-verify:", ".rules-integration:"),
            (".rules-integration:", ".rules-verify-and-branch:"),
        ] {
            let (_, after_rules) = common.split_once(name).expect("the rule set exists");
            let (rules, _) = after_rules
                .split_once(next)
                .expect("the next rule set exists");
            assert!(
                rules.contains("$KITHARA_PIPELINE_KIND == \"platforms\""),
                "{name} does not schedule a platform run"
            );
        }
    }

    /// The iOS simulator suite runs on one Mac mini and nowhere else, so no
    /// other lane answers for that surface. A `.judged` lane only reports.
    /// Without the quarantine kind, a rule set skips imported pull requests,
    /// letting an iOS regression merge. A branch push or a draft pull request
    /// is not judged in full and skips it.
    #[test]
    fn the_ios_suite_blocks_every_pipeline_that_judges_a_change() {
        let root = crate::testing::workspace::root();
        let apple = fs::read_to_string(root.join(".gitlab/ci/apple.yml"))
            .expect("the Apple pipeline definition is readable");
        let (_, after_ios_test) = apple
            .split_once("apple:ios-test:")
            .expect("the iOS test job exists");
        let ios_test = after_ios_test
            .split_once("\napple:")
            .map_or(after_ios_test, |(job, _)| job);

        assert!(
            !ios_test.contains(".judged"),
            "the iOS suite reports instead of blocking"
        );
        assert!(
            ios_test.contains("- .rules-verify\n"),
            "the iOS suite must take the rule set of the pipelines that judge a change"
        );

        let common = fs::read_to_string(root.join(".gitlab/ci/common.yml"))
            .expect("the shared pipeline definition is readable");
        let (_, after_verify) = common
            .split_once(".rules-verify:")
            .expect("the verify rule set exists");
        let verify = after_verify
            .split_once("\n.")
            .map_or(after_verify, |(rules, _)| rules);
        assert!(
            verify.contains("- !reference [.verify-kinds, rules]\n"),
            "the rule set the iOS suite takes does not carry the verifying kinds"
        );
        let (_, after_kinds) = common
            .split_once(".verify-kinds:")
            .expect("the verifying kinds exist");
        let kinds = after_kinds
            .split_once("\n.")
            .map_or(after_kinds, |(rules, _)| rules);
        assert!(
            kinds.contains("$KITHARA_PIPELINE_KIND == \"quarantine\""),
            "the rule set the iOS suite takes does not carry the quarantine kind"
        );
    }

    #[test]
    fn ci_junit_paths_match_their_producers() {
        let root = crate::testing::workspace::root();
        let nextest: toml::Value = toml::from_str(
            &fs::read_to_string(root.join(".config/nextest.toml"))
                .expect("nextest configuration is readable"),
        )
        .expect("nextest configuration is TOML");
        for profile in ["ci", "ios"] {
            assert_eq!(
                nextest["profile"][profile]["junit"]["path"].as_str(),
                Some("junit.xml")
            );
        }

        let mut reports = Vec::new();
        for name in ["apple.yml", "windows.yml"] {
            let pipeline = fs::read_to_string(root.join(".gitlab/ci").join(name))
                .expect("pipeline definition is readable");
            let pipeline: serde_yaml_ng::Value =
                serde_yaml_ng::from_str(&pipeline).expect("pipeline definition is YAML");
            for job in pipeline
                .as_mapping()
                .expect("pipeline is a mapping")
                .values()
            {
                let junit = &job["artifacts"]["reports"]["junit"];
                if let Some(report) = junit.as_str() {
                    reports.push(report.to_owned());
                } else if let Some(paths) = junit.as_sequence() {
                    reports.extend(
                        paths.iter().map(|report| {
                            report.as_str().expect("JUnit path is a string").to_owned()
                        }),
                    );
                }
            }
        }
        assert!(
            !reports.is_empty(),
            "the pipeline declares no JUnit reports"
        );
        reports.sort();
        assert_eq!(
            reports,
            [
                ".ci-artifacts/junit/apple-ios-test-rust.xml",
                ".ci-artifacts/junit/apple-ios-test.xml",
                ".ci-artifacts/junit/apple-net-units.xml",
                ".ci-artifacts/junit/apple-swift-test-lifecycle.xml",
                ".ci-artifacts/junit/apple-swift-test.xml",
                ".ci-artifacts/junit/apple-test-flash-off.xml",
                ".ci-artifacts/junit/apple-test.xml",
                "target/nextest/ci/junit.xml",
            ]
        );
    }

    #[test]
    fn sccache_connection_refusal_is_an_already_stopped_state() {
        let Some(os_error) = consts::CONNECTION_REFUSED_CODE else {
            return;
        };
        let stderr = format!(
            "sccache: error: couldn't connect to server\n\
             sccache: caused by: operating system refused the connection {os_error}"
        );

        assert!(sccache_server_is_stopped(
            Some(consts::SCCACHE_COMMAND_ERROR),
            b"Stopping sccache server...\n",
            stderr.as_bytes(),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_sccache_uds_is_an_already_stopped_state() {
        assert!(sccache_server_is_stopped(
            Some(consts::SCCACHE_COMMAND_ERROR),
            b"Stopping sccache server...\n",
            b"sccache: error: couldn't connect to server\n\
              sccache: caused by: No such file or directory (os error 2)",
        ));
    }

    #[test]
    fn sccache_rejects_another_platforms_connection_error() {
        let Some(expected) = consts::CONNECTION_REFUSED_CODE else {
            return;
        };
        for os_error in ["(os error 61)", "(os error 111)", "(os error 10061)"] {
            if os_error == expected {
                continue;
            }
            let stderr = format!(
                "sccache: error: couldn't connect to server\n\
                 sccache: caused by: connection failed {os_error}"
            );
            assert!(!sccache_server_is_stopped(
                Some(consts::SCCACHE_COMMAND_ERROR),
                b"Stopping sccache server...\n",
                stderr.as_bytes(),
            ));
        }
    }

    #[test]
    fn sccache_does_not_hide_other_exit_two_failures() {
        const UNRELATED_EXIT_CODE: i32 = 7;
        let Some(os_error) = consts::CONNECTION_REFUSED_CODE else {
            return;
        };
        let refusal = format!(
            "sccache: error: couldn't connect to server\n\
             sccache: caused by: connection failed {os_error}"
        );

        assert!(!sccache_server_is_stopped(
            Some(UNRELATED_EXIT_CODE),
            b"Stopping sccache server...\n",
            refusal.as_bytes(),
        ));
        assert!(!sccache_server_is_stopped(
            Some(consts::SCCACHE_COMMAND_ERROR),
            b"Unexpected command output\n",
            refusal.as_bytes(),
        ));
        let missing_header = format!("sccache: error: configuration is invalid {os_error}");
        assert!(!sccache_server_is_stopped(
            Some(consts::SCCACHE_COMMAND_ERROR),
            b"Stopping sccache server...\n",
            missing_header.as_bytes(),
        ));
        assert!(!sccache_server_is_stopped(
            Some(consts::SCCACHE_COMMAND_ERROR),
            b"Stopping sccache server...\n",
            b"sccache: error: couldn't connect to server\n\
              sccache: caused by: connection failed without an operating-system code",
        ));
    }

    /// The lane name is no longer a Rust type, so validation moved from clap
    /// to `Lane::parse`. It runs before touching the executor and lists the
    /// valid names.
    #[test]
    fn an_unknown_lane_fails_with_the_names_it_could_have_been() {
        assert!(Cli::try_parse_from(["xtask", "ci", "run", "apple-lint"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "xtask",
                "ci",
                "run",
                "linux-test-simulated-clock",
                "--kind",
                "quarantine"
            ])
            .is_ok()
        );

        let lanes = declared_lanes();
        assert!(Lane::parse("linux-test-simulated-clock", &lanes).is_ok());
        assert!(Lane::parse("verdict", &lanes).is_ok());
        let error = Lane::parse("apple", &lanes).unwrap_err().to_string();
        assert!(error.starts_with("`apple` is not a CI lane"), "{error}");
        assert!(error.contains("apple-lint"), "{error}");
    }

    #[test]
    fn lanes_lease_the_cache_of_the_executor_they_run_on() {
        let lanes = declared_lanes();

        assert_eq!(Lane::ReleaseXcframework.cache_group(), CacheGroup::Macos);
        assert_eq!(Lane::ReleaseAndroid.cache_group(), CacheGroup::Host);
        assert_eq!(
            Lane::parse("web-firefox", &lanes).unwrap().cache_group(),
            CacheGroup::Linux
        );
        assert_eq!(
            Lane::parse("windows-x64-build", &lanes)
                .unwrap()
                .cache_group(),
            CacheGroup::Windows
        );
    }

    fn declared_lanes() -> BTreeMap<String, CiLaneConfig> {
        let root = crate::testing::workspace::root();
        KitharaExt::load(&root)
            .expect("the project config parses")
            .ci
            .lanes
    }

    /// Every lane this repository has, under the name a pipeline schedules it
    /// by: the ones that are still Rust, and the ones that are configuration.
    fn every_lane() -> Vec<String> {
        let mut names: Vec<String> = Lane::RESIDUAL
            .iter()
            .map(|lane| lane.name().to_owned())
            .collect();
        names.extend(declared_lanes().keys().cloned());
        names.sort();
        names
    }

    #[test]
    fn a_pipeline_job_only_ever_runs_a_declared_lane() {
        let lanes = declared_lanes();
        for name in scheduled_lanes() {
            assert!(
                Lane::parse(&name, &lanes).is_ok(),
                "a pipeline job runs `{name}`, which is not a CI lane"
            );
        }
    }

    /// `kinds_gitlab` is GitLab's membership and `kinds_github` is GitHub's, so a
    /// lane claiming a pipeline kind here is claiming a GitLab job runs it.
    #[test]
    fn a_lane_that_claims_a_pipeline_kind_has_a_pipeline_job() {
        let scheduled = scheduled_lanes();
        for (name, lane) in declared_lanes() {
            if lane.kinds_gitlab.is_empty() {
                continue;
            }
            assert!(
                scheduled.contains(&name),
                "the {name} lane claims {:?}, but no pipeline job runs it",
                lane.kinds_gitlab
            );
        }
    }

    /// The remaining Rust lanes are GitLab's by construction. This test covers
    /// only declared lanes: each belongs to a fleet or to the list above.
    #[test]
    fn every_declared_lane_is_claimed_by_a_fleet_or_named_as_by_name_only() {
        let scheduled = scheduled_lanes();
        for (name, lane) in declared_lanes() {
            assert!(
                scheduled.contains(&name)
                    || !lane.kinds_github.is_empty()
                    || consts::BY_NAME_ONLY.contains(&name.as_str()),
                "nothing reaches the {name} lane: no pipeline job runs it, it claims no \
                 GitHub pipeline kind, and it is not named as reachable by name alone"
            );
        }
    }

    /// A checkout declaring a `web` lane with a Chromium report wanted on
    /// failure, whose one step writes both logs and fails.
    #[cfg(unix)]
    fn report_lane(root: &Path) -> (kithara_devtools::Ctx, KitharaExt, Lane) {
        crate::ci::build_dir::fixture::git(root, &["init", "-q"]);
        let os = env::consts::OS;
        let ctx = kithara_devtools::Ctx::new(
            root.to_path_buf(),
            toml::from_str(&format!(
                r#"
[ext.ci]
pins = "ci-pins.toml"

[ext.ci.lanes.web]
artifact = {{ name = "web-chromium-driver", report = "chromium", when = "failure" }}
cache_group = "host"
label = "fixture"
os = "{os}"
program = "sh"
role = "gate"
timeout_minutes = 1

[[ext.ci.lanes.web.steps]]
label = "run"
args = ['-c', 'echo driver > "$(eval "set -- $CHROMEDRIVER_ARGS"; echo "$2" | cut -d= -f2-)"; echo net > "$KITHARA_WEB_NETLOG_DIR/web_observer.jsonl"; exit 1']
"#
            ))
            .expect("parse the fixture lane"),
        );
        let ext = KitharaExt::from_ctx(&ctx).expect("parse the kithara extension");
        let lane = Lane::parse("web", &ext.ci.lanes).expect("the lane is declared");
        (ctx, ext, lane)
    }

    /// A run that ends without finishing its report, such as an unwinding run,
    /// removes nothing. Whatever its capture name points to by then need not
    /// be the capture.
    #[cfg(unix)]
    #[test]
    fn a_report_left_unfinished_removes_nothing_its_name_points_at() {
        let checkout = tempfile::tempdir().expect("create a checkout");
        let root = checkout.path();
        let (_ctx, ext, lane) = report_lane(root);
        let report = declared_report(&lane, &ext.ci.lanes, &Target::Named(None), root, &|_| None)
            .expect("a local run captures its report")
            .expect("the lane declares a report");
        let capture = fs::read_dir(root.join("target"))
            .expect("list the checkout's target")
            .next()
            .expect("the capture is made")
            .expect("read a target entry")
            .path();
        fs::remove_dir_all(&capture).expect("remove the capture");
        fs::create_dir(&capture).expect("put a foreign directory in its place");
        fs::write(capture.join("foreign"), "foreign").expect("write a foreign file");

        drop(report);

        assert_eq!(
            fs::read_to_string(capture.join("foreign")).expect("the foreign file stays"),
            "foreign"
        );
    }

    /// A named `ci run` with a Chromium report shares `ci lane`'s path owner.
    /// A local failed lane writes the report in the checkout's `target`, not
    /// `CARGO_TARGET_DIR`.
    #[cfg(unix)]
    #[test]
    fn a_named_run_of_a_report_lane_keeps_a_failed_report_in_the_checkout_target() {
        let checkout = tempfile::tempdir().expect("create a checkout");
        let root = checkout.path();
        let named = root.join("named");
        let (ctx, ext, lane) = report_lane(root);

        let report = declared_report(
            &lane,
            &ext.ci.lanes,
            &Target::Named(Some(named.clone())),
            root,
            &|_| None,
        )
        .expect("a named run captures its report")
        .expect("the lane declares a report");
        let process = Process::new(root, report.env().into_iter().collect());
        let outcome = command_lane(
            &lane,
            PipelineKind::Branch,
            &process,
            &fixture(),
            &ctx.config,
            &root.join("target/swiftpm"),
            &ext.ci.lanes,
        );
        report.finish(outcome.is_err());
        outcome.expect_err("the lane fails");

        assert!(!named.exists(), "the named directory holds no report");
        let captures = fs::read_dir(root.join("target"))
            .expect("list the checkout's target")
            .map(|entry| entry.expect("read a target entry").path())
            .collect::<Vec<_>>();
        assert_eq!(captures.len(), 1, "{captures:?}");
        assert_eq!(
            fs::read_to_string(captures[0].join("web-chromium.log")).unwrap(),
            "driver\n"
        );
        assert_eq!(
            fs::read_to_string(captures[0].join("web-chromium-netlog/web_observer.jsonl")).unwrap(),
            "net\n"
        );
    }
}
