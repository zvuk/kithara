use std::{fs, path::PathBuf, process::Command};

use serde_json::Value;
use tempfile::tempdir;

fn rejects(path: &str, source: &str) -> bool {
    let temp = tempdir().expect("create rule fixture");
    let input = temp.path().join(path);
    fs::create_dir_all(input.parent().expect("fixture parent")).expect("create source directory");
    fs::write(input, source).expect("write source fixture");
    let package = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"),
    );
    let rule = package.join("../../.config/ast-grep/arch.thread-spawn-owner.yml");
    let output = Command::new("ast-grep")
        .current_dir(temp.path())
        .args(["scan", "--rule"])
        .arg(rule)
        .args(["--json=compact", path])
        .output()
        .expect("run native rule");
    let findings: Vec<Value> =
        serde_json::from_slice(&output.stdout).expect("native rule JSON diagnostics");
    assert!(
        findings
            .iter()
            .all(|finding| finding["ruleId"] == "arch.thread-spawn-owner"),
        "unexpected diagnostics: {findings:?}"
    );
    assert_eq!(
        output.status.success(),
        findings.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    !findings.is_empty()
}

#[test]
fn native_creation_apis_and_import_aliases_require_an_owner() {
    for source in [
        "fn run() { std::thread::spawn(|| {}); }",
        "fn run() { thread::spawn(|| {}); }",
        "fn run() { kithara_platform::thread::spawn_named(\"work\", || {}); }",
        "fn run() { spawn_pool_thread(\"work\", || {}); }",
        "fn run() { std::thread::Builder::new(); }",
        "fn run() { tokio::runtime::Builder::new_current_thread(); }",
        "use tokio::runtime::Builder as Local; fn run() { Local::new_current_thread(); }",
        "fn run() { rayon::ThreadPoolBuilder::new(); }",
        "use rayon::{ThreadPoolBuilder as Local}; fn run() { Local::new(); }",
        "use std::{thread::{spawn as start}}; fn run() { start(|| {}); }",
    ] {
        assert!(rejects("crates/example/src/lib.rs", source), "{source}");
    }
}

#[test]
fn test_and_wasm_exclusions_stop_at_their_actual_boundaries() {
    for (source, rejected) in [
        ("fn run() { tokio::task::spawn(async {}); }", false),
        ("fn run() { thread::available_parallelism(); }", false),
        (
            "#[cfg(test)] mod tests { fn run() { std::thread::spawn(|| {}); } }",
            false,
        ),
        ("#[cfg(test)] use std::thread::spawn;", false),
        (
            "struct Example; #[cfg(test)] impl Example { fn run() { std::thread::spawn(|| {}); } }",
            false,
        ),
        (
            "#[cfg(test)] use std::thread::spawn; fn run() { std::thread::spawn(|| {}); }",
            true,
        ),
        (
            "#[cfg(test)] mod tests {} fn run() { std::thread::spawn(|| {}); }",
            true,
        ),
        (
            "#[cfg(test)] #[cfg(unix)] mod tests { fn run() { std::thread::spawn(|| {}); } }",
            false,
        ),
        (
            "#[cfg(all(test, unix))] mod tests { fn run() { std::thread::spawn(|| {}); } }",
            false,
        ),
        (
            "#[cfg(all(unix, test))] mod tests { fn run() { std::thread::spawn(|| {}); } }",
            false,
        ),
        (
            "#[cfg(not(test))] mod run { fn work() { std::thread::spawn(|| {}); } }",
            true,
        ),
        (
            "#[cfg(all(feature=\"test\", unix))] mod run { fn work() { std::thread::spawn(|| {}); } }",
            true,
        ),
        (
            "#[cfg(any(test, unix))] mod run { fn work() { std::thread::spawn(|| {}); } }",
            true,
        ),
        (
            "#[cfg(target_arch=\"wasm32\")] fn run() { std::thread::spawn(|| {}); }",
            false,
        ),
        (
            "#[cfg(not(target_arch=\"wasm32\"))] fn run() { std::thread::spawn(|| {}); }",
            true,
        ),
        (
            "#[cfg(all(feature=\"web\", target_arch=\"wasm32\"))] fn run() { std::thread::spawn(|| {}); }",
            false,
        ),
        (
            "#[cfg(target_arch=\"wasm32\")] use kithara_platform::thread::spawn;",
            false,
        ),
        ("#[test] fn run() { std::thread::spawn(|| {}); }", false),
    ] {
        assert_eq!(
            rejects("crates/example/src/lib.rs", source),
            rejected,
            "{source}"
        );
    }
}

#[test]
fn mechanism_owners_and_initial_legacy_sites_have_exact_file_scope() {
    let source = "fn run() { std::thread::spawn(|| {}); }";
    for (path, rejected) in [
        ("crates/kithara-platform/src/system/thread.rs", false),
        ("crates/kithara-worker/src/compute/native.rs", false),
        ("crates/kithara-host/src/host/offline.rs", true),
        ("crates/kithara-decode/src/symphonia/packets.rs", false),
        ("crates/kithara-audio/src/pipeline/source/change.rs", false),
        (
            "crates/kithara-audio/src/pipeline/source/unadmitted.rs",
            true,
        ),
        ("crates/kithara-ffi/src/native/bridge/event.rs", false),
        ("crates/kithara-ffi/src/native/bridge/unadmitted.rs", true),
        ("crates/kithara-app/src/gui/rig.rs", false),
        ("crates/example/src/tests/helper.rs", false),
        ("crates/example/src/gui/zvuk_tests/native.rs", false),
        ("crates/example/src/gui/zvuk_tests.rs", false),
        ("crates/example/src/gui/zvuk_testsuite/native.rs", true),
    ] {
        assert_eq!(rejects(path, source), rejected, "{path}");
    }
}
