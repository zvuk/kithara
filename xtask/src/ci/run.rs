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
    pub(crate) fn accepts(name: &str) -> bool {
        Self::value_variants()
            .iter()
            .any(|kind| kind.name() == name)
    }

    /// The lane catalog and `KITHARA_PIPELINE_KIND` use this name.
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

/// Run the lane's work, then say where its time went.
///
/// The summary prints whether the lane passed or failed. A lane that ran out
/// of its hour needs that breakdown most.
fn execute_lane(
    process: &Process,
    tools: &ToolsConfig,
    kache: Option<&KacheJob>,
    lane: &str,
    dispatch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    journalled(process, lane, || {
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
    })
}

/// Run a lane with cache evidence around it. Report where `xtask` came from
/// first, and step plus cache costs after the last step.
///
/// Both job entry points need this. `ci run` prepares the environment itself,
/// while `ci lane` receives one from the executor. Reporting from only one
/// would describe half the fleet.
pub(crate) fn journalled(
    process: &Process,
    lane: &str,
    dispatch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !process.is_recording() {
        evidence::clear(process, lane);
    }
    let (event, detail) = crate::self_cache::provenance();
    process.note_cache("xtask self-cache", event, detail);
    let result = dispatch();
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
    let environment = CiEnvironment::prepare(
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
    let report = declared_report(
        &lane,
        &ext.ci.lanes,
        environment.target(),
        &ctx.root,
        &process_var,
    )?;
    let mut vars = environment.vars();
    if let Some(report) = &report {
        vars.extend(report.env());
    }
    let process = Process::new(&ctx.root, vars).with_toolchain(&ci_config.pins.stable_toolchain);
    // sccache is a daemon, and a running one keeps the cache directory it was
    // started with - a client inherits the server's configuration, not its
    // own. An executor that outlives a job therefore carries the previous
    // job's cache location into this one, and a stale location that no longer
    // exists fails every compilation while reporting only that a C compiler
    // exited 254. Retire the server so it restarts with what this job asked
    // for; the cache on disk is untouched. Shared-host Unix sockets need one
    // explicit start before Cargo's parallel compilers can race to start it.
    let dispatch = || {
        execute_lane(
            &process,
            &ctx.config.tools,
            Some(environment.kache()),
            &args.lane,
            || match lane {
                Lane::ReleaseXcframework => super::release::xcframework(
                    &process,
                    ctx,
                    &ext,
                    &temp,
                    &args.package,
                    args.kind,
                ),
                Lane::ReleaseDocs => super::release::docs(&process, ctx, &ext),
                Lane::ReleaseWasm => super::release::wasm(&process, ctx, &ext),
                Lane::ReleaseAndroid => super::release::build_android(&process, ctx, &ext),
                Lane::ReleasePublish => super::release::publish(&process, ctx, &ext, &args.channel),
                Lane::Verdict => verdict::lane(&ctx.root, args.kind, &ext.ci, &ctx.config.test),
                ref lane => command_lane(
                    lane,
                    args.kind,
                    &process,
                    &ci_config,
                    &ctx.config,
                    &swiftpm_cache,
                    &ext.ci.lanes,
                ),
            },
        )
    };
    let outcome = verdict::produced_report(&args.lane).map_or_else(dispatch, |produced| {
        environment.report_target(&ctx.root).and_then(|target| {
            verdict::with_report(&ctx.root, &args.lane, &target.join(produced), dispatch)
        })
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
            super::lane::declared::run(process, declared, &ci_config.pins, tools, kind, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs};
    #[cfg(unix)]
    use std::{env, path::Path};

    use clap::Parser;
    use tempfile::TempDir;

    #[cfg(unix)]
    use super::declared_report;
    use super::{
        super::{config::fixture, process::Step},
        CompilerCache, Lane, PipelineKind, command_lane, compiler_cache_note, executor_replies,
        kache_note, sccache_server_is_stopped,
    };
    #[cfg(unix)]
    use crate::ci::build_dir::Target;
    use crate::{
        Cli,
        ci::process::Process,
        config::{CiLaneConfig, KitharaExt},
        consts,
    };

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

    fn declared_lanes() -> BTreeMap<String, CiLaneConfig> {
        let root = crate::testing::workspace::root();
        KitharaExt::load(&root)
            .expect("the project config parses")
            .ci
            .lanes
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
