use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

use anyhow::{Context, Result, bail};
use kithara_devtools_context::{consts::MAX_INVENTORY_CASES, verdict::ChildFailure};
use serde::Deserialize;

use super::{NextestAction, ResolvedLane};

pub(super) fn admit_expected(
    lane: &ResolvedLane,
    caller: &[String],
    root: &Path,
    expected_path: &Path,
) -> Result<()> {
    let expected = read_expected(expected_path)?;
    let selected = list_selection(lane, caller, root)?;
    admit_selected(expected_path, &expected, &selected)
}

/// Check `--expected-tests` against an archive inventory.
pub(super) fn admit_expected_from_archive(
    lane: &ResolvedLane,
    caller: &[String],
    root: &Path,
    expected_path: &Path,
    archive: &Path,
) -> Result<()> {
    let expected = read_expected(expected_path)?;
    let selected = list_selection_from_archive(lane, caller, root, archive)?;
    admit_selected(expected_path, &expected, &selected)
}

fn admit_selected(
    expected_path: &Path,
    expected: &BTreeSet<TestId>,
    selected: &BTreeSet<TestId>,
) -> Result<()> {
    if expected != selected {
        let missing = expected.difference(selected).collect::<Vec<_>>();
        let unexpected = selected.difference(expected).collect::<Vec<_>>();
        let rows = |tests: &[&TestId]| {
            tests
                .iter()
                .map(|(binary, name)| format!("{binary}\t{name}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        bail!(
            "test selection differs from {}: expected {}, selected {}\nmissing ({}):\n{}\nunexpected ({}):\n{}",
            expected_path.display(),
            expected.len(),
            selected.len(),
            missing.len(),
            rows(&missing),
            unexpected.len(),
            rows(&unexpected),
        );
    }
    Ok(())
}

pub(super) fn list_selection(
    lane: &ResolvedLane,
    caller: &[String],
    root: &Path,
) -> Result<BTreeSet<TestId>> {
    list_with(
        lane,
        root,
        lane.command(NextestAction::List, &inventory_args(caller)?)?,
    )
}

/// List the tests an archive selects, without compiling the suite.
pub(super) fn list_selection_from_archive(
    lane: &ResolvedLane,
    caller: &[String],
    root: &Path,
    archive: &Path,
) -> Result<BTreeSet<TestId>> {
    let runtime = super::request::replay_runtime_args(caller)?;
    list_with(
        lane,
        root,
        lane.command_from_archive(NextestAction::List, archive, &inventory_args(&runtime)?)?,
    )
}

fn list_with(lane: &ResolvedLane, root: &Path, command: Command) -> Result<BTreeSet<TestId>> {
    let json = list_json(lane, root, command)?;
    selected_inventory(decode_inventory(&json)?)
}

/// Reads one compiled test binary so the lane runs it from the page cache
/// instead of faulting it in inside a test's own budget.
///
/// # Errors
/// Returns an error if the inventory cannot be listed or names no readable
/// binary for `binary`.
pub(super) fn warm_binary(lane: &ResolvedLane, root: &Path, binary: &str) -> Result<()> {
    let mut list = lane.command(NextestAction::List, &[])?;
    list.args(["--list-type", "binaries-only", "--message-format", "json"]);
    let json = list_json(lane, root, list)?;
    let start = Instant::now();
    let bytes = read_binary(&json, binary)?;
    tracing::info!(
        binary,
        bytes,
        elapsed = ?start.elapsed(),
        "read the test binary before the run"
    );
    Ok(())
}

fn read_binary(json: &str, binary: &str) -> Result<u64> {
    let inventory: serde_json::Value = serde_json::from_str(json)?;
    let path = inventory["rust-binaries"][binary]["binary-path"]
        .as_str()
        .with_context(|| format!("nextest inventory has no path for `{binary}`"))?;
    let mut file = fs::File::open(path).with_context(|| format!("open test binary {path}"))?;
    io::copy(&mut file, &mut io::sink()).with_context(|| format!("read test binary {path}"))
}

fn list_json(lane: &ResolvedLane, root: &Path, mut command: Command) -> Result<String> {
    let output = command
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("list selection for test lane `{}`", lane.lane))?;
    if !output.status.success() {
        return Err(ChildFailure::inherited(
            format!("test lane `{}` inventory", lane.lane),
            output.status.code(),
        ));
    }
    String::from_utf8(output.stdout).context("nextest inventory is not UTF-8")
}

fn read_expected(path: &Path) -> Result<BTreeSet<TestId>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read --expected-tests identities at {}", path.display()))?;
    let mut expected = BTreeSet::new();
    for (index, row) in text.lines().enumerate() {
        let line = index.saturating_add(1);
        let Some((binary, name)) = row.split_once('\t') else {
            bail!("--expected-tests line {line} needs binary ID, tab, full test name");
        };
        for value in [binary, name] {
            if value.is_empty()
                || value.trim() != value
                || !value.is_ascii()
                || value.chars().any(char::is_control)
            {
                bail!("--expected-tests line {line} contains an empty or malformed identity");
            }
        }
        if !expected.insert((binary.to_owned(), name.to_owned())) {
            bail!("--expected-tests line {line} duplicates `{binary}\t{name}`");
        }
        validate_inventory_case_count(expected.len())?;
    }
    if expected.is_empty() {
        bail!("--expected-tests contains no identities");
    }
    Ok(expected)
}

/// Filter caller arguments to those valid for `cargo nextest list`.
/// # Errors
/// Returns an error if caller arguments include unsupported flags or missing option values.
pub fn inventory_args(caller: &[String]) -> Result<Vec<String>> {
    const FLAGS: &[&str] = &[
        "--no-run",
        "--fail-fast",
        "--ff",
        "--no-fail-fast",
        "--nff",
        "--no-capture",
        "--no-output-indent",
        "--hide-progress-bar",
        "--no-input-handler",
    ];
    const VALUES: &[&str] = &[
        "-j",
        "--test-threads",
        "--jobs",
        "--retries",
        "--flaky-result",
        "--max-fail",
        "--debugger",
        "--tracer",
        "--no-tests",
        "--stress-count",
        "--stress-duration",
        "--failure-output",
        "--success-output",
        "--status-level",
        "--final-status-level",
        "--show-progress",
        "--max-progress-running",
        "--message-format",
        "--message-format-version",
    ];
    const SHARED_VALUES: &[&str] = &[
        "-p",
        "--package",
        "--exclude",
        "--bin",
        "--example",
        "--test",
        "--bench",
        "-F",
        "--features",
        "--build-jobs",
        "--cargo-profile",
        "--target",
        "--target-dir",
        "--manifest-path",
        "--cargo-message-format",
        "--config",
        "-Z",
        "--partition",
        "--platform-filter",
        "-E",
        "--filterset",
        "--filter-expr",
        "-P",
        "--profile",
        "--config-file",
        "--user-config-file",
        "--tool-config-file",
        "--archive-file",
        "--archive-format",
        "--extract-to",
        "--cargo-metadata",
        "--workspace-remap",
        "--binaries-metadata",
        "--target-dir-remap",
        "--build-dir-remap",
        "--color",
    ];
    let mut args = vec!["--message-format=json".to_owned()];
    let mut caller = caller.iter();
    while let Some(arg) = caller.next() {
        if arg == "--" {
            args.push(arg.clone());
            while let Some(arg) = caller.next() {
                if matches!(arg.as_str(), "--ignored" | "--include-ignored") {
                    bail!("--expected-tests supports only the default non-ignored test selection");
                }
                args.push(arg.clone());
                if arg == "--skip" {
                    args.push(caller.next().context("`--skip` needs a value")?.clone());
                }
            }
            break;
        }
        if matches!(arg.as_str(), "--ignored" | "--include-ignored") {
            bail!("--expected-tests supports only the default non-ignored test selection");
        }
        if arg == "--rerun" || arg.starts_with("--rerun=") || arg.starts_with("-R") {
            bail!(
                "--expected-tests cannot be combined with --rerun: List cannot enumerate that selection"
            );
        }
        if arg == "--run-ignored" {
            let mode = caller
                .next()
                .context("--expected-tests needs a --run-ignored mode")?;
            if mode != "default" {
                bail!("--expected-tests supports only the default non-ignored test selection");
            }
            args.extend([arg.clone(), mode.clone()]);
            continue;
        }
        if let Some(mode) = arg.strip_prefix("--run-ignored=")
            && mode != "default"
        {
            bail!("--expected-tests supports only the default non-ignored test selection");
        }
        let (flag, attached) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        if SHARED_VALUES.contains(&flag) {
            args.push(arg.clone());
            if !attached {
                args.push(
                    caller
                        .next()
                        .with_context(|| format!("`{arg}` needs a value"))?
                        .clone(),
                );
            }
        } else if VALUES.contains(&flag) {
            if !attached {
                caller
                    .next()
                    .with_context(|| format!("`{arg}` needs a value"))?;
            }
        } else if !FLAGS.contains(&flag)
            && !arg.strip_prefix("-j").is_some_and(|value| {
                value == "num-cpus"
                    || (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            })
        {
            args.push(arg.clone());
        }
    }
    Ok(args)
}

pub type TestId = (String, String);

#[derive(Debug, Deserialize)]
struct Inventory {
    #[serde(rename = "rust-suites")]
    rust_suites: BTreeMap<String, InventorySuite>,
}

#[derive(Debug, Deserialize)]
struct InventorySuite {
    testcases: BTreeMap<String, InventoryCase>,
    #[serde(rename = "binary-id")]
    binary_id: String,
    status: String,
}

#[derive(Debug, Deserialize)]
struct InventoryCase {
    #[serde(rename = "filter-match")]
    filter_match: InventoryMatch,
    ignored: bool,
}

#[derive(Debug, Deserialize)]
struct InventoryMatch {
    status: String,
}

/// A target nextest did not list is inventoried with a skip status and no
/// cases. This holds whether `default-filter` or the lane filter excluded it;
/// the suite is dropped whole, not case by case.
/// # Errors
/// Returns an error if the JSON payload is invalid or names zero suites or runnable tests.
pub fn parse_inventory(json: &str) -> Result<BTreeSet<TestId>> {
    let inventory = decode_inventory(json).context("parse stress inventory JSON")?;
    if inventory.rust_suites.is_empty() {
        bail!("stress inventory contains no Rust test suites");
    }
    let tests = selected_inventory(inventory)?;
    if tests.is_empty() {
        bail!("stress inventory contains no runnable selected tests");
    }
    Ok(tests)
}

fn decode_inventory(json: &str) -> Result<Inventory> {
    serde_json::from_str(json).context("parse nextest inventory JSON")
}

pub(super) fn complete_inventory(json: &str) -> Result<BTreeMap<String, BTreeMap<String, bool>>> {
    let inventory = decode_inventory(json)?;
    let mut binaries = BTreeMap::new();
    let mut count = 0usize;
    for (binary, suite) in inventory.rust_suites {
        if binary.trim().is_empty() || binary != suite.binary_id {
            bail!("census inventory contains an empty or mismatched binary identity");
        }
        if suite.status != "listed" {
            bail!("census binary `{binary}` was not fully listed; use --ignore-default-filter");
        }
        let mut tests = BTreeMap::new();
        for (name, case) in suite.testcases {
            count = count.saturating_add(1);
            validate_inventory_case_count(count)?;
            if name.trim().is_empty() {
                bail!("census binary `{binary}` contains an empty test identity");
            }
            if case.filter_match.status != "matches" {
                bail!(
                    "census test `{binary}\t{name}` was filtered; list every test, including ignored tests"
                );
            }
            tests.insert(name, case.ignored);
        }
        binaries.insert(binary, tests);
    }
    Ok(binaries)
}

fn selected_inventory(inventory: Inventory) -> Result<BTreeSet<TestId>> {
    let mut tests = BTreeSet::new();
    let mut inventory_cases = 0usize;
    for (suite, inventory) in inventory.rust_suites {
        if suite.trim().is_empty() || inventory.binary_id.trim().is_empty() {
            bail!("stress inventory contains an empty suite identity");
        }
        if suite != inventory.binary_id {
            bail!("stress inventory suite key does not match its binary-id");
        }
        match inventory.status.as_str() {
            "listed" => {}
            "skipped-default-filter" | "skipped" => continue,
            status => bail!("stress inventory suite `{suite}` has unsupported status `{status}`"),
        }
        for (name, case) in inventory.testcases {
            inventory_cases = inventory_cases.saturating_add(1);
            validate_inventory_case_count(inventory_cases)?;
            if name.trim().is_empty() {
                bail!("stress inventory contains an empty test name");
            }
            match case.filter_match.status.as_str() {
                "matches" if !case.ignored => {
                    tests.insert((suite.clone(), name));
                }
                "matches" | "mismatch" => {}
                status => bail!("stress inventory contains unknown filter status `{status}`"),
            }
        }
    }
    Ok(tests)
}

/// Enforce the inventory case ceiling.
/// # Errors
/// Returns an error if `count` exceeds `MAX_INVENTORY_CASES`.
pub fn validate_inventory_case_count(count: usize) -> Result<()> {
    if count > MAX_INVENTORY_CASES {
        bail!(
            "stress inventory exceeds the deterministic limit of {MAX_INVENTORY_CASES} testcases"
        );
    }
    Ok(())
}
