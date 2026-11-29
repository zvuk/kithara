//! Manifest-level pool owner checks for `#[derive(Pool)]`.

use std::{
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
};

use kithara_test_utils::{TestTempDir, kithara};
use serde::Deserialize;

const PROBE_SOURCE: &str = "\
struct PoolSlot<K>(core::marker::PhantomData<K>);

#[derive(kithara_derive::Pool)]
pub struct ProbePools {
    bytes: PoolSlot<u8>,
}
";

#[derive(Deserialize)]
struct UnitFingerprint {
    deps: Vec<(u64, String, bool, u64)>,
}

#[derive(Deserialize)]
struct RustcDiagnostic {
    #[serde(default)]
    rendered: Option<String>,
}

fn manifest(name: &str, dependencies: &str) -> String {
    // `[workspace]` keeps `cargo locate-project` from climbing into this repo.
    format!(
        "[package]\nname = {name:?}\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [workspace]\n\n\
         {dependencies}"
    )
}

fn host_profile_dir(profile_dir: &Path) -> PathBuf {
    let parent = profile_dir.parent().expect("target directory");
    if parent.join(".rustc_info.json").is_file() {
        return profile_dir.to_path_buf();
    }
    let target_root = parent.parent().expect("target root for explicit --target");
    let profile_name = profile_dir.file_name().expect("profile directory name");
    target_root.join(profile_name)
}

/// Exact proc-macro library built by Cargo for this integration test binary.
fn derive_proc_macro_library() -> PathBuf {
    let exe = env::current_exe().expect("test executable path");
    let deps_dir = exe.parent().expect("dependencies directory");
    let profile_dir = deps_dir.parent().expect("profile directory");
    let stem = exe
        .file_stem()
        .and_then(|value| value.to_str())
        .expect("UTF-8 test executable stem");
    let test_hash = stem
        .strip_prefix("pool-")
        .expect("pool integration test executable hash");

    let unit_path = profile_dir
        .join(".fingerprint")
        .join(format!("kithara-derive-{test_hash}"))
        .join("test-integration-test-pool.json");
    let unit_raw = fs::read_to_string(&unit_path).expect("read pool test unit fingerprint");
    let unit: UnitFingerprint =
        serde_json::from_str(&unit_raw).expect("parse pool test unit fingerprint");
    let (_, _, _, dep_fp) = unit
        .deps
        .into_iter()
        .find(|(_, extern_name, ..)| extern_name == "kithara_derive")
        .expect("kithara_derive dependency fingerprint in pool test");
    let mut target_fp = String::with_capacity(16);
    for byte in dep_fp.to_le_bytes() {
        let _ = write!(target_fp, "{byte:02x}");
    }

    let host_profile = host_profile_dir(profile_dir);
    let entries =
        fs::read_dir(host_profile.join(".fingerprint")).expect("read Cargo fingerprint directory");
    let mut matches: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.expect("read Cargo fingerprint entry");
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(lib_hash) = name.strip_prefix("kithara-derive-") else {
            continue;
        };
        let lib_fp_path = entry.path().join("lib-kithara_derive");
        if !lib_fp_path.is_file() {
            continue;
        }
        let lib_fp = fs::read_to_string(&lib_fp_path).expect("read lib-kithara_derive fingerprint");
        if lib_fp.trim() == target_fp {
            matches.push(lib_hash.to_owned());
        }
    }
    assert_eq!(
        matches.len(),
        1,
        "expected unique kithara-derive library for fingerprint {target_fp}, found {matches:?}"
    );
    let lib_hash = &matches[0];
    let library = host_profile.join("deps").join(format!(
        "{}kithara_derive-{lib_hash}{}",
        env::consts::DLL_PREFIX,
        env::consts::DLL_SUFFIX
    ));
    assert!(
        library.is_file(),
        "built kithara-derive proc-macro library missing at {}",
        library.display()
    );
    library
}

fn rustc_executable() -> PathBuf {
    if let Some(rustc) = env::var_os("RUSTC").filter(|value| !value.is_empty()) {
        return PathBuf::from(rustc);
    }
    let cargo = Path::new(env!("CARGO"));
    let rustc_name = format!("rustc{}", env::consts::EXE_SUFFIX);
    if let Some(dir) = cargo.parent() {
        let sibling = dir.join(&rustc_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(rustc_name)
}

fn check_probe(
    rustc: &Path,
    dylib: &Path,
    source: &Path,
    name: &str,
    dir: &Path,
    out: &Path,
) -> Output {
    let crate_name = name.replace('-', "_");
    let mut extern_arg = String::from("kithara_derive=");
    extern_arg.push_str(
        dylib
            .to_str()
            .expect("UTF-8 proc-macro library path for rustc --extern"),
    );
    Command::new(rustc)
        .args([
            "--crate-name",
            &crate_name,
            "--crate-type",
            "lib",
            "--edition",
            "2024",
            "--emit=metadata",
            "--error-format=json",
            "--out-dir",
        ])
        .arg(out)
        .arg("--extern")
        .arg(&extern_arg)
        .arg(source)
        .env("CARGO_MANIFEST_DIR", dir)
        .env("CARGO", env!("CARGO"))
        // Prevent `proc-macro-crate` from treating a library manifest as an integration test.
        .env_remove("CARGO_TARGET_TMPDIR")
        .output()
        .expect("invoke rustc for pool owner probe")
}

fn assert_compile_failures(probes: &[(&str, &str, &str)]) {
    let rustc = rustc_executable();
    let dylib = derive_proc_macro_library();
    let temp = TestTempDir::new();
    let source = temp.path().join("lib.rs");
    fs::write(&source, PROBE_SOURCE).expect("write probe source");

    let mut prepared: Vec<(&str, &str, PathBuf, PathBuf)> = Vec::with_capacity(probes.len());
    for (name, dependencies, expected) in probes {
        let dir = temp.path().join(name);
        let out = temp.path().join("out").join(name);
        fs::create_dir_all(&dir).expect("create probe manifest directory");
        fs::create_dir_all(&out).expect("create probe output directory");
        fs::write(dir.join("Cargo.toml"), manifest(name, dependencies))
            .expect("write probe manifest");
        prepared.push((name, expected, dir, out));
    }

    let results: Vec<(&str, &str, Output)> = thread::scope(|scope| {
        let handles: Vec<_> = prepared
            .iter()
            .map(|(name, expected, dir, out)| {
                let rustc = &rustc;
                let dylib = &dylib;
                let source = &source;
                scope.spawn(move || {
                    let output = check_probe(rustc, dylib, source, name, dir, out);
                    (*name, *expected, output)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("probe compiler thread"))
            .collect()
    });

    for (name, expected, output) in results {
        assert!(
            !output.status.success(),
            "probe `{name}` unexpectedly compiled"
        );
        let stderr = String::from_utf8(output.stderr).expect("rustc JSON diagnostics are UTF-8");
        let rendered_parts: Vec<String> = stderr
            .lines()
            .filter_map(|line| {
                let diagnostic: RustcDiagnostic = serde_json::from_str(line).ok()?;
                diagnostic.rendered
            })
            .collect();
        let diagnostics = rendered_parts.join("\n");
        assert!(diagnostics.contains(expected), "{name}: {diagnostics}");
    }
}

#[kithara::test(native)]
fn pool_owner_manifests_fail_to_compile() {
    assert_compile_failures(&[
        (
            "both-owners",
            "[dependencies]\n\
             kithara = { path = \"../kithara\" }\n\
             kithara-bufpool = { path = \"../kithara-bufpool\" }\n",
            "needs one pool owner",
        ),
        (
            "feature-off-facade",
            "[dependencies]\n\
             kithara = { path = \"../kithara\", default-features = false }\n\
             kithara-bufpool = { path = \"../kithara-bufpool\" }\n",
            "needs one pool owner",
        ),
        (
            "dev-only-facade",
            "[dependencies]\n\
             kithara-bufpool = { path = \"../kithara-bufpool\" }\n\n\
             [dev-dependencies]\n\
             kithara = { path = \"../kithara\" }\n",
            "needs one pool owner",
        ),
        (
            "target-inactive-facade",
            "[dependencies]\n\
             kithara-bufpool = { path = \"../kithara-bufpool\" }\n\n\
             [target.'cfg(windows)'.dependencies]\n\
             kithara = { path = \"../kithara\" }\n",
            "needs one pool owner",
        ),
        (
            "no-owner",
            "",
            "needs the `kithara-bufpool` crate or the `kithara` facade",
        ),
    ]);
}
