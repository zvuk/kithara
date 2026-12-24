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

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn entry<'a>(manifest: &'a str, key: &str) -> &'a str {
    manifest
        .lines()
        .find(|line| line.trim_start().starts_with(key))
        .unwrap_or_else(|| panic!("manifest declares {key}"))
}

#[test]
fn parking_lot_core_0_9_carries_nightly() {
    let root = fs::read_to_string(workspace_root().join("Cargo.toml")).expect("workspace manifest");
    let declared = entry(&root, "parking_lot_core_0_9");
    assert!(
        declared.contains("package = \"parking_lot_core\""),
        "{declared}"
    );
    assert!(declared.contains("version = \"0.9\""), "{declared}");
    assert!(declared.contains("\"nightly\""), "{declared}");
}

#[test]
fn kithara_platform_depends_on_parking_lot_core_0_9() {
    let manifest = fs::read_to_string(workspace_root().join("crates/kithara-platform/Cargo.toml"))
        .expect("platform manifest");
    let declared = entry(&manifest, "parking_lot_core_0_9");
    assert!(declared.contains("workspace = true"), "{declared}");
}

#[test]
fn the_wasm_thread_module_links_parking_lot_core_0_9() {
    let module =
        fs::read_to_string(workspace_root().join("crates/kithara-platform/src/wasm/thread.rs"))
            .expect("wasm thread module");
    assert!(module.contains("use parking_lot_core_0_9 as _;"));
}
