//! The thread-spawn owner gate runs through the repo ast-grep wrapper.

use std::{fs, path::PathBuf};

use kithara_devtools::{CoreCommand, Ctx, ast_grep::AstGrepArgs, run, verdict::NotClean};
use tempfile::{TempDir, tempdir};

fn package_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
}

/// One workspace holding every case source, scanned through the repo wrapper.
fn workspace(cases: &[(String, &str)]) -> (TempDir, Ctx) {
    let root = tempdir().expect("rule workspace");
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='thread-spawn-fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='src/lib.rs'\n",
    )
    .expect("manifest");
    fs::create_dir(root.path().join("src")).expect("library directory");
    fs::write(root.path().join("src/lib.rs"), "").expect("library");
    fs::create_dir(root.path().join(".config")).expect("config directory");
    fs::write(
        root.path().join(".config/xtask.toml"),
        "[project]\nname='thread-spawn'\n",
    )
    .expect("policy");
    fs::create_dir(root.path().join("fixture-rules")).expect("caller rule directory");
    fs::copy(
        package_root().join("../../.config/ast-grep/arch.thread-spawn-owner.yml"),
        root.path()
            .join("fixture-rules/arch.thread-spawn-owner.yml"),
    )
    .expect("canonical rule");
    fs::write(
        root.path().join("sgconfig.yml"),
        "ruleDirs: [fixture-rules]\n",
    )
    .expect("caller scan configuration");
    for (path, source) in cases {
        let input = root.path().join(path);
        fs::create_dir_all(input.parent().expect("fixture parent")).expect("source directory");
        fs::write(input, source).expect("write source fixture");
    }
    let ctx = Ctx::load_from_manifest(&root.path().join("Cargo.toml")).expect("context");
    (root, ctx)
}

/// Whether the wrapper reports the gate for `path`; a tool failure is not a finding.
fn rejects(ctx: &Ctx, path: &str) -> bool {
    match run(
        &CoreCommand::AstGrep(AstGrepArgs {
            paths: vec![path.to_owned()],
            allow_dirty: false,
            fix: false,
            raw: true,
            strict: false,
        }),
        ctx,
    ) {
        Ok(()) => false,
        Err(error) => {
            assert!(
                error.downcast_ref::<NotClean>().is_some(),
                "unexpected ast-grep failure for {path}: {error:?}"
            );
            true
        }
    }
}

fn source_cases<'a>(sources: impl Iterator<Item = &'a str>) -> Vec<(String, &'a str)> {
    sources
        .enumerate()
        .map(|(index, source)| (format!("crates/example/src/case_{index}.rs"), source))
        .collect()
}

#[test]
fn native_creation_apis_and_import_aliases_require_an_owner() {
    let cases = source_cases(
        [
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
            "use std::thread as t; fn run() { t::spawn(|| {}); }",
            "use std::thread::{self as t}; fn run() { t::spawn(|| {}); }",
            "use kithara_platform::thread as t; fn run() { t::spawn_pool_thread(\"work\", || {}); }",
            "use kithara::platform; fn run() { platform::thread::spawn(|| {}); }",
            "use kithara_platform as kp; fn run() { kp::thread::spawn_named(\"work\", || {}); }",
            "use tokio::runtime as rt; fn run() { rt::Builder::new_multi_thread(); }",
            "fn run() { std::thread::scope(|scope| { scope.spawn(|| {}); }); }",
            "fn run() { thread::scope(|scope| { scope.spawn(|| {}); }); }",
            "use std::thread::scope; fn run() { scope(|scope| { scope.spawn(|| {}); }); }",
            "fn run() { rayon::spawn(|| {}); }",
            "fn run() { rayon::spawn_fifo(|| {}); }",
            "use rayon::spawn as start; fn run() { start(|| {}); }",
        ]
        .into_iter(),
    );
    let (_root, ctx) = workspace(&cases);
    for (path, source) in &cases {
        assert!(rejects(&ctx, path), "{source}");
    }
}

#[test]
fn unrelated_calls_and_imports_stay_unflagged() {
    let cases = source_cases(
        [
            "fn run() { tokio::task::spawn(async {}); }",
            "fn run() { thread::available_parallelism(); }",
            "fn run() { std::thread::sleep(core::time::Duration::from_secs(1)); }",
            "fn run() { scope.spawn(|| {}); }",
            "fn run() { pool.spawn(|| {}); }",
            "fn run() { builder.spawn(|| {}); }",
            "fn run() { rayon::join(|| 1, || 2); }",
            "use std::thread::JoinHandle;",
            "use std::time as t; fn run() { t::Instant::now(); }",
            "use tokio::runtime::Handle; fn run() { Handle::current(); }",
        ]
        .into_iter(),
    );
    let (_root, ctx) = workspace(&cases);
    for (path, source) in &cases {
        assert!(!rejects(&ctx, path), "{source}");
    }
}

#[test]
fn test_and_wasm_exclusions_stop_at_their_actual_boundaries() {
    let boundaries = [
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
    ];
    let cases = source_cases(boundaries.iter().map(|(source, _)| *source));
    let (_root, ctx) = workspace(&cases);
    for ((path, source), (_, rejected)) in cases.iter().zip(&boundaries) {
        assert_eq!(rejects(&ctx, path), *rejected, "{source}");
    }
}

#[test]
fn mechanism_owners_and_initial_legacy_sites_have_exact_file_scope() {
    let source = "fn run() { std::thread::spawn(|| {}); }";
    let admissions = [
        ("crates/kithara-platform/src/system/thread.rs", false),
        ("crates/kithara-worker/src/threads.rs", false),
        ("crates/kithara-worker/src/compute/native.rs", false),
        (
            "crates/kithara-host/src/session/native_engine/start.rs",
            false,
        ),
        (
            "crates/kithara-host/src/session/native_engine/paced.rs",
            false,
        ),
        ("crates/kithara-app/src/bin/kithara/desktop.rs", false),
        ("crates/kithara-analyze/src/main.rs", false),
        ("crates/kithara-ffi/src/native/runtime.rs", false),
        ("crates/kithara-decode/src/symphonia/packets.rs", false),
        ("crates/kithara-audio/src/pipeline/source/native.rs", false),
        ("crates/kithara-app/src/engine/thread.rs", false),
        ("crates/kithara-broadcast/src/server.rs", false),
        (
            "crates/kithara-assets/src/index/persistence/worker.rs",
            false,
        ),
        ("crates/kithara-ffi/src/native/bridge/event.rs", false),
        ("crates/kithara-app/src/gui/rig.rs", false),
        ("crates/kithara-host/src/host/offline.rs", true),
        (
            "crates/kithara-audio/src/pipeline/source/unadmitted.rs",
            true,
        ),
        ("crates/kithara-ffi/src/native/bridge/unadmitted.rs", true),
        ("crates/example/src/tests/helper.rs", false),
        ("crates/example/src/gui/zvuk_tests/native.rs", false),
        ("crates/example/src/gui/zvuk_tests.rs", false),
        ("crates/example/src/gui/zvuk_testsuite/native.rs", true),
        ("crates/example/benches/throughput.rs", false),
        ("crates/example/src/benches/throughput.rs", true),
    ];
    let cases: Vec<(String, &str)> = admissions
        .iter()
        .map(|(path, _)| ((*path).to_owned(), source))
        .collect();
    let (_root, ctx) = workspace(&cases);
    for ((path, _), (_, rejected)) in cases.iter().zip(&admissions) {
        assert_eq!(rejects(&ctx, path), *rejected, "{path}");
    }
}
