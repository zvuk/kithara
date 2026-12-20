use std::{
    collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry, hash_map::DefaultHasher},
    fs::{self, File},
    hash::{Hash, Hasher},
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
    profiles.join(relative_capture_path(suite, name))
}

pub(crate) fn relative_capture_path(suite: &str, name: &str) -> PathBuf {
    PathBuf::from(sanitize(suite)).join(format!("{}.profile.json", sanitize(name)))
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
        isolated: Vec<IsolatedRun>,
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
            profile_path: relative_capture_path(suite_name, test_name),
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
    let mut captures: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut summaries = BTreeMap::new();
    for run in runs {
        ensure!(
            run.profile_path == relative_capture_path(&run.suite, &run.name),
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
        let path = profiles.join(&run.profile_path);
        let capture = Handle::from_path(&path).context("open sampled profile")?;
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
        let mut identity = DefaultHasher::new();
        capture.hash(&mut identity);
        let candidates = captures.entry(identity.finish()).or_default();
        for previous in candidates.iter() {
            let previous =
                Handle::from_path(previous).context("compare sampled profile identity")?;
            ensure!(
                previous != capture,
                "profile file reused for {} {}",
                run.suite,
                run.name
            );
        }
        candidates.push(path);
        let summary = gecko::summarize(&json, top, frame_prefix)
            .with_context(|| format!("invalid capture for {} {}", run.suite, run.name))?;
        summaries.insert((run.suite.clone(), run.name.clone()), summary);
    }
    Ok(summaries)
}

#[cfg(test)]
#[path = "../tests/contracts/profile.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/contracts/profile_publication.rs"]
mod publication_tests;
