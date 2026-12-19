use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools_context::common::project::ProjectConfig;
use kithara_devtools_test::{NextestAction, inventory_args};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    evidence,
    lanes::{RunPaths, sanitize},
    list::parse_list,
    matrix::ensure_source,
    slow,
};

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct IsolatedRun {
    pub(crate) exit_code: Option<i32>,
    pub(crate) profile_path: PathBuf,
    pub(crate) name: String,
    pub(crate) suite: String,
    pub(crate) timed_out: bool,
    pub(crate) secs: f64,
}

pub(crate) struct ProfileParams {
    pub(crate) limit: Option<usize>,
    pub(crate) data_dir: PathBuf,
    pub(crate) target_root: PathBuf,
    pub(crate) lane: String,
    pub(crate) run_id: String,
    pub(crate) timeout_secs: u64,
}

pub(crate) fn samply_command(program: &str, out: &Path, binary: &Path, test: &str) -> Command {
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
        .arg("--nocapture");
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
    ensure_source(root, &plan.commit)?;
    let lane = plan
        .lanes
        .iter()
        .find(|lane| lane.name == params.lane)
        .with_context(|| format!("lane {} has no measured inventory", params.lane))?;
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
    let out_root = paths.profiles_dir(&params.lane);
    let mut isolated = Vec::new();
    let selected = slow
        .tests
        .iter()
        .filter(|test| {
            test.lanes
                .get(&params.lane)
                .is_some_and(|stat| stat.max_ms >= slow.threshold_ms)
        })
        .take(params.limit.unwrap_or(usize::MAX));
    let program = project.tools.program("samply");
    for test in selected {
        ensure_source(root, &plan.commit)?;
        let suite = suites.get(&test.suite).with_context(|| {
            format!(
                "measured suite {} is missing from profile inventory",
                test.suite
            )
        })?;
        let dir = out_root.join(sanitize(&test.suite));
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let out = dir.join(format!("{}.profile.json", sanitize(&test.name)));
        ensure!(
            !out.exists(),
            "profile output already exists: {}",
            out.display()
        );
        let mut cmd = samply_command(program, &out, &suite.binary_path, &test.name);
        cmd.current_dir(&suite.cwd)
            .envs(&lane.runner.env)
            .env("KITHARA_TEST_CLOCK_MEASUREMENT", "1");
        let clock = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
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
        let symbolicated = if timed_out || !out.is_file() {
            0
        } else {
            symbolicate_profile_file(&out)?
        };
        println!(
            "[perf profile] {} {}: {secs:.1}s exit={exit_code:?} timed_out={timed_out} symbolicated={symbolicated}",
            test.suite, test.name
        );
        isolated.push(IsolatedRun {
            secs,
            exit_code,
            timed_out,
            suite: test.suite.clone(),
            name: test.name.clone(),
            profile_path: out,
        });
    }
    fs::create_dir_all(&out_root).with_context(|| format!("create {}", out_root.display()))?;
    let json = serde_json::to_vec_pretty(&isolated).context("serialize isolated runs")?;
    fs::write(out_root.join("isolated.json"), json).context("write isolated.json")?;
    validate_profiles(&isolated)?;
    ensure_source(root, &plan.commit)?;
    Ok(())
}

pub(crate) fn validate_profiles(runs: &[IsolatedRun]) -> Result<()> {
    for run in runs {
        ensure!(
            run.exit_code == Some(0) && !run.timed_out && run.profile_path.is_file(),
            "incomplete profile for {} {}: exit={:?}, timed_out={}, path={}",
            run.suite,
            run.name,
            run.exit_code,
            run.timed_out,
            run.profile_path.display()
        );
        let json = fs::read_to_string(&run.profile_path).context("read sampled profile")?;
        crate::gecko::summarize(&json, 0, "")
            .with_context(|| format!("invalid capture for {} {}", run.suite, run.name))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn empty_capture_cannot_complete_collection() {
        let output = tempfile::NamedTempFile::new().expect("profile output");
        fs::write(output.path(), r#"{"meta":{"interval":1.0},"threads":[]}"#)
            .expect("empty sampler output");
        let run = IsolatedRun {
            exit_code: Some(0),
            profile_path: output.path().to_owned(),
            name: "offender".to_owned(),
            suite: "suite".to_owned(),
            timed_out: false,
            secs: 1.5,
        };
        assert!(validate_profiles(&[run]).is_err());
    }

    #[test]
    fn unsuccessful_profile_cannot_complete_collection() {
        let output = tempfile::NamedTempFile::new().expect("profile output");
        fs::write(
            output.path(),
            r#"{
            "meta":{"interval":1.0},
            "threads":[{
                "samples":{"stack":[0]},
                "stackTable":{"frame":[0],"prefix":[null]},
                "frameTable":{"func":[0]},
                "funcTable":{"name":[0]},
                "stringArray":["worker"]
            }]
        }"#,
        )
        .expect("sampled profile");
        let mut run = IsolatedRun {
            exit_code: Some(0),
            profile_path: output.path().to_owned(),
            name: "offender".to_owned(),
            suite: "suite".to_owned(),
            timed_out: false,
            secs: 1.5,
        };
        validate_profiles(std::slice::from_ref(&run)).expect("complete profile");
        run.exit_code = Some(1);
        assert!(validate_profiles(std::slice::from_ref(&run)).is_err());
        run.exit_code = Some(0);
        run.timed_out = true;
        assert!(validate_profiles(std::slice::from_ref(&run)).is_err());
        run.timed_out = false;
        run.profile_path = output.path().with_extension("missing");
        assert!(validate_profiles(&[run]).is_err());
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
                "--nocapture"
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
