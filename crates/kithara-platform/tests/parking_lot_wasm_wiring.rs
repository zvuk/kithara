#![cfg(not(target_arch = "wasm32"))]

//! Contract for the wasm parker wiring.
//!
//! `parking_lot_core` selects its wasm parker by feature. With `nightly` and
//! `target_feature = "atomics"` it uses `wasm_atomic.rs`; otherwise it uses
//! `wasm.rs`, whose every method panics, so the first contended shard aborts
//! the worker. Cargo does not unify features across `parking_lot_core` 0.9 and
//! 0.10 because they resolve to distinct packages, so each version needs its
//! own dependency entry. Exercising `wasm_atomic` itself needs a browser lane;
//! this test pins the wiring that selects it.

use std::{fs, path::PathBuf};

use kithara_test_utils::kithara;
use toml::Value;

const WASM_DEPENDENCIES: &str = "cfg(target_arch = \"wasm32\")";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn manifest(relative: &str) -> Value {
    let raw = fs::read_to_string(workspace_root().join(relative)).expect("manifest");
    toml::from_str(&raw).expect("parsed manifest")
}

fn table<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
    let mut current = value;
    for key in path {
        current = &current[key];
    }
    current
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item.as_str().expect("string"))
        .collect()
}

#[kithara::test(native)]
fn the_workspace_declares_nightly_on_parking_lot_core_0_9() {
    let root = manifest("Cargo.toml");
    let entry = table(
        &root,
        &["workspace", "dependencies", "parking_lot_core_0_9"],
    );
    assert_eq!(entry["package"].as_str(), Some("parking_lot_core"));
    assert_eq!(entry["version"].as_str(), Some("0.9"));
    assert_eq!(strings(&entry["features"]), ["nightly"]);
}

#[kithara::test(native)]
fn kithara_platform_enables_nightly_on_both_versions_for_wasm() {
    let platform = manifest("crates/kithara-platform/Cargo.toml");
    let wasm = table(&platform, &["target", WASM_DEPENDENCIES, "dependencies"]);
    assert_eq!(strings(&wasm["parking_lot_core"]["features"]), ["nightly"]);
    assert_eq!(
        wasm["parking_lot_core_0_9"]["workspace"].as_bool(),
        Some(true)
    );
}

#[kithara::test(native)]
fn the_wasm_thread_module_imports_parking_lot_core_0_9() {
    let module =
        fs::read_to_string(workspace_root().join("crates/kithara-platform/src/wasm/thread.rs"))
            .expect("wasm thread module");
    assert!(
        module
            .lines()
            .any(|line| line.trim() == "use parking_lot_core_0_9 as _;"),
        "the wasm module must import parking_lot_core 0.9"
    );
}
