use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::{Context, Result, bail};
use clap::Args;
use kithara_devtools_context::{
    Ctx,
    common::project::{ProjectConfig, TestCommandConfig, TestRunner},
    util::nightly_toolchain,
};

use super::{
    build_scope::{self, PlatformScan},
    draft::{DraftScope, PR_TESTS_ENV},
    inventory::{
        TestId, admit_expected, admit_expected_from_archive, list_selection,
        list_selection_from_archive,
    },
    package_build, readme,
    request::{TestRequest, archive_build_args, replay_runtime_args},
    resolve::{ResolvedLane, resolve, runner_passthrough},
    retried::Evidence,
    selection::{requested, select_lane, validate_config},
};

#[derive(Debug, Args)]
#[command(trailing_var_arg = true)]
pub struct TestArgs {
    /// Arguments for the configured test command:
    ///
    /// - `--lane=<configured-name>`, `--flash=true|false|on|off`, `--no-flash`.
    /// - `--loom=true|false|on|off`, `--no-loom`, `--no-block=true|false|on|off`.
    /// - `--load=true|false|on|off`, `--net-backend=<configured-name>`, `--narrow=<filterset>`.
    /// - `--execution-filter=<filterset>`, `--filter-origin=automatic|explicit`: keep Cargo targets.
    /// - `--platform=<configured-name>`: only tests declared for that platform.
    /// - `--draft`: required packages and the PR block. Cargo keeps native selection.
    /// - `--rest-of-draft`: the lane share left by a passed `--draft` run.
    /// - `--selection-output=<path>`: JSON lane names.
    /// - `--expected-tests=<path>`: UTF-8 TSV (binary ID, tab, test name per line).
    /// - `--archive-output=<path>` builds an archive; `--replay-archive=<path>` runs it.
    #[arg(value_name = "ARGS", allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

/// Run workspace tests according to `args`.
///
/// # Errors
///
/// Returns an error when request parsing, configuration resolution, or test execution fails.
pub fn run(args: &TestArgs, ctx: &Ctx, scan_platform: PlatformScan) -> Result<()> {
    let request = TestRequest::parse(&args.args)?;
    let root = &ctx.root;
    let test = &ctx.config.test;

    let block = env::var(PR_TESTS_ENV).ok();
    let replay = request
        .replay_archive
        .as_ref()
        .map(|path| rooted(root, path));
    let plan = plan(test, root, &request, block.as_deref())?.admit(
        test,
        root,
        &request,
        scan_platform,
        |lane| {
            if let Some(archive) = &replay {
                list_selection_from_archive(lane, &request.passthrough, root, archive)
            } else {
                list_selection(lane, &request.passthrough, root)
            }
        },
    )?;
    if let Some(output) = &request.selection_output {
        plan.write_selection(&root.join(output))?;
    }
    match plan {
        Plan::Lane(lane_name) => {
            if request.archive_output.is_some() {
                archive_lane(test, root, lane_name, &request, scan_platform)
            } else if replay.is_some() {
                replay_lane(test, root, lane_name, &request, scan_platform)
            } else {
                run_lane(test, root, lane_name, &request, scan_platform)
            }
        }
        Plan::NotRequired(lane_name) => {
            println!("{lane_name}: skipped: not required");
            Ok(())
        }
        Plan::Draft { lane, scope } => {
            if request.archive_output.is_some() {
                archive_lane(test, root, lane, &request, scan_platform)
            } else if replay.is_some() {
                replay_draft(test, root, lane, &scope, &request, scan_platform)
            } else {
                run_draft(test, root, lane, &scope, &request, scan_platform)
            }
        }
        Plan::Rest { lane, scope } => {
            let resolved = requested_lane_for_workspace(test, root, lane, &request, scan_platform)?;
            if request.archive_output.is_some() {
                archive_lane(test, root, lane, &request, scan_platform)
            } else if let Some(archive) = &replay {
                let mut command = rest_replay_command(resolved, &scope, &request, archive)?;
                execute(test, root, lane, &mut command)
            } else {
                let mut command = rest_command(resolved, &scope, &request)?;
                execute(test, root, lane, &mut command)
            }
        }
    }
}

pub(super) fn run_draft(
    test: &TestCommandConfig,
    root: &Path,
    lane: &str,
    scope: &DraftScope,
    request: &TestRequest,
    scan_platform: PlatformScan,
) -> Result<()> {
    let resolved = requested_lane_for_workspace(test, root, lane, request, scan_platform)?;
    let admitted = package_build::admit(resolved, scope, request, root)?;
    if matches!(&admitted.runner, TestRunner::Cargo(cargo) if cargo.doc) {
        return readme::run(test, root, &admitted);
    }
    let mut command = draft_command(admitted, scope, request)?;
    let _selenium_dist = if lane == "selenium-firefox" {
        prebuild_selenium_firefox(root, &mut command)?
    } else {
        None
    };
    execute(test, root, lane, &mut command)
}

/// Whether the test command given `args` runs any lane. A `--draft` run
/// of a lane holding none of draft scope `pr_tests` runs nothing.
///
/// # Errors
///
/// Fails when `args` are not a valid request, the test configuration is
/// invalid, or the draft scope cannot be read.
pub fn selects_any_lane(
    root: &Path,
    project: &ProjectConfig,
    args: &[String],
    pr_tests: Option<&str>,
) -> Result<bool> {
    let request = TestRequest::parse(args)?;
    Ok(match plan(&project.test, root, &request, pr_tests)? {
        Plan::NotRequired(_) => false,
        Plan::Lane(_) | Plan::Draft { .. } | Plan::Rest { .. } => true,
    })
}

/// The lanes a request runs.
enum Plan<'a> {
    /// One lane, whole.
    Lane(&'a str),
    /// One lane's share of the draft scope.
    Draft { lane: &'a str, scope: DraftScope },
    /// What the lane's share of the draft scope left of it.
    Rest { lane: &'a str, scope: DraftScope },
    /// A lane with nothing for this request to run.
    NotRequired(&'a str),
}

impl Plan<'_> {
    fn admit(
        self,
        test: &TestCommandConfig,
        root: &Path,
        request: &TestRequest,
        scan_platform: PlatformScan,
        mut list: impl FnMut(&ResolvedLane) -> Result<BTreeSet<TestId>>,
    ) -> Result<Self> {
        let lane = match &self {
            Self::NotRequired(_) => return Ok(self),
            Self::Lane(lane) | Self::Draft { lane, .. } | Self::Rest { lane, .. } => *lane,
        };
        let Some(prefix) = request
            .selection_output
            .as_deref()
            .and_then(Path::to_str)
            .and_then(|path| test.required_case_prefixes.get(path))
        else {
            return Ok(self);
        };
        let resolved = requested_lane_for_workspace(test, root, lane, request, scan_platform)?;
        let has_required_case =
            |cases: BTreeSet<TestId>| cases.iter().any(|(_, name)| name.starts_with(prefix));
        if !has_required_case(list(&resolved)?) {
            bail!("test lane `{lane}` has no compiled test cases starting with `{prefix}`");
        }
        let draft_runs_nothing = match &self {
            Self::Draft { scope, .. } | Self::Rest { scope, .. } => {
                scope.needs_inventory(request.narrow.as_deref())
                    && !has_required_case(list(&resolved.filtered(scope.filterset())?)?)
            }
            Self::Lane(_) | Self::NotRequired(_) => false,
        };
        Ok(match self {
            Self::Draft { .. } if draft_runs_nothing => Self::NotRequired(lane),
            Self::Rest { .. } if draft_runs_nothing => Self::Lane(lane),
            plan => plan,
        })
    }

    fn write_selection(&self, path: &Path) -> Result<()> {
        let lanes: Vec<&str> = match self {
            Self::Lane(lane) | Self::Draft { lane, .. } | Self::Rest { lane, .. } => vec![lane],
            Self::NotRequired(_) => Vec::new(),
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(path, serde_json::to_vec(&lanes)?)
            .with_context(|| format!("writing {}", path.display()))
    }
}

fn plan<'a>(
    test: &'a TestCommandConfig,
    root: &Path,
    request: &TestRequest,
    pr_tests: Option<&str>,
) -> Result<Plan<'a>> {
    validate_config(test)?;
    if let Some(platform) = &request.platform {
        platform_filter(test, platform)?;
    }
    let lane = select_lane(test, request)?;
    if !request.draft && !request.rest_of_draft {
        return Ok(Plan::Lane(lane));
    }
    let scope = DraftScope::load(test, root, pr_tests)?;
    let config = &test.lanes[lane];
    let nextest = matches!(&config.runner, TestRunner::Nextest(_));
    let held =
        scope.holds(&config.cargo) && (!nextest || scope.holds_narrow(request.narrow.as_deref()));
    Ok(match (request.draft, held, nextest) {
        (true, true, _) => Plan::Draft { lane, scope },
        (true, false, _) | (false, true, false) => Plan::NotRequired(lane),
        (false, false, _) => Plan::Lane(lane),
        (false, true, true) => Plan::Rest { lane, scope },
    })
}

/// Returns the receipt path and configured test lane for a test invocation.
///
/// # Errors
///
/// Fails on invalid arguments or an unknown test lane.
pub fn selection_receipt<'a>(
    test: &'a TestCommandConfig,
    args: &[String],
) -> Result<Option<(PathBuf, &'a str)>> {
    let request = TestRequest::parse(args)?;
    request
        .selection_output
        .as_ref()
        .map(|path| Ok((path.clone(), select_lane(test, &request)?)))
        .transpose()
}

/// Reports build time before the verdict, not after it. A red lane needs
/// build-time context, and an early return would skip printing it.
pub(super) fn run_lane(
    test: &TestCommandConfig,
    root: &Path,
    lane_name: &str,
    request: &TestRequest,
    scan_platform: PlatformScan,
) -> Result<()> {
    let lane = requested_lane_for_workspace(test, root, lane_name, request, scan_platform)?;
    if let Some(path) = &request.expected_tests {
        admit_expected(&lane, &request.passthrough, root, &root.join(path))?;
    }
    if matches!(&lane.runner, TestRunner::Cargo(cargo) if cargo.doc) {
        return readme::run(test, root, &lane);
    }
    let passthrough = request.execution_args();
    let mut command = lane.command(NextestAction::Run, &passthrough)?;
    let _selenium_dist = if lane_name == "selenium-firefox" {
        prebuild_selenium_firefox(root, &mut command)?
    } else {
        None
    };
    execute(test, root, lane_name, &mut command)
}

fn rooted(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn archive_lane(
    test: &TestCommandConfig,
    root: &Path,
    lane_name: &str,
    request: &TestRequest,
    scan_platform: PlatformScan,
) -> Result<()> {
    let archive = rooted(
        root,
        request
            .archive_output
            .as_deref()
            .context("--archive-output needs a path")?,
    );
    let lane = requested_lane_for_workspace(test, root, lane_name, request, scan_platform)?;
    if matches!(&lane.runner, TestRunner::Cargo(_)) {
        bail!("test lane `{lane_name}` cannot write a nextest archive");
    }
    if let Some(parent) = archive.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut command = lane.command(
        NextestAction::Archive,
        &archive_build_args(&request.passthrough)?,
    )?;
    command.arg("--archive-file").arg(&archive);
    command.current_dir(root);
    let status = command.status().with_context(|| {
        format!(
            "failed to archive test lane `{lane_name}`: {}",
            command.get_program().to_string_lossy()
        )
    })?;
    if !status.success() {
        bail!(
            "archive of test lane `{lane_name}` failed: {}",
            status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string())
        );
    }
    Ok(())
}

fn replay_lane(
    test: &TestCommandConfig,
    root: &Path,
    lane_name: &str,
    request: &TestRequest,
    scan_platform: PlatformScan,
) -> Result<()> {
    let archive = rooted(
        root,
        request
            .replay_archive
            .as_deref()
            .context("--replay-archive needs a path")?,
    );
    if !archive.is_file() {
        bail!(
            "replay archive {} is missing; the producer must write it first",
            archive.display()
        );
    }
    let lane = requested_lane_for_workspace(test, root, lane_name, request, scan_platform)?;
    if matches!(&lane.runner, TestRunner::Cargo(_)) {
        bail!("test lane `{lane_name}` cannot run a nextest archive");
    }
    if let Some(path) = &request.expected_tests {
        admit_expected_from_archive(
            &lane,
            &request.passthrough,
            root,
            &root.join(path),
            &archive,
        )?;
    }
    let mut command = lane.command_from_archive(
        NextestAction::Run,
        &archive,
        &replay_runtime_args(&request.execution_args())?,
    )?;
    execute(test, root, lane_name, &mut command)
}

fn replay_draft(
    test: &TestCommandConfig,
    root: &Path,
    lane: &str,
    scope: &DraftScope,
    request: &TestRequest,
    scan_platform: PlatformScan,
) -> Result<()> {
    let archive = rooted(
        root,
        request
            .replay_archive
            .as_deref()
            .context("--replay-archive needs a path")?,
    );
    if !archive.is_file() {
        bail!(
            "replay archive {} is missing; the producer must write it first",
            archive.display()
        );
    }
    let resolved = requested_lane_for_workspace(test, root, lane, request, scan_platform)?;
    if matches!(&resolved.runner, TestRunner::Cargo(cargo) if cargo.doc) {
        bail!("test lane `{lane}` cannot run a nextest archive");
    }
    let mut command = draft_replay_command(resolved, scope, request, &archive)?;
    execute(test, root, lane, &mut command)
}

static SELENIUM_DIST_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Removes a per-run prebuilt selenium dist directory when the lane finishes.
struct PrebuiltDistGuard(PathBuf);

impl Drop for PrebuiltDistGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Pre-builds `test_server` and the wasm bundle before `cargo test` starts its
/// per-test wall timers, respecting valid caller overrides.
fn prebuild_selenium_firefox(
    root: &Path,
    command: &mut Command,
) -> Result<Option<PrebuiltDistGuard>> {
    prebuild_selenium_firefox_with(
        root,
        command,
        |key| env::var_os(key),
        |cmd| {
            let status = cmd.status().context("failed to run selenium prebuild")?;
            if !status.success() {
                bail!("selenium prebuild failed: {status}");
            }
            Ok(())
        },
    )
}

fn resolve_existing_override(
    raw: Option<OsString>,
    root: &Path,
    is_valid: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let raw_os = raw?;
    if raw_os.to_string_lossy().trim().is_empty() {
        return None;
    }
    let candidate = PathBuf::from(raw_os);
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        env::current_dir()
            .ok()
            .map(|cwd| cwd.join(&candidate))
            .filter(|path| is_valid(path))
            .unwrap_or_else(|| root.join(&candidate))
    };
    if !is_valid(&resolved) {
        return None;
    }
    Some(fs::canonicalize(&resolved).unwrap_or(resolved))
}

fn create_unique_prebuilt_dist_dir(target_dir: &Path) -> Result<PathBuf> {
    let dist_root = target_dir.join("selenium-dist");
    fs::create_dir_all(&dist_root).with_context(|| {
        format!(
            "failed to create selenium dist root directory {}",
            dist_root.display()
        )
    })?;
    let pid = process::id();
    loop {
        let seq = SELENIUM_DIST_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dist_root.join(format!("prebuilt-{pid}-{seq}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to create selenium prebuilt dist directory {}",
                        candidate.display()
                    )
                });
            }
        }
    }
}

fn prebuild_selenium_firefox_with(
    root: &Path,
    command: &mut Command,
    env_var: impl Fn(&str) -> Option<OsString>,
    mut run: impl FnMut(&mut Command) -> Result<()>,
) -> Result<Option<PrebuiltDistGuard>> {
    let target_dir = env_var("CARGO_TARGET_DIR").map_or_else(
        || root.join("target"),
        |dir| {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        },
    );

    if let Some(existing_server) =
        resolve_existing_override(env_var("KITHARA_SELENIUM_TEST_SERVER"), root, Path::is_file)
    {
        command.env("KITHARA_SELENIUM_TEST_SERVER", existing_server);
    } else {
        let mut build = Command::new("cargo");
        build
            .current_dir(root)
            .args([
                "build",
                "-p",
                "kithara-integration-tests",
                "--no-default-features",
                "--features",
                "audio",
                "--bin",
                "test_server",
                "--target-dir",
            ])
            .arg(&target_dir);
        run(&mut build)?;
        let test_server_bin = target_dir
            .join("debug")
            .join(format!("test_server{}", env::consts::EXE_SUFFIX));
        command.env("KITHARA_SELENIUM_TEST_SERVER", test_server_bin);
    }

    let has_page_url = env_var("KITHARA_SELENIUM_PAGE_URL")
        .is_some_and(|url| !url.to_string_lossy().trim().is_empty());
    if has_page_url {
        return Ok(None);
    }
    if let Some(existing_dist) =
        resolve_existing_override(env_var("KITHARA_SELENIUM_DIST"), root, Path::is_dir)
    {
        command.env("KITHARA_SELENIUM_DIST", existing_dist);
        return Ok(None);
    }

    let dist_dir = create_unique_prebuilt_dist_dir(&target_dir)?;
    let guard = PrebuiltDistGuard(dist_dir.clone());
    let toolchain = env_var("KITHARA_SELENIUM_TOOLCHAIN").map_or_else(nightly_toolchain, |value| {
        value.to_string_lossy().into_owned()
    });
    let mut trunk = Command::new("trunk");
    trunk
        .current_dir(root.join("crates/kithara-ffi"))
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .env_remove("NO_COLOR")
        .arg("build")
        .arg("--dist")
        .arg(&dist_dir);
    if env_var("KITHARA_SELENIUM_DEBUG").is_none() {
        trunk.arg("--release");
    }
    run(&mut trunk)?;
    command.env("KITHARA_SELENIUM_DIST", dist_dir);
    Ok(Some(guard))
}

/// Runs a lane's command and judges it by its report and its status.
pub(super) fn execute(
    test: &TestCommandConfig,
    root: &Path,
    lane_name: &str,
    command: &mut Command,
) -> Result<()> {
    command.current_dir(root);
    let _timeout_config = crate::flash_timeout::apply(root, &test.nextest_config, command)?;
    let evidence = Evidence::of(root, test, command)?;
    evidence.clear();
    let status = command.status().with_context(|| {
        format!(
            "failed to run test lane `{lane_name}`: {}",
            command.get_program().to_string_lossy()
        )
    })?;
    evidence.verdict(lane_name, &test.known_flakes, status.code())
}

/// The lane as `request` asks for it, narrowed to the request's filterset and
/// to the workspace packages and test targets that can match that selection.
pub(super) fn requested_lane_for_workspace(
    test: &TestCommandConfig,
    root: &Path,
    lane_name: &str,
    request: &TestRequest,
    scan_platform: PlatformScan,
) -> Result<ResolvedLane> {
    let lane = requested_lane(test, lane_name, request)?;
    build_scope::narrow(lane, request, test, root, scan_platform)
}

/// The lane as `request` asks for it, narrowed to the request's filterset.
pub(super) fn requested_lane(
    test: &TestCommandConfig,
    lane_name: &str,
    request: &TestRequest,
) -> Result<ResolvedLane> {
    let mut lane = resolve(test, &requested(test, lane_name, Some(request))?)?;
    if let Some(platform) = &request.platform {
        lane = lane.filtered(platform_filter(test, platform)?.to_owned())?;
    }
    match &request.narrow {
        Some(filterset) => lane.filtered(filterset.clone()),
        None => Ok(lane),
    }
}

/// The filterset of a configured platform.
fn platform_filter<'a>(test: &'a TestCommandConfig, platform: &str) -> Result<&'a str> {
    test.platforms
        .get(platform)
        .map(|config| config.filter.as_str())
        .with_context(|| {
            let known: Vec<_> = test.platforms.keys().map(String::as_str).collect();
            format!(
                "unknown platform `{platform}`; known platforms: {}",
                known.join(", ")
            )
        })
}

/// An admitted Draft lane's command. Nextest narrows to the Draft scope;
/// Cargo suites keep their native selection because they cannot use filtersets.
fn draft_command(lane: ResolvedLane, scope: &DraftScope, request: &TestRequest) -> Result<Command> {
    if matches!(&lane.runner, TestRunner::Cargo(_)) {
        return lane.command(NextestAction::Run, &request.passthrough);
    }
    lane.filtered(scope.filterset())?
        .command(NextestAction::Run, &request.execution_args())
}

/// A lane's command with the Draft scope removed and the caller's empty policy.
fn rest_command(lane: ResolvedLane, scope: &DraftScope, request: &TestRequest) -> Result<Command> {
    lane.filtered(format!("not ({})", scope.filterset()))?
        .command(NextestAction::Run, &request.execution_args())
}

fn draft_replay_command(
    lane: ResolvedLane,
    scope: &DraftScope,
    request: &TestRequest,
    archive: &Path,
) -> Result<Command> {
    if matches!(&lane.runner, TestRunner::Cargo(_)) {
        bail!("test lane `{}` cannot run a nextest archive", lane.lane);
    }
    let extra = replay_runtime_args(&request.execution_args())?;
    lane.filtered(scope.filterset())?
        .command_from_archive(NextestAction::Run, archive, &extra)
}

fn rest_replay_command(
    lane: ResolvedLane,
    scope: &DraftScope,
    request: &TestRequest,
    archive: &Path,
) -> Result<Command> {
    let extra = replay_runtime_args(&request.execution_args())?;
    lane.filtered(format!("not ({})", scope.filterset()))?
        .command_from_archive(NextestAction::Run, archive, &extra)
}

/// Operation on configured binaries. Archive creation keeps build selection;
/// test predicates belong to Run and List.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextestAction {
    Run,
    List,
    Archive,
}

/// Build the command for a configured test lane.
/// # Errors
/// Returns an error when the lane or its backend configuration is invalid.
pub fn nextest_command_for_lane(
    project: &ProjectConfig,
    lane_name: &str,
    extra: &[String],
    action: NextestAction,
) -> Result<Command> {
    let test = &project.test;
    resolve(test, &requested(test, lane_name, None)?)?.command(action, extra)
}

/// Resolve a test request (`--lane`, `--platform`, `--narrow`, toggles, and
/// runner arguments) to matching workspace packages and test targets.
/// Returns the narrowed lane and passthrough runner arguments. Documentation
/// arguments are consumed into the resolved lane.
///
/// # Errors
///
/// Returns an error when request parsing, lane/platform configuration,
/// workspace metadata resolution, or target matching fails (including when no
/// active test target matches the selection).
pub fn resolve_lane_for_workspace(
    project: &ProjectConfig,
    root: &Path,
    args: &[String],
    scan_platform: PlatformScan,
) -> Result<(ResolvedLane, Vec<String>)> {
    let request = TestRequest::parse(args)?;
    let test = &project.test;
    validate_config(test)?;
    if let Some(platform) = &request.platform {
        platform_filter(test, platform)?;
    }
    let lane_name = select_lane(test, &request)?;
    let lane = requested_lane_for_workspace(test, root, lane_name, &request, scan_platform)?;
    let passthrough = runner_passthrough(&lane, request.passthrough);
    Ok((lane, passthrough))
}

#[cfg(test)]
mod selection_tests {
    use kithara_devtools_context::common::project::{
        TestCargoOptions, TestCargoRunner, TestLaneConfig, TestNetBackendConfig, TestRequiredConfig,
    };
    use kithara_test_args::discovery::test_targets_for_platform;

    use super::*;
    use crate::testing::args_of;

    fn request(args: &[&str]) -> TestRequest {
        TestRequest::parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    /// A lane that builds the required `xtask`, and one that builds none of
    /// the required packages.
    fn drafted() -> TestCommandConfig {
        let lane = |packages: &[&str]| TestLaneConfig {
            cargo: TestCargoOptions {
                packages: packages.iter().map(|name| (*name).to_owned()).collect(),
                ..TestCargoOptions::default()
            },
            ..TestLaneConfig::default()
        };
        TestCommandConfig {
            lanes: [
                ("tooling".to_owned(), lane(&["xtask", "kithara-devtools"])),
                ("harness".to_owned(), lane(&["kithara-test-utils"])),
            ]
            .into_iter()
            .collect(),
            net_backends: [("none".to_owned(), TestNetBackendConfig::default())]
                .into_iter()
                .collect(),
            default_backend: "none".to_owned(),
            default_lane: "tooling".to_owned(),
            nextest_config: ".config/nextest.toml".to_owned(),
            required: TestRequiredConfig {
                packages: vec!["xtask".to_owned()],
            },
            ..TestCommandConfig::default()
        }
    }

    /// A draft lane runs exactly what the default branch runs, with one
    /// filterset for the draft scope added and an empty selection allowed.
    #[test]
    fn a_draft_lane_runs_its_own_command_with_one_filter_for_the_draft_scope() {
        let test = drafted();
        let root = crate::testing::root();
        let main = request(&["--lane=tooling", "--profile", "ci"]);
        let draft = request(&["--lane=tooling", "--draft", "--profile", "ci"]);

        let main_args = args_of(
            &requested_lane(&test, "tooling", &main)
                .unwrap()
                .command(NextestAction::Run, &main.passthrough)
                .unwrap(),
        );
        let Plan::Draft { lane, scope } = plan(&test, &root, &draft, None).unwrap() else {
            panic!("a lane that builds a required package runs its share of the draft");
        };
        let draft_args = args_of(
            &draft_command(requested_lane(&test, lane, &draft).unwrap(), &scope, &draft).unwrap(),
        );

        let filter = draft_args.iter().position(|arg| arg == "-E").unwrap();
        assert_eq!(draft_args[filter + 1], "package(xtask)");
        assert_eq!(draft_args.iter().filter(|arg| *arg == "-E").count(), 1);
        assert_eq!(
            draft_args.last().map(String::as_str),
            Some("--no-tests=pass")
        );
        let mut rest = draft_args.clone();
        rest.pop();
        rest.drain(filter..=filter + 1);
        assert_eq!(rest, main_args);
    }

    #[test]
    fn shared_scope_commands_keep_runner_policy_before_binary_arguments() {
        let test = drafted();
        let scope = DraftScope::load(&test, &crate::testing::root(), None).unwrap();
        for mode in ["--draft", "--rest-of-draft"] {
            for (selection, policy) in [
                (vec![], Some("--no-tests=pass")),
                (
                    vec![
                        "--execution-filter=test(selected)",
                        "--filter-origin=automatic",
                    ],
                    Some("--no-tests=pass"),
                ),
                (vec!["--execution-filter=test(selected)"], None),
                (
                    vec!["--execution-filter=test(selected)", "--no-tests=fail"],
                    Some("--no-tests=fail"),
                ),
            ] {
                let mut input = vec!["--lane=tooling", mode];
                input.extend(selection);
                input.extend(["--", "-E", "none()", "--no-tests=fail"]);
                let request = request(&input);
                let lane = requested_lane(&test, "tooling", &request).unwrap();
                let archive = Path::new("suite.tar.zst");
                let commands = if request.draft {
                    [
                        draft_command(lane.clone(), &scope, &request).unwrap(),
                        draft_replay_command(lane, &scope, &request, archive).unwrap(),
                    ]
                } else {
                    [
                        rest_command(lane.clone(), &scope, &request).unwrap(),
                        rest_replay_command(lane, &scope, &request, archive).unwrap(),
                    ]
                };
                for command in commands {
                    let args = args_of(&command);
                    let (runner, binary) = crate::resolve::split_at_separator(&args);
                    assert_eq!(binary, ["-E", "none()", "--no-tests=fail"]);
                    let policies = runner
                        .iter()
                        .filter(|arg| arg.starts_with("--no-tests="))
                        .map(String::as_str)
                        .collect::<Vec<_>>();
                    assert_eq!(policies, policy.into_iter().collect::<Vec<_>>());
                    assert_eq!(runner.iter().filter(|arg| *arg == "-E").count(), 1);
                    assert!(!runner.iter().any(|arg| arg.contains("none()")));
                }
            }
        }
    }

    #[test]
    fn an_exact_package_filter_reports_the_draft_admission() {
        let mut test = drafted();
        let root = crate::testing::root();
        let workspace = &mut test.lanes.get_mut("harness").unwrap().cargo;
        workspace.workspace = true;
        workspace.packages.clear();

        let args = ["--lane=harness", "--narrow=package(=kithara-net)"];
        let full = request(&args);
        let draft = request(&[args[0], args[1], "--draft"]);
        let directory = tempfile::tempdir().unwrap();
        let selection = directory.path().join("selection.json");
        for (request, block, expected) in [
            (&draft, None, "[]"),
            (&draft, Some("packages = ['kithara-net']"), r#"["harness"]"#),
            (
                &draft,
                Some("filter = 'package(=kithara-net)'"),
                r#"["harness"]"#,
            ),
            (&full, None, r#"["harness"]"#),
        ] {
            plan(&test, &root, request, block)
                .unwrap()
                .write_selection(&selection)
                .unwrap();
            assert_eq!(fs::read_to_string(&selection).unwrap(), expected);
        }
    }

    #[test]
    fn a_required_namespace_checks_capability_before_a_free_filter_can_opt_out() {
        const PREFIX: &str = "backend::apple::";
        const AWAY: &str = "filter = 'test(=non_apple)'";
        const HIT: &str = "filter = 'test(=backend::apple::case)'";
        const NAMED: &str = "packages = ['kithara-net']";

        let mut test = drafted();
        let root = crate::testing::root();
        let workspace = &mut test.lanes.get_mut("harness").unwrap().cargo;
        workspace.workspace = true;
        workspace.packages.clear();
        test.required_case_prefixes
            .insert("selection.json".to_owned(), PREFIX.to_owned());
        let opts = [
            "--lane=harness",
            "--narrow=package(=kithara-net)",
            "--selection-output=selection.json",
            "--no-block=on",
        ];
        let full = request(&opts);
        let draft = request(&[opts.as_slice(), &["--draft"]].concat());
        let directory = tempfile::tempdir().unwrap();
        let receipt = directory.path().join("selection.json");
        for (request, block, compiled, matched, calls, selected) in [
            (&draft, None, false, false, 0, Some("[]")),
            (&draft, Some(NAMED), false, false, 1, None),
            (&draft, Some(NAMED), true, true, 1, Some(r#"["harness"]"#)),
            (&draft, Some(AWAY), false, false, 1, None),
            (&draft, Some(AWAY), true, false, 2, Some("[]")),
            (&draft, Some(HIT), true, true, 2, Some(r#"["harness"]"#)),
            (&full, None, false, false, 1, None),
            (&full, None, true, true, 1, Some(r#"["harness"]"#)),
        ] {
            let mut listed = 0;
            let result = plan(&test, &root, request, block).unwrap().admit(
                &test,
                &root,
                request,
                test_targets_for_platform,
                |lane| {
                    listed += 1;
                    let TestRunner::Nextest(config) = &lane.runner else {
                        panic!("case prefixes are selected through nextest");
                    };
                    let filter = config.filter.as_deref().unwrap();
                    assert!(filter.contains("package(=kithara-net)"));
                    if listed == 2 {
                        assert!(filter.contains("test("));
                    }
                    let case = if compiled && (listed == 1 || matched) {
                        "backend::apple::case"
                    } else {
                        "non_apple"
                    };
                    Ok(BTreeSet::from([(
                        "kithara-net".to_owned(),
                        case.to_owned(),
                    )]))
                },
            );
            assert_eq!(listed, calls, "{block:?}");
            if let Some(selected) = selected {
                result.unwrap().write_selection(&receipt).unwrap();
                assert_eq!(fs::read_to_string(&receipt).unwrap(), selected, "{block:?}");
            } else {
                assert!(result.is_err(), "{block:?}: the Apple namespace is absent");
            }
        }
    }

    /// What a passed draft leaves of a lane: its command without the draft
    /// scope. A held lane loses that share, an unheld lane runs whole, and a
    /// held Cargo suite already ran whole.
    #[test]
    fn the_rest_of_a_draft_is_the_lane_without_the_draft_scope() {
        let mut test = drafted();
        let root = crate::testing::root();
        let main = request(&["--lane=tooling", "--profile", "ci"]);
        let rest = request(&["--lane=tooling", "--rest-of-draft", "--profile", "ci"]);

        let Plan::Rest { lane, scope } = plan(&test, &root, &rest, None).unwrap() else {
            panic!("a lane the draft held keeps what the draft left");
        };
        let rest_args = args_of(
            &rest_command(requested_lane(&test, lane, &rest).unwrap(), &scope, &rest).unwrap(),
        );
        let main_args = args_of(
            &requested_lane(&test, "tooling", &main)
                .unwrap()
                .command(NextestAction::Run, &main.passthrough)
                .unwrap(),
        );
        let filter = rest_args.iter().position(|arg| arg == "-E").unwrap();
        assert_eq!(rest_args[filter + 1], "not (package(xtask))");
        assert_eq!(
            rest_args.last().map(String::as_str),
            Some("--no-tests=pass")
        );
        let mut same = rest_args.clone();
        same.pop();
        same.drain(filter..=filter + 1);
        assert_eq!(same, main_args);

        assert!(matches!(
            plan(
                &test,
                &root,
                &request(&["--lane=harness", "--rest-of-draft"]),
                None
            )
            .unwrap(),
            Plan::Lane("harness")
        ));
        test.lanes.get_mut("tooling").unwrap().runner =
            TestRunner::Cargo(TestCargoRunner::default());
        assert!(matches!(
            plan(&test, &root, &rest, None).unwrap(),
            Plan::NotRequired("tooling")
        ));
        assert!(TestRequest::parse(&["--draft".to_owned(), "--rest-of-draft".to_owned()]).is_err());
    }

    /// A draft whose share of a lane held none of its required cases ran
    /// nothing there, so the rest of it is the whole lane.
    #[test]
    fn the_rest_of_a_draft_that_ran_none_of_a_required_namespace_is_the_whole_lane() {
        let mut test = drafted();
        let root = crate::testing::root();
        let workspace = &mut test.lanes.get_mut("harness").unwrap().cargo;
        workspace.workspace = true;
        workspace.packages.clear();
        test.required_case_prefixes
            .insert("selection.json".to_owned(), "backend::apple::".to_owned());
        let rest = request(&[
            "--lane=harness",
            "--narrow=package(=kithara-net)",
            "--selection-output=selection.json",
            "--rest-of-draft",
        ]);
        for (block, whole) in [
            ("filter = 'test(=non_apple)'", true),
            ("filter = 'test(=backend::apple::case)'", false),
        ] {
            let admitted = plan(&test, &root, &rest, Some(block))
                .unwrap()
                .admit(&test, &root, &rest, test_targets_for_platform, |lane| {
                    let TestRunner::Nextest(config) = &lane.runner else {
                        panic!("case prefixes are selected through nextest");
                    };
                    let case = if config.filter.as_deref().unwrap().contains("non_apple") {
                        "non_apple"
                    } else {
                        "backend::apple::case"
                    };
                    Ok(BTreeSet::from([(
                        "kithara-net".to_owned(),
                        case.to_owned(),
                    )]))
                })
                .unwrap();
            assert_eq!(matches!(admitted, Plan::Lane("harness")), whole, "{block}");
            assert_eq!(matches!(admitted, Plan::Rest { .. }), !whole, "{block}");
        }
    }

    #[test]
    fn a_draft_cargo_lane_keeps_its_native_command() {
        let root = crate::testing::root();
        for runner in [
            TestCargoRunner {
                doc: true,
                ..TestCargoRunner::default()
            },
            TestCargoRunner {
                name_filters: vec!["selenium".to_owned()],
                no_capture: true,
                ..TestCargoRunner::default()
            },
        ] {
            let mut test = drafted();
            test.lanes.get_mut("tooling").unwrap().runner = TestRunner::Cargo(runner);
            let main = request(&["--lane=tooling", "--profile", "ci"]);
            let draft = request(&["--lane=tooling", "--draft", "--profile", "ci"]);
            let main_command = requested_lane(&test, "tooling", &main)
                .unwrap()
                .command(NextestAction::Run, &main.passthrough)
                .unwrap();
            for block in [None, Some("packages = ['kithara-devtools']")] {
                let Plan::Draft { lane, scope } = plan(&test, &root, &draft, block).unwrap() else {
                    panic!("the required Cargo lane must run");
                };
                let command =
                    draft_command(requested_lane(&test, lane, &draft).unwrap(), &scope, &draft)
                        .expect("Draft scope must support native Cargo runners");
                assert_eq!(command.get_program(), main_command.get_program());
                assert_eq!(args_of(&command), args_of(&main_command));
                assert_eq!(
                    command.get_envs().collect::<Vec<_>>(),
                    main_command.get_envs().collect::<Vec<_>>()
                );
            }
            assert!(plan(&test, &root, &draft, Some("packages = ['missing']")).is_err());
        }
    }

    #[test]
    fn a_draft_lane_that_holds_no_required_package_is_not_required() {
        let test = drafted();
        let root = crate::testing::root();
        let args = ["--lane=harness".to_owned(), "--draft".to_owned()];

        assert!(matches!(
            plan(&test, &root, &request(&["--lane=harness", "--draft"]), None).unwrap(),
            Plan::NotRequired("harness")
        ));
        let project = ProjectConfig {
            test,
            ..ProjectConfig::default()
        };
        assert!(!selects_any_lane(&root, &project, &args, None).unwrap());
        assert!(
            selects_any_lane(
                &root,
                &project,
                &args,
                Some("packages = [\"kithara-test-utils\"]")
            )
            .unwrap()
        );
    }

    #[test]
    fn a_draft_cargo_suite_keeps_its_command_when_the_scope_admits_it() {
        let mut test = drafted();
        let config = test.lanes.get_mut("harness").expect("fixture lane");
        config.cargo.profile = Some("test-release".to_owned());
        config.runner = TestRunner::Cargo(TestCargoRunner {
            name_filters: vec!["selenium".to_owned()],
            no_capture: true,
            ..TestCargoRunner::default()
        });
        config
            .env
            .insert("KITHARA_SELENIUM_BROWSER".to_owned(), "firefox".to_owned());
        let root = crate::testing::root();
        let draft = request(&["--lane=harness", "--draft", "--offline"]);
        assert!(matches!(
            plan(&test, &root, &draft, None).expect("valid scope"),
            Plan::NotRequired("harness")
        ));
        for block in [
            r#"filter = "all()""#,
            r#"packages = ["kithara-test-utils"]"#,
            r#"filter = "test(seek)""#,
        ] {
            let command = match plan(&test, &root, &draft, Some(block)).expect("valid scope") {
                Plan::Lane(lane) => requested_lane(&test, lane, &draft)
                    .expect("resolved lane")
                    .command(NextestAction::Run, &draft.passthrough),
                Plan::Draft { lane, scope } => draft_command(
                    requested_lane(&test, lane, &draft).expect("resolved lane"),
                    &scope,
                    &draft,
                ),
                Plan::Rest { .. } | Plan::NotRequired(_) => panic!("the scope admits this suite"),
            }
            .expect("an admitted cargo suite runs its configured command");
            assert_eq!(command.get_program(), "cargo");
            assert_eq!(
                args_of(&command),
                [
                    "test",
                    "-p",
                    "kithara-test-utils",
                    "--profile",
                    "test-release",
                    "--offline",
                    "--",
                    "selenium",
                    "--nocapture"
                ]
            );
            assert!(
                command
                    .get_envs()
                    .any(|(key, value)| key == "KITHARA_SELENIUM_BROWSER"
                        && value == Some(std::ffi::OsStr::new("firefox")))
            );
        }
        let narrow = request(&["--lane=harness", "--draft", "--narrow=test(seek)"]);
        assert!(requested_lane(&test, "harness", &narrow).is_err());
    }

    #[test]
    fn selection_output_names_the_lanes_in_the_execution_plan() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reports/selection.json");
        for (plan, expected) in [
            (Plan::Lane("workspace"), vec!["workspace"]),
            (Plan::NotRequired("workspace"), vec![]),
        ] {
            plan.write_selection(&path).unwrap();
            let selected: Vec<String> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(selected, expected);
        }
    }

    #[test]
    fn selenium_prebuild_respects_overrides_and_sets_missing_env() {
        use std::collections::BTreeMap;

        let root = tempfile::tempdir().unwrap();
        let existing_server = root.path().join("prebuilt_server");
        fs::write(&existing_server, b"").unwrap();
        let existing_dist = root.path().join("prebuilt_dist");
        fs::create_dir_all(&existing_dist).unwrap();

        let mut cmd_cached = Command::new("cargo");
        let mut ran = Vec::new();
        let guard_cached = prebuild_selenium_firefox_with(
            root.path(),
            &mut cmd_cached,
            |key| match key {
                "KITHARA_SELENIUM_TEST_SERVER" => Some(OsString::from("prebuilt_server")),
                "KITHARA_SELENIUM_DIST" => Some(OsString::from("prebuilt_dist")),
                _ => None,
            },
            |cmd| {
                ran.push(cmd.get_program().to_string_lossy().into_owned());
                Ok(())
            },
        )
        .unwrap();
        assert!(ran.is_empty());
        assert!(guard_cached.is_none());
        let cached_envs: BTreeMap<String, PathBuf> = cmd_cached
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), PathBuf::from(v?))))
            .collect();
        assert_eq!(
            cached_envs.get("KITHARA_SELENIUM_TEST_SERVER"),
            Some(&fs::canonicalize(&existing_server).unwrap())
        );
        assert_eq!(
            cached_envs.get("KITHARA_SELENIUM_DIST"),
            Some(&fs::canonicalize(&existing_dist).unwrap())
        );

        let mut cmd_fresh = Command::new("cargo");
        let mut ran_fresh = Vec::new();
        let dist_path = {
            let guard = prebuild_selenium_firefox_with(
                root.path(),
                &mut cmd_fresh,
                |_| None,
                |cmd| {
                    ran_fresh.push(cmd.get_program().to_string_lossy().into_owned());
                    Ok(())
                },
            )
            .unwrap()
            .expect("fresh build creates unique dist guard");
            assert!(guard.0.is_dir());
            guard.0.clone()
        };
        assert!(!dist_path.exists(), "guard drop removes unique dist dir");
        assert_eq!(ran_fresh, vec!["cargo", "trunk"]);
        let fresh_envs: BTreeMap<String, PathBuf> = cmd_fresh
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), PathBuf::from(v?))))
            .collect();
        let expected_server = root
            .path()
            .join("target")
            .join("debug")
            .join(format!("test_server{}", env::consts::EXE_SUFFIX));
        assert_eq!(
            fresh_envs.get("KITHARA_SELENIUM_TEST_SERVER"),
            Some(&expected_server)
        );
        assert_eq!(fresh_envs.get("KITHARA_SELENIUM_DIST"), Some(&dist_path));

        for blank_url in ["", "   "] {
            let mut cmd_blank = Command::new("cargo");
            let mut ran_blank = Vec::new();
            let _guard = prebuild_selenium_firefox_with(
                root.path(),
                &mut cmd_blank,
                |key| match key {
                    "KITHARA_SELENIUM_TEST_SERVER" => {
                        Some(existing_server.as_os_str().to_os_string())
                    }
                    "KITHARA_SELENIUM_PAGE_URL" => Some(OsString::from(blank_url)),
                    _ => None,
                },
                |cmd| {
                    ran_blank.push(cmd.get_program().to_string_lossy().into_owned());
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(ran_blank, vec!["trunk"]);
        }

        let mut cmd_page_url = Command::new("cargo");
        let mut ran_page_url = Vec::new();
        let guard_page_url = prebuild_selenium_firefox_with(
            root.path(),
            &mut cmd_page_url,
            |key| match key {
                "KITHARA_SELENIUM_TEST_SERVER" => Some(existing_server.as_os_str().to_os_string()),
                "KITHARA_SELENIUM_PAGE_URL" => Some(OsString::from("  http://127.0.0.1:8080/  ")),
                _ => None,
            },
            |cmd| {
                ran_page_url.push(cmd.get_program().to_string_lossy().into_owned());
                Ok(())
            },
        )
        .unwrap();
        assert!(ran_page_url.is_empty());
        assert!(guard_page_url.is_none());

        for blank_dist in ["", "   "] {
            let mut cmd_blank_dist = Command::new("cargo");
            let mut ran_blank_dist = Vec::new();
            let guard_blank_dist = prebuild_selenium_firefox_with(
                root.path(),
                &mut cmd_blank_dist,
                |key| match key {
                    "KITHARA_SELENIUM_TEST_SERVER" => {
                        Some(existing_server.as_os_str().to_os_string())
                    }
                    "KITHARA_SELENIUM_DIST" => Some(OsString::from(blank_dist)),
                    _ => None,
                },
                |cmd| {
                    ran_blank_dist.push(cmd.get_program().to_string_lossy().into_owned());
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(ran_blank_dist, vec!["trunk"]);
            assert!(guard_blank_dist.is_some());
        }
    }
}
