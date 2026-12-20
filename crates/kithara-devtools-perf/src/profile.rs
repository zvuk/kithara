use std::{
    collections::{BTreeMap, BTreeSet, HashSet, btree_map::Entry},
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools_context::{common::project::ProjectConfig, io, lock::FileLock};
use kithara_devtools_test::{NextestAction, inventory_args};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::{Builder, NamedTempFile, TempDir};

use crate::{
    evidence,
    gecko::{self, ProfileSummary},
    lanes::{RunPaths, evidence_dir, sanitize},
    list::parse_list,
    matrix::ensure_source,
    slow,
};

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct IsolatedRun {
    pub(crate) exit_code: Option<i32>,
    pub(crate) profile_sha256: Option<String>,
    pub(crate) profile_path: PathBuf,
    pub(crate) execution: String,
    pub(crate) name: String,
    pub(crate) suite: String,
    pub(crate) timed_out: bool,
    pub(crate) secs: f64,
}

pub(crate) struct ProfileParams {
    pub(crate) limit: Option<NonZeroUsize>,
    pub(crate) data_dir: PathBuf,
    pub(crate) target_root: PathBuf,
    pub(crate) lane: String,
    pub(crate) run_id: String,
    pub(crate) timeout_secs: u64,
}

pub(crate) fn capture_path(profiles: &Path, suite: &str, name: &str) -> PathBuf {
    profiles
        .join(sanitize(suite))
        .join(format!("{}.profile.json", sanitize(name)))
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileSelection {
    pub(crate) limit: Option<NonZeroUsize>,
    pub(crate) commit: String,
    pub(crate) lane: String,
    pub(crate) run_id: String,
    pub(crate) selected: Vec<(String, String)>,
    pub(crate) threshold_ms: f64,
}

pub(crate) fn lane_slow_identities(slow: &slow::SlowReport, lane: &str) -> Vec<(String, String)> {
    slow.tests
        .iter()
        .filter(|test| {
            test.lanes
                .get(lane)
                .is_some_and(|stat| stat.max_ms >= slow.threshold_ms)
        })
        .map(|test| (test.suite.clone(), test.name.clone()))
        .collect()
}

pub(crate) fn selected_profile_identities(
    slow: &slow::SlowReport,
    lane: &str,
    limit: Option<NonZeroUsize>,
) -> Vec<(String, String)> {
    lane_slow_identities(slow, lane)
        .into_iter()
        .take(limit.map_or(usize::MAX, NonZeroUsize::get))
        .collect()
}

pub(crate) fn expected_profile_identities(
    slow: &slow::SlowReport,
    lane: &str,
    recorded: &ProfileSelection,
    commit: &str,
) -> Result<Vec<(String, String)>> {
    ensure!(
        recorded.threshold_ms.to_bits() == slow.threshold_ms.to_bits(),
        "profile selection threshold mismatch"
    );
    ensure!(
        recorded.run_id == slow.run_id,
        "profile run identity mismatch"
    );
    ensure!(
        recorded.commit == commit,
        "profile source revision mismatch"
    );
    ensure!(
        recorded.lane == lane,
        "profile selection lane {} does not match {lane}",
        recorded.lane
    );
    let expected = selected_profile_identities(slow, lane, recorded.limit);
    ensure!(
        recorded.selected == expected,
        "profile selection does not match the slow report for {lane}"
    );
    Ok(expected)
}

pub(crate) fn read_profile_selection(path: &Path) -> Result<ProfileSelection> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

fn validate_capture_paths(profiles: &Path, expected: &[(String, String)]) -> Result<()> {
    let mut paths = BTreeSet::new();
    for (suite, name) in expected {
        ensure!(
            paths.insert(capture_path(profiles, suite, name)),
            "profile identities have colliding paths: {suite} {name}"
        );
    }
    Ok(())
}

pub(crate) struct ProfileOutput {
    _lock: FileLock,
    directory: PathBuf,
}

impl ProfileOutput {
    fn begin(&self) -> Result<TempDir> {
        self.ensure_unused()?;
        Builder::new()
            .prefix(".profile-stage-")
            .tempdir_in(&self.directory)
            .context("create private profile attempt")
    }

    pub(crate) fn claim(directory: &Path) -> Result<Self> {
        let directory =
            std::path::absolute(directory).context("resolve profile output directory")?;
        fs::create_dir_all(&directory)
            .with_context(|| format!("create {}", directory.display()))?;
        let lock = io::lock_publication(&directory, ".kithara-perf.lock", "perf lane output")?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    fn ensure_unused(&self) -> Result<()> {
        for path in [
            evidence_dir(&self.directory),
            self.directory.join("isolated.json"),
            self.directory.join("selection.json"),
        ] {
            match fs::symlink_metadata(&path) {
                Ok(_) => bail!("profile evidence already exists: {}", path.display()),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {}", path.display()));
                }
            }
        }
        Ok(())
    }

    fn publish(
        &self,
        mut staging: TempDir,
        mut isolated: Vec<IsolatedRun>,
        selection: &ProfileSelection,
        root: &Path,
    ) -> Result<()> {
        self.ensure_unused()?;
        ensure!(
            staging.path().parent() == Some(self.directory.as_path()),
            "profile staging must share its output directory"
        );
        validate_profiles(&isolated, &selection.selected, staging.path(), 0, "")?;
        ensure_source(root, &selection.commit)?;
        let destination = evidence_dir(&self.directory);
        for run in &mut isolated {
            run.profile_path = capture_path(&destination, &run.suite, &run.name);
        }
        let isolated_json =
            serde_json::to_vec_pretty(&isolated).context("serialize isolated runs")?;
        let selection_json =
            serde_json::to_vec_pretty(selection).context("serialize profile selection")?;
        for (name, bytes) in [
            ("isolated.json", isolated_json),
            ("selection.json", selection_json),
        ] {
            let path = staging.path().join(name);
            let mut file =
                File::create_new(&path).with_context(|| format!("create staged {name}"))?;
            file.write_all(&bytes)
                .with_context(|| format!("write staged {name}"))?;
            file.sync_all()
                .with_context(|| format!("sync staged {name}"))?;
        }
        self.ensure_unused()?;
        fs::rename(staging.path(), &destination).context("commit profile evidence bundle")?;
        staging.disable_cleanup(true);
        Ok(())
    }
}

fn validate_profile_identities(runs: &[IsolatedRun], expected: &[(String, String)]) -> Result<()> {
    let mut captured = BTreeSet::new();
    for run in runs {
        ensure!(
            captured.insert((run.suite.clone(), run.name.clone())),
            "duplicate profile capture for {} {}",
            run.suite,
            run.name
        );
    }
    let expected_set: BTreeSet<_> = expected.iter().cloned().collect();
    ensure!(
        expected_set.len() == expected.len(),
        "duplicate expected profile identity"
    );
    ensure!(
        captured == expected_set,
        "profile captures do not match the selected slow tests"
    );
    Ok(())
}

pub(crate) fn samply_command(
    program: &str,
    out: &Path,
    binary: &Path,
    test: &str,
    execution: &Path,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.arg("record")
        .arg("--unstable-presymbolicate")
        .arg("--save-only")
        .arg("--output")
        .arg(out)
        .arg("--")
        .arg(binary)
        .arg(test)
        .arg("--exact")
        .arg("--nocapture")
        .arg("--logfile")
        .arg(execution);
    cmd
}

#[derive(Debug, Deserialize)]
struct SymbolSidecar {
    data: Vec<SymbolLibrary>,
    string_table: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SymbolLibrary {
    code_id: String,
    debug_name: String,
    known_addresses: Vec<(u64, usize)>,
    symbol_table: Vec<SymbolEntry>,
}

#[derive(Debug, Deserialize)]
struct SymbolEntry {
    symbol: usize,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct LibKey {
    code_id: String,
    debug_name: String,
}

impl LibKey {
    fn new(debug_name: &str, code_id: &str) -> Self {
        Self {
            debug_name: debug_name.to_owned(),
            code_id: code_id.to_ascii_lowercase(),
        }
    }
}

fn symbolicate_profile_file(profile_path: &Path) -> Result<usize> {
    let symbols_path = profile_path.with_extension("syms.json");
    let symbols_json = fs::read_to_string(&symbols_path)
        .with_context(|| format!("read {}", symbols_path.display()))?;
    let symbols: SymbolSidecar = serde_json::from_str(&symbols_json)
        .with_context(|| format!("parse {}", symbols_path.display()))?;
    let profile_json = fs::read_to_string(profile_path)
        .with_context(|| format!("read {}", profile_path.display()))?;
    let mut profile: Value = serde_json::from_str(&profile_json)
        .with_context(|| format!("parse {}", profile_path.display()))?;
    let replaced = symbolicate_profile_json_value(&mut profile, &symbols)
        .with_context(|| format!("symbolicate {}", profile_path.display()))?;
    let json = serde_json::to_vec(&profile).context("serialize symbolicated gecko profile")?;
    fs::write(profile_path, json).with_context(|| format!("write {}", profile_path.display()))?;
    Ok(replaced)
}

fn symbolicate_profile_json_value(profile: &mut Value, symbols: &SymbolSidecar) -> Result<usize> {
    let symbol_lookup = symbol_lookup_by_lib(symbols)?;
    let profile_libs = profile_libs(profile)?;
    let threads = profile
        .get_mut("threads")
        .and_then(Value::as_array_mut)
        .context("profile threads must be an array")?;
    let mut replaced = 0;
    for thread in threads {
        let function_symbols = function_symbols(thread, &profile_libs, &symbol_lookup)?;
        replaced += apply_function_symbols(thread, &function_symbols)?;
    }
    Ok(replaced)
}

fn symbol_lookup_by_lib(
    symbols: &SymbolSidecar,
) -> Result<BTreeMap<LibKey, BTreeMap<u64, String>>> {
    let mut lookup = BTreeMap::new();
    for lib in &symbols.data {
        let key = LibKey::new(&lib.debug_name, &lib.code_id);
        let lib_lookup = lookup.entry(key).or_insert_with(BTreeMap::new);
        for (rva, symbol_index) in &lib.known_addresses {
            let symbol = lib
                .symbol_table
                .get(*symbol_index)
                .with_context(|| format!("sidecar symbol index {symbol_index} out of range"))?;
            let name = symbols
                .string_table
                .get(symbol.symbol)
                .with_context(|| format!("sidecar string index {} out of range", symbol.symbol))?;
            match lib_lookup.entry(*rva) {
                Entry::Vacant(entry) => {
                    entry.insert(name.clone());
                }
                Entry::Occupied(entry) if entry.get() == name => {}
                Entry::Occupied(_) => {
                    bail!("sidecar maps address {rva} to multiple symbols");
                }
            }
        }
    }
    Ok(lookup)
}

fn profile_libs(profile: &Value) -> Result<Vec<Option<LibKey>>> {
    let libs = profile
        .get("libs")
        .and_then(Value::as_array)
        .context("profile libs must be an array")?;
    Ok(libs
        .iter()
        .map(|lib| {
            let debug_name = lib.get("debugName").and_then(Value::as_str)?;
            let code_id = lib.get("codeId").and_then(Value::as_str)?;
            Some(LibKey::new(debug_name, code_id))
        })
        .collect())
}

fn function_symbols(
    thread: &Value,
    profile_libs: &[Option<LibKey>],
    symbol_lookup: &BTreeMap<LibKey, BTreeMap<u64, String>>,
) -> Result<BTreeMap<usize, String>> {
    let resource_libs = array_at(thread, &["resourceTable", "lib"])?;
    let frame_addresses = array_at(thread, &["frameTable", "address"])?;
    let frame_funcs = array_at(thread, &["frameTable", "func"])?;
    let func_resources = array_at(thread, &["funcTable", "resource"])?;
    if frame_addresses.len() != frame_funcs.len() {
        bail!("frameTable address and func lengths differ");
    }

    let mut names = BTreeMap::new();
    for (frame_idx, frame_func) in frame_funcs.iter().enumerate() {
        let Some(address) = frame_addresses[frame_idx].as_u64() else {
            continue;
        };
        let Some(func_idx) = value_as_usize(frame_func, "frameTable.func")? else {
            continue;
        };
        let Some(resource_value) = func_resources.get(func_idx) else {
            continue;
        };
        let Some(resource_idx) = value_as_usize(resource_value, "funcTable.resource")? else {
            continue;
        };
        let Some(lib_value) = resource_libs.get(resource_idx) else {
            continue;
        };
        let Some(lib_idx) = value_as_usize(lib_value, "resourceTable.lib")? else {
            continue;
        };
        let Some(Some(lib_key)) = profile_libs.get(lib_idx) else {
            continue;
        };
        let Some(lib_symbols) = symbol_lookup.get(lib_key) else {
            continue;
        };
        let Some(name) = lib_symbols.get(&address) else {
            continue;
        };
        match names.entry(func_idx) {
            Entry::Vacant(entry) => {
                entry.insert(name.clone());
            }
            Entry::Occupied(entry) if entry.get() == name => {}
            Entry::Occupied(_) => {
                bail!("profile function {func_idx} maps to multiple symbols");
            }
        }
    }
    Ok(names)
}

fn apply_function_symbols(thread: &mut Value, names: &BTreeMap<usize, String>) -> Result<usize> {
    let mut assignments = BTreeMap::new();
    {
        let string_array = thread
            .pointer_mut("/stringArray")
            .and_then(Value::as_array_mut)
            .context("thread stringArray must be an array")?;
        let mut string_indexes: BTreeMap<String, usize> = string_array
            .iter()
            .enumerate()
            .filter_map(|(idx, value)| value.as_str().map(|string| (string.to_owned(), idx)))
            .collect();
        for (func_idx, name) in names {
            let name_idx = intern_string(string_array, &mut string_indexes, name);
            assignments.insert(*func_idx, name_idx);
        }
    }

    let func_names = thread
        .pointer_mut("/funcTable/name")
        .and_then(Value::as_array_mut)
        .context("thread funcTable.name must be an array")?;
    let mut replaced = 0;
    for (func_idx, name_idx) in assignments {
        let current = func_names
            .get_mut(func_idx)
            .with_context(|| format!("funcTable.name index {func_idx} out of range"))?;
        let encoded = u64::try_from(name_idx).context("string index does not fit u64")?;
        if current.as_u64() != Some(encoded) {
            *current = Value::from(encoded);
            replaced += 1;
        }
    }
    Ok(replaced)
}

fn array_at<'a>(value: &'a Value, path: &[&str]) -> Result<&'a Vec<Value>> {
    let mut current = value;
    for segment in path {
        current = current
            .get(*segment)
            .with_context(|| format!("missing profile field {}", path.join(".")))?;
    }
    current
        .as_array()
        .with_context(|| format!("profile field {} must be an array", path.join(".")))
}

fn value_as_usize(value: &Value, field: &str) -> Result<Option<usize>> {
    let Some(index) = value.as_u64() else {
        return Ok(None);
    };
    usize::try_from(index)
        .with_context(|| format!("{field} index does not fit usize"))
        .map(Some)
}

fn intern_string(
    string_array: &mut Vec<Value>,
    string_indexes: &mut BTreeMap<String, usize>,
    string: &str,
) -> usize {
    match string_indexes.entry(string.to_owned()) {
        Entry::Occupied(entry) => *entry.get(),
        Entry::Vacant(entry) => {
            let idx = string_array.len();
            string_array.push(Value::from(string));
            entry.insert(idx);
            idx
        }
    }
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<(Option<i32>, bool)> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().context("poll samply child")? {
            return Ok((status.code(), false));
        }
        if start.elapsed() >= timeout {
            child.kill().context("kill timed-out samply child")?;
            let _ = child.wait();
            return Ok((None, true));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub(crate) fn run(params: &ProfileParams, project: &ProjectConfig, root: &Path) -> Result<()> {
    let paths = RunPaths::new(&params.data_dir, &params.run_id);
    let slow = slow::load_report(&paths, &params.run_id)?;
    let (plan, _) = evidence::read_matrix(&paths, &params.run_id)?;
    let lane = plan
        .lanes
        .iter()
        .find(|lane| lane.name == params.lane)
        .with_context(|| format!("lane {} has no measured inventory", params.lane))?;
    let out_root = paths.profiles_dir(&params.lane);
    let output = ProfileOutput::claim(&out_root)?;
    output.ensure_unused()?;
    ensure_source(root, &plan.commit)?;
    let expected = selected_profile_identities(&slow, &params.lane, params.limit);
    validate_capture_paths(&out_root, &expected)?;
    let target_dir = params.target_root.join(&params.lane);
    let listed = lane
        .runner
        .command(NextestAction::List, &inventory_args(&lane.arguments)?)?
        .current_dir(root)
        .env("CARGO_TARGET_DIR", target_dir)
        .output()
        .context("list measured profile selection")?;
    ensure!(
        listed.status.success(),
        "profile inventory failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let suites = parse_list(&String::from_utf8(listed.stdout).context("profile inventory UTF-8")?)?;
    let staging = output.begin()?;
    let mut isolated = Vec::new();
    let program = project.tools.program("samply");
    for (suite_name, test_name) in &expected {
        ensure_source(root, &plan.commit)?;
        let suite = suites.get(suite_name).with_context(|| {
            format!("measured suite {suite_name} is missing from profile inventory")
        })?;
        let dir = staging.path().join(sanitize(suite_name));
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let out = capture_path(staging.path(), suite_name, test_name);
        ensure!(
            !out.exists(),
            "profile output already exists: {}",
            out.display()
        );
        let execution_log = NamedTempFile::new().context("create test execution log")?;
        let mut cmd = samply_command(
            program,
            &out,
            &suite.binary_path,
            test_name,
            execution_log.path(),
        );
        cmd.current_dir(&suite.cwd)
            .envs(&lane.runner.env)
            .env("KITHARA_TEST_CLOCK_MEASUREMENT", "1");
        let clock = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                bail!(
                    "{program} not found on PATH - install with `{}`",
                    project.tools.install_hint("samply", "cargo install samply")
                )
            }
            Err(err) => return Err(err).context("spawn samply"),
        };
        let (exit_code, timed_out) =
            wait_with_timeout(&mut child, Duration::from_secs(params.timeout_secs))?;
        let secs = clock.elapsed().as_secs_f64();
        let (symbolicated, profile_sha256) = if timed_out || !out.is_file() {
            (0, None)
        } else {
            let symbolicated = symbolicate_profile_file(&out)?;
            let bytes = fs::read(&out).context("read finalized capture")?;
            (symbolicated, Some(hex::encode(Sha256::digest(&bytes))))
        };
        println!(
            "[perf profile] {suite_name} {test_name}: {secs:.1}s exit={exit_code:?} timed_out={timed_out} symbolicated={symbolicated}"
        );
        let execution =
            fs::read_to_string(execution_log.path()).context("read test execution log")?;
        isolated.push(IsolatedRun {
            profile_sha256,
            execution,
            secs,
            exit_code,
            timed_out,
            suite: suite_name.clone(),
            name: test_name.clone(),
            profile_path: out,
        });
    }
    let selection = ProfileSelection {
        threshold_ms: slow.threshold_ms,
        run_id: params.run_id.clone(),
        commit: plan.commit.clone(),
        lane: params.lane.clone(),
        limit: params.limit,
        selected: expected,
    };
    output.publish(staging, isolated, &selection, root)?;
    Ok(())
}

pub(crate) fn validate_profiles(
    runs: &[IsolatedRun],
    expected: &[(String, String)],
    profiles: &Path,
    top: usize,
    frame_prefix: &str,
) -> Result<BTreeMap<(String, String), ProfileSummary>> {
    validate_profile_identities(runs, expected)?;
    let profiles = std::path::absolute(profiles).context("resolve profile directory")?;
    validate_capture_paths(&profiles, expected)?;
    let mut captures = HashSet::new();
    let mut summaries = BTreeMap::new();
    for run in runs {
        ensure!(
            run.profile_path == capture_path(&profiles, &run.suite, &run.name),
            "profile path does not match identity {} {}",
            run.suite,
            run.name
        );
        ensure!(
            run.exit_code == Some(0) && !run.timed_out,
            "incomplete profile for {} {}: exit={:?}, timed_out={}",
            run.suite,
            run.name,
            run.exit_code,
            run.timed_out,
        );
        let expected_execution = format!("ok {}", run.name);
        ensure!(
            run.execution
                .lines()
                .eq(std::iter::once(expected_execution.as_str())),
            "profile has no single successful test execution for {} {}",
            run.suite,
            run.name
        );
        let capture = Handle::from_path(&run.profile_path).context("open sampled profile")?;
        let mut file = capture.as_file();
        let mut json = String::new();
        file.read_to_string(&mut json)
            .context("read sampled profile")?;
        let digest = hex::encode(Sha256::digest(json.as_bytes()));
        ensure!(
            run.profile_sha256.as_deref() == Some(digest.as_str()),
            "profile digest mismatch for {} {}",
            run.suite,
            run.name
        );
        ensure!(
            captures.insert(capture),
            "profile file reused for {} {}",
            run.suite,
            run.name
        );
        let summary = gecko::summarize(&json, top, frame_prefix)
            .with_context(|| format!("invalid capture for {} {}", run.suite, run.name))?;
        summaries.insert((run.suite.clone(), run.name.clone()), summary);
    }
    Ok(summaries)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use kithara_devtools_context::common::init_git_repo;

    use super::*;

    #[test]
    fn final_source_failure_does_not_publish_profile_metadata() {
        for change_head in [false, true] {
            let source = tempfile::tempdir().expect("source fixture");
            fs::write(source.path().join("source"), "initial").expect("source file");
            let commit = init_git_repo(source.path(), &["source"]);
            let profiles = tempfile::tempdir().expect("profile fixture");
            let output = ProfileOutput::claim(profiles.path()).expect("output claim");
            let staging = output.begin().expect("private attempt");
            let capture = sampled_profile(staging.path(), "suite", "offender");
            let runs = vec![isolated("suite", "offender", capture.clone())];
            let selection = ProfileSelection {
                threshold_ms: 1000.0,
                limit: None,
                commit,
                lane: "flash-on-http".to_owned(),
                run_id: "run".to_owned(),
                selected: vec![identity("suite", "offender")],
            };
            validate_profiles(&runs, &selection.selected, staging.path(), 0, "")
                .expect("complete capture before final source check");
            ensure_source(source.path(), &selection.commit).expect("initial source pin");
            if change_head {
                let status = Command::new("git")
                    .args([
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--allow-empty",
                        "--no-verify",
                        "-qm",
                        "changed",
                    ])
                    .current_dir(source.path())
                    .status()
                    .expect("advance fixture source");
                assert!(status.success());
            } else {
                fs::write(source.path().join("source"), "changed").expect("dirty source");
            }
            let source_error = ensure_source(source.path(), &selection.commit)
                .expect_err("source changed during capture");
            let error = output
                .publish(staging, runs, &selection, source.path())
                .expect_err("final source check must block qualification");
            assert_eq!(error.to_string(), source_error.to_string());
            assert!(!evidence_dir(profiles.path()).exists());
            assert!(!capture.exists());
        }
    }

    #[test]
    fn empty_recollection_preserves_qualified_profile_evidence() {
        let source = tempfile::tempdir().expect("source fixture");
        fs::write(source.path().join("source"), "initial").expect("source file");
        let commit = init_git_repo(source.path(), &["source"]);
        let profiles = tempfile::tempdir().expect("profile fixture");
        let output = ProfileOutput::claim(profiles.path()).expect("output claim");
        let staging = output.begin().expect("private attempt");
        let capture = sampled_profile(staging.path(), "suite", "offender");
        let runs = vec![isolated("suite", "offender", capture)];
        let selection = ProfileSelection {
            limit: None,
            commit,
            lane: "flash-on-http".to_owned(),
            run_id: "run".to_owned(),
            selected: vec![identity("suite", "offender")],
            threshold_ms: 1000.0,
        };
        output
            .publish(staging, runs, &selection, source.path())
            .expect("qualified original evidence");
        let committed = evidence_dir(profiles.path());
        let paths = [
            committed.join("isolated.json"),
            committed.join("selection.json"),
            capture_path(&committed, "suite", "offender"),
        ];
        let original: Vec<_> = paths
            .iter()
            .map(|path| fs::read(path).expect("original evidence"))
            .collect();
        validate_profiles(&[], &[], &committed, 0, "").expect("empty clean-lane evidence");
        let error = output
            .begin()
            .expect_err("empty recollection cannot replace qualified evidence");
        assert_eq!(
            error.to_string(),
            format!("profile evidence already exists: {}", committed.display())
        );
        for (path, bytes) in paths.iter().zip(original) {
            assert_eq!(fs::read(path).expect("preserved evidence"), bytes);
        }
    }

    #[test]
    fn empty_capture_cannot_complete_collection() {
        let temp = tempfile::tempdir().expect("profile fixture");
        let output = sampled_profile(temp.path(), "suite", "offender");
        fs::write(&output, r#"{"meta":{"interval":1.0},"threads":[]}"#)
            .expect("empty sampler output");
        let run = isolated("suite", "offender", output);
        assert!(
            validate_profiles(&[run], &[identity("suite", "offender")], temp.path(), 0, "")
                .is_err()
        );
    }

    #[test]
    fn unsuccessful_profile_cannot_complete_collection() {
        let temp = tempfile::tempdir().expect("profile fixture");
        let output = sampled_profile(temp.path(), "suite", "offender");
        let mut run = isolated("suite", "offender", output.clone());
        let expected = [identity("suite", "offender")];
        validate_profiles(std::slice::from_ref(&run), &expected, temp.path(), 0, "")
            .expect("complete profile");
        run.exit_code = Some(1);
        assert!(
            validate_profiles(std::slice::from_ref(&run), &expected, temp.path(), 0, "").is_err()
        );
        run.exit_code = Some(0);
        run.timed_out = true;
        assert!(
            validate_profiles(std::slice::from_ref(&run), &expected, temp.path(), 0, "").is_err()
        );
        run.timed_out = false;
        fs::remove_file(output).expect("remove capture");
        assert!(validate_profiles(&[run], &expected, temp.path(), 0, "").is_err());
    }

    pub(super) fn identity(suite: &str, name: &str) -> (String, String) {
        (suite.to_owned(), name.to_owned())
    }

    pub(super) fn isolated(suite: &str, name: &str, profile_path: PathBuf) -> IsolatedRun {
        IsolatedRun {
            profile_sha256: Some(hex::encode(Sha256::digest(
                fs::read(&profile_path).expect("capture bytes"),
            ))),
            execution: format!("ok {name}\n"),
            exit_code: Some(0),
            profile_path,
            name: name.to_owned(),
            suite: suite.to_owned(),
            timed_out: false,
            secs: 1.5,
        }
    }

    pub(super) fn sampled_profile(profiles: &Path, suite: &str, name: &str) -> PathBuf {
        let output = capture_path(profiles, suite, name);
        fs::create_dir_all(output.parent().expect("suite directory"))
            .expect("create suite directory");
        let profile = serde_json::json!({
            "meta": {"interval": 1.0},
            "threads": [{
                "samples": {"stack": [0], "threadCPUDelta": [0]},
                "stackTable": {"frame": [0], "prefix": [null]},
                "frameTable": {"func": [0]},
                "funcTable": {"name": [0]},
                "stringArray": [name]
            }]
        });
        fs::write(&output, profile.to_string()).expect("sampled profile");
        output
    }

    fn lane_stat(max_ms: f64) -> slow::LaneStat {
        slow::LaneStat {
            median_ms: max_ms,
            min_ms: max_ms,
            max_ms,
            repeats: 3,
            failed: 0,
            clocks: BTreeMap::new(),
        }
    }

    fn slow_test(suite: &str, name: &str, lane: &str, max_ms: f64) -> slow::SlowTest {
        let mut lanes = BTreeMap::new();
        lanes.insert(lane.to_owned(), lane_stat(max_ms));
        slow::SlowTest {
            suite: suite.to_owned(),
            name: name.to_owned(),
            lanes,
            rank_score: max_ms,
        }
    }

    fn two_lane_slow_report() -> slow::SlowReport {
        slow::SlowReport {
            run_id: "run".to_owned(),
            threshold_ms: 1000.0,
            primary_lane: "flash-on-http".to_owned(),
            tests: vec![
                slow_test("s", "slow_a", "flash-on-http", 3000.0),
                slow_test("s", "slow_b", "flash-on-http", 2000.0),
                slow_test("s", "other_lane", "flash-off-http", 4000.0),
            ],
        }
    }

    #[test]
    fn empty_isolated_runs_cannot_complete_collection() {
        let temp = tempfile::tempdir().expect("profile fixture");
        let expected = [identity("s", "slow_a")];
        assert!(validate_profiles(&[], &expected, temp.path(), 0, "").is_err());
        validate_profiles(&[], &[], temp.path(), 0, "").expect("no slow tests need no captures");
    }

    #[test]
    fn subset_duplicate_and_unexpected_captures_cannot_complete_collection() {
        let temp = tempfile::tempdir().expect("profile fixture");
        let first = sampled_profile(temp.path(), "s", "slow_a");
        let second = sampled_profile(temp.path(), "s", "slow_b");
        let expected = [identity("s", "slow_a"), identity("s", "slow_b")];
        let subset = [isolated("s", "slow_a", first.clone())];
        assert!(validate_profiles(&subset, &expected, temp.path(), 0, "").is_err());

        let duplicate = [
            isolated("s", "slow_a", first.clone()),
            isolated("s", "slow_a", second.clone()),
        ];
        assert!(
            validate_profiles(&duplicate, &[identity("s", "slow_a")], temp.path(), 0, "").is_err()
        );

        let unexpected = [
            isolated("s", "slow_a", first.clone()),
            isolated("s", "other", second.clone()),
        ];
        assert!(
            validate_profiles(&unexpected, &[identity("s", "slow_a")], temp.path(), 0, "").is_err()
        );
    }

    #[test]
    fn distinct_identities_cannot_reuse_one_capture() {
        let temp = tempfile::tempdir().expect("profile fixture");
        let capture = sampled_profile(temp.path(), "s", "slow_a");
        let expected = [identity("s", "slow_a"), identity("s", "slow_b")];
        let reused = [
            isolated("s", "slow_a", capture.clone()),
            isolated("s", "slow_b", capture.clone()),
        ];
        assert!(validate_profiles(&reused, &expected, temp.path(), 0, "").is_err());
    }

    #[test]
    fn capture_paths_and_contents_must_belong_to_distinct_identities() {
        let temp = tempfile::tempdir().expect("profile fixture");
        let first = sampled_profile(temp.path(), "s", "slow_a");
        let second = sampled_profile(temp.path(), "s", "slow_b");
        let expected = [identity("s", "slow_a"), identity("s", "slow_b")];
        let swapped = [
            isolated("s", "slow_a", second.clone()),
            isolated("s", "slow_b", first.clone()),
        ];
        assert!(validate_profiles(&swapped, &expected, temp.path(), 0, "").is_err());

        let mut runs = [
            isolated("s", "slow_a", first.clone()),
            isolated("s", "slow_b", second.clone()),
        ];
        validate_profiles(&runs, &expected, temp.path(), 0, "").expect("distinct captures");
        fs::copy(&first, &second).expect("copy capture");
        assert!(validate_profiles(&runs, &expected, temp.path(), 0, "").is_err());
        runs[1].profile_sha256 = runs[0].profile_sha256.clone();
        validate_profiles(&runs, &expected, temp.path(), 0, "")
            .expect("identical independent captures");
        fs::remove_file(&second).expect("remove copied capture");
        fs::hard_link(&first, &second).expect("alias capture");
        assert!(validate_profiles(&runs, &expected, temp.path(), 0, "").is_err());
    }

    #[test]
    fn full_and_pilot_selections_match_lane_slow_identities() {
        let slow = two_lane_slow_report();
        let full = lane_slow_identities(&slow, "flash-on-http");
        assert_eq!(full, [identity("s", "slow_a"), identity("s", "slow_b")]);
        assert_eq!(
            expected_profile_identities(
                &slow,
                "flash-on-http",
                &ProfileSelection {
                    threshold_ms: 1000.0,
                    run_id: "run".to_owned(),
                    commit: "source".to_owned(),
                    lane: "flash-on-http".to_owned(),
                    limit: None,
                    selected: full.clone(),
                },
                "source"
            )
            .expect("full selection"),
            full
        );

        let temp = tempfile::tempdir().expect("profile fixture");
        let first = sampled_profile(temp.path(), "s", "slow_a");
        let second = sampled_profile(temp.path(), "s", "slow_b");
        let complete = [
            isolated("s", "slow_a", first.clone()),
            isolated("s", "slow_b", second.clone()),
        ];
        validate_profiles(&complete, &full, temp.path(), 0, "").expect("full capture");

        let recorded = ProfileSelection {
            threshold_ms: 1000.0,
            run_id: "run".to_owned(),
            commit: "source".to_owned(),
            lane: "flash-on-http".to_owned(),
            limit: NonZeroUsize::new(1),
            selected: vec![identity("s", "slow_a")],
        };
        let pilot = expected_profile_identities(&slow, "flash-on-http", &recorded, "source")
            .expect("pilot");
        assert_eq!(pilot, [identity("s", "slow_a")]);
        validate_profiles(&complete[..1], &pilot, temp.path(), 0, "").expect("pilot capture");
        assert!(validate_profiles(&complete[..1], &full, temp.path(), 0, "").is_err());
    }

    #[test]
    fn recorded_selection_must_match_lane_limit_and_slow_prefix() {
        let slow = two_lane_slow_report();
        let wrong_lane = ProfileSelection {
            threshold_ms: 1000.0,
            run_id: "run".to_owned(),
            commit: "source".to_owned(),
            lane: "flash-off-http".to_owned(),
            limit: None,
            selected: vec![identity("s", "slow_a"), identity("s", "slow_b")],
        };
        assert!(
            expected_profile_identities(&slow, "flash-on-http", &wrong_lane, "source").is_err()
        );

        let forged = ProfileSelection {
            threshold_ms: 1000.0,
            run_id: "run".to_owned(),
            commit: "source".to_owned(),
            lane: "flash-on-http".to_owned(),
            limit: NonZeroUsize::new(1),
            selected: vec![identity("s", "slow_b")],
        };
        assert!(expected_profile_identities(&slow, "flash-on-http", &forged, "source").is_err());
    }

    #[test]
    fn sanitized_path_collisions_are_rejected_before_collection() {
        let temp = tempfile::tempdir().expect("profile fixture");
        for expected in [
            [identity("s", "one::two"), identity("s", "one__two")],
            [identity("s::one", "test"), identity("s__one", "test")],
        ] {
            assert!(validate_capture_paths(temp.path(), &expected).is_err());
        }
        assert_eq!(
            fs::read_dir(temp.path()).expect("output directory").count(),
            0
        );
    }

    #[test]
    fn libtest_log_distinguishes_one_pass_from_zero_execution() {
        let binary = std::env::current_exe().expect("test binary");
        for (name, expected) in [
            (
                "gecko::tests::classifies_on_and_off_cpu",
                "ok gecko::tests::classifies_on_and_off_cpu\n",
            ),
            ("no_such_profile_test", ""),
        ] {
            let log = NamedTempFile::new().expect("execution log");
            let output = Command::new(&binary)
                .arg(name)
                .arg("--exact")
                .arg("--nocapture")
                .arg("--logfile")
                .arg(log.path())
                .output()
                .expect("run exact test");
            assert!(output.status.success());
            assert_eq!(
                fs::read_to_string(log.path()).expect("libtest log"),
                expected
            );
        }
    }

    #[test]
    fn cached_slow_report_requires_raw_matrix_before_listing() {
        let temp = tempfile::tempdir().expect("profile fixture");
        let paths = RunPaths::new(temp.path(), "run");
        fs::create_dir(&paths.run_dir).expect("run directory");
        fs::write(
            paths.slow_json(),
            r#"{"run_id":"run","threshold_ms":1000,"primary_lane":"flash-on-http","tests":[]}"#,
        )
        .expect("cached slow report");
        let params = ProfileParams {
            limit: None,
            data_dir: temp.path().to_owned(),
            target_root: temp.path().join("targets"),
            lane: "flash-on-http".to_owned(),
            run_id: "run".to_owned(),
            timeout_secs: 1,
        };

        let error = run(&params, &ProjectConfig::default(), temp.path())
            .expect_err("cached statistics cannot authorize profile execution");

        assert!(format!("{error:#}").contains("matrix.json"));
        assert!(!params.target_root.exists());
        assert!(!paths.profiles_dir(&params.lane).exists());
    }

    #[test]
    fn samply_command_shape() {
        let cmd = samply_command(
            "samply",
            Path::new("/out/p.profile.json"),
            Path::new("/bin/suite_light-abc"),
            "offline::gapless",
            Path::new("/out/execution.log"),
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert_eq!(cmd.get_program().to_string_lossy(), "samply");
        assert_eq!(
            args,
            [
                "record",
                "--unstable-presymbolicate",
                "--save-only",
                "--output",
                "/out/p.profile.json",
                "--",
                "/bin/suite_light-abc",
                "offline::gapless",
                "--exact",
                "--nocapture",
                "--logfile",
                "/out/execution.log"
            ]
        );
    }

    #[test]
    fn samply_command_uses_the_configured_program() {
        let cmd = samply_command(
            "/opt/pinned/bin/samply",
            Path::new("/tmp/out.json"),
            Path::new("/tmp/suite"),
            "case",
            Path::new("/tmp/execution.log"),
        );

        assert_eq!(
            cmd.get_program(),
            std::ffi::OsStr::new("/opt/pinned/bin/samply")
        );
    }

    #[test]
    fn symbolicates_function_names_from_samply_sidecar() {
        let mut profile = serde_json::json!({
            "libs": [
                {
                    "debugName": "demo_bin",
                    "codeId": "ABCDEF"
                },
                {
                    "debugName": "libsystem_kernel.dylib",
                    "codeId": "123456"
                }
            ],
            "threads": [{
                "resourceTable": {
                    "lib": [0, 1]
                },
                "frameTable": {
                    "address": [4660, 4660],
                    "func": [0, 1]
                },
                "funcTable": {
                    "name": [0, 0],
                    "resource": [0, 1]
                },
                "stringArray": [
                    "0x1234",
                    "demo_bin",
                    "libsystem_kernel.dylib"
                ]
            }]
        });
        let symbols: SymbolSidecar = serde_json::from_value(serde_json::json!({
            "string_table": [
                "UNKNOWN",
                "demo_mod::do_work",
                "__psynch_cvwait"
            ],
            "data": [
                {
                    "debug_name": "demo_bin",
                    "code_id": "abcdef",
                    "symbol_table": [
                        { "symbol": 1 }
                    ],
                    "known_addresses": [[4660, 0]]
                },
                {
                    "debug_name": "libsystem_kernel.dylib",
                    "code_id": "123456",
                    "symbol_table": [
                        { "symbol": 2 }
                    ],
                    "known_addresses": [[4660, 0]]
                }
            ]
        }))
        .expect("deserialize symbols");

        let replaced =
            symbolicate_profile_json_value(&mut profile, &symbols).expect("symbolicate profile");

        assert_eq!(replaced, 2);
        let thread = &profile["threads"][0];
        let strings = thread["stringArray"].as_array().expect("strings");
        let names = thread["funcTable"]["name"].as_array().expect("names");
        let first_name =
            usize::try_from(names[0].as_u64().expect("first name index")).expect("usize");
        let second_name =
            usize::try_from(names[1].as_u64().expect("second name index")).expect("usize");
        assert_eq!(strings[first_name], "demo_mod::do_work");
        assert_eq!(strings[second_name], "__psynch_cvwait");
        assert_eq!(strings[0], "0x1234");
    }
}

#[cfg(test)]
#[path = "../tests/contracts/profile_publication.rs"]
mod publication_tests;
