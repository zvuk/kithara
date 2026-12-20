use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs,
};

use anyhow::{Context, Result, ensure};
use kithara_devtools_test::{TestId, parse_inventory};
use serde_json::Value;

use crate::consts::CLOCK_TEST_MARKER;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClockDeclaration {
    pub(crate) identity: String,
    pub(crate) instrumented: bool,
}

fn binary_identities(bytes: &[u8]) -> BTreeSet<String> {
    let marker = CLOCK_TEST_MARKER.as_bytes();
    let offsets: Vec<_> = bytes
        .windows(marker.len())
        .enumerate()
        .filter_map(|(offset, window)| (window == marker).then_some(offset))
        .collect();
    offsets
        .windows(2)
        .filter_map(|pair| bytes.get(pair[0] + marker.len()..pair[1]))
        .filter_map(|identity| std::str::from_utf8(identity).ok())
        .map(str::to_owned)
        .collect()
}

fn crate_namespace(suite: &Value) -> Result<String> {
    let name = suite["binary-name"]
        .as_str()
        .context("clock inventory binary name")?;
    ensure!(!name.is_empty(), "empty clock inventory binary name");
    Ok(name.replace('-', "_"))
}

/// Bind every selected case to its compiled clock declaration before execution.
pub(crate) fn annotate(json: &str) -> Result<String> {
    let selected = parse_inventory(json)?;
    let mut inventory: Value = serde_json::from_str(json).context("parse clock inventory")?;
    let mut binaries = BTreeMap::new();
    for (suite, _) in &selected {
        if let Entry::Vacant(entry) = binaries.entry(suite.clone()) {
            let path = inventory["rust-suites"][suite]["binary-path"]
                .as_str()
                .context("clock inventory binary path")?;
            let bytes =
                fs::read(path).with_context(|| format!("read clock metadata from {path}"))?;
            let prefix = format!("{}::", crate_namespace(&inventory["rust-suites"][suite])?);
            entry.insert(
                binary_identities(&bytes)
                    .into_iter()
                    .filter_map(|identity| identity.strip_prefix(&prefix).map(str::to_owned))
                    .collect::<BTreeSet<_>>(),
            );
        }
    }
    for (suite, name) in selected {
        inventory["rust-suites"][&suite]["testcases"][&name]["kithara-clock-instrumented"] =
            Value::Bool(binaries[&suite].contains(&name));
    }
    inventory["kithara-clock-metadata-version"] = Value::from(1);
    serde_json::to_string(&inventory).context("serialize clock inventory")
}

/// Read declarations from the verified inventory, never from test output.
pub(crate) fn declared(json: &str) -> Result<BTreeMap<TestId, ClockDeclaration>> {
    let selected = parse_inventory(json)?;
    let inventory: Value = serde_json::from_str(json).context("parse clock inventory")?;
    ensure!(
        inventory["kithara-clock-metadata-version"] == 1,
        "missing clock inventory metadata"
    );
    let mut declared = BTreeMap::new();
    for (suite, name) in selected {
        let instrumented =
            inventory["rust-suites"][&suite]["testcases"][&name]["kithara-clock-instrumented"]
                .as_bool()
                .with_context(|| format!("missing clock declaration for {suite} {name}"))?;
        let namespace = crate_namespace(&inventory["rust-suites"][&suite])?;
        let identity = format!("{namespace}::{name}");
        declared.insert(
            (suite, name),
            ClockDeclaration {
                identity,
                instrumented,
            },
        );
    }
    Ok(declared)
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;

    use super::*;

    macro_rules! declared_clock_test {
        ($name:ident) => {
            #[test]
            fn $name() {
                black_box(concat!(
                    "\0KITHARA_CLOCK_TEST\0",
                    module_path!(),
                    "::",
                    stringify!($name),
                    "\0KITHARA_CLOCK_TEST\0",
                ));
            }
        };
    }

    declared_clock_test!(platform_all_declared_sync);
    declared_clock_test!(platform_all_declared_async);
    declared_clock_test!(platform_all_declared_case_first);
    declared_clock_test!(platform_all_declared_case_second);

    #[test]
    fn compiled_metadata_distinguishes_macro_and_plain_tests() {
        assert_eq!(CLOCK_TEST_MARKER, kithara_test_args::CLOCK_TEST_MARKER);
        let binary = std::env::current_exe().expect("test binary");
        let mut cases = serde_json::Map::new();
        let sync = "clock_inventory::tests::platform_all_declared_sync";
        let asynchronous = "clock_inventory::tests::platform_all_declared_async";
        let plain = "clock_inventory::tests::compiled_metadata_distinguishes_macro_and_plain_tests";
        let first = "clock_inventory::tests::platform_all_declared_case_first";
        let second = "clock_inventory::tests::platform_all_declared_case_second";
        for name in [sync, asynchronous, first, second, plain] {
            cases.insert(
                name.to_owned(),
                serde_json::json!({
                    "ignored": false, "filter-match": {"status": "matches"}
                }),
            );
        }
        let inventory = serde_json::json!({"rust-suites": {"perf::tests": {
            "binary-id": "perf::tests", "binary-path": binary,
            "binary-name": "kithara-devtools-perf",
            "status": "listed", "testcases": cases
        }}});
        assert!(declared(&inventory.to_string()).is_err());
        let annotated = annotate(&inventory.to_string()).expect("independent binary declarations");
        let clocks = declared(&annotated).expect("clock inventory");
        assert_eq!(
            clocks,
            [sync, asynchronous, first, second, plain]
                .into_iter()
                .map(|name| (
                    ("perf::tests".to_owned(), name.to_owned()),
                    ClockDeclaration {
                        identity: format!("kithara_devtools_perf::{name}"),
                        instrumented: name != plain
                    },
                ))
                .collect()
        );
    }
}
