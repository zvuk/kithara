//! Manifest-level pool owner checks for `#[derive(Pool)]`.

use std::{
    env,
    ffi::OsStr,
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
    compile_kind: u64,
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

fn host_profile_dir(profile_dir: &Path, compile_kind: u64) -> PathBuf {
    if compile_kind == 0 {
        return profile_dir.to_path_buf();
    }
    let target_root = profile_dir
        .parent()
        .and_then(Path::parent)
        .expect("target root for explicit --target");
    let profile_name = profile_dir.file_name().expect("profile directory name");
    target_root.join(profile_name)
}

enum CargoLayout {
    LegacyDeps {
        profile_dir: PathBuf,
        test_hash: String,
    },
    UnitDir {
        profile_dir: PathBuf,
        unit_dir: PathBuf,
    },
}

impl CargoLayout {
    fn from_exe(exe: &Path) -> Self {
        let exe_dir = exe.parent().expect("test executable directory");
        match exe_dir.file_name().and_then(OsStr::to_str) {
            Some("deps") => {
                let profile_dir = exe_dir.parent().expect("profile directory").to_path_buf();
                let stem = exe
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .expect("UTF-8 test executable stem");
                let test_hash = stem
                    .strip_prefix("pool-")
                    .expect("pool integration test executable hash")
                    .to_owned();
                Self::LegacyDeps {
                    profile_dir,
                    test_hash,
                }
            }
            Some("out") => {
                let unit_dir = exe_dir.parent().expect("unit directory").to_path_buf();
                let package_dir = unit_dir.parent().expect("package directory");
                let build_dir = package_dir.parent().expect("build directory");
                assert_eq!(
                    build_dir.file_name(),
                    Some(OsStr::new("build")),
                    "unexpected Cargo unit-dir layout under {}",
                    exe.display()
                );
                let profile_dir = build_dir.parent().expect("profile directory").to_path_buf();
                Self::UnitDir {
                    profile_dir,
                    unit_dir,
                }
            }
            _ => panic!("unexpected test executable directory in {}", exe.display()),
        }
    }

    fn matching_libraries(&self, host_profile: &Path, target_fp: &str) -> Vec<PathBuf> {
        let scan_dir = match self {
            Self::LegacyDeps { .. } => host_profile.join(".fingerprint"),
            Self::UnitDir { .. } => host_profile.join("build").join("kithara-derive"),
        };
        fs::read_dir(&scan_dir)
            .expect("read Cargo proc-macro fingerprint directory")
            .filter_map(|entry| {
                let entry = entry.expect("read Cargo fingerprint entry");
                let name = entry.file_name();
                let name = name.to_str()?;
                let (lib_hash, lib_fp_path, lib_dir) = match self {
                    Self::LegacyDeps { .. } => (
                        name.strip_prefix("kithara-derive-")?,
                        entry.path().join("lib-kithara_derive"),
                        host_profile.join("deps"),
                    ),
                    Self::UnitDir { .. } => (
                        name,
                        entry.path().join("fingerprint").join("lib-kithara_derive"),
                        entry.path().join("out"),
                    ),
                };
                if !lib_fp_path.is_file() {
                    return None;
                }
                let lib_fp =
                    fs::read_to_string(&lib_fp_path).expect("read lib-kithara_derive fingerprint");
                (lib_fp.trim() == target_fp).then(|| {
                    lib_dir.join(format!(
                        "{}kithara_derive-{lib_hash}{}",
                        env::consts::DLL_PREFIX,
                        env::consts::DLL_SUFFIX
                    ))
                })
            })
            .collect()
    }

    fn profile_dir(&self) -> &Path {
        match self {
            Self::LegacyDeps { profile_dir, .. } | Self::UnitDir { profile_dir, .. } => profile_dir,
        }
    }

    fn unit_fingerprint_path(&self) -> PathBuf {
        match self {
            Self::LegacyDeps {
                profile_dir,
                test_hash,
            } => profile_dir
                .join(".fingerprint")
                .join(format!("kithara-derive-{test_hash}"))
                .join("test-integration-test-pool.json"),
            Self::UnitDir { unit_dir, .. } => unit_dir
                .join("fingerprint")
                .join("test-integration-test-pool.json"),
        }
    }
}

/// Exact proc-macro library built by Cargo for this integration test binary.
fn derive_proc_macro_library() -> PathBuf {
    let exe = env::current_exe().expect("test executable path");
    let layout = CargoLayout::from_exe(&exe);
    let unit_raw = fs::read_to_string(layout.unit_fingerprint_path())
        .expect("read pool test unit fingerprint");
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

    let host_profile = host_profile_dir(layout.profile_dir(), unit.compile_kind);
    let matches = layout.matching_libraries(&host_profile, &target_fp);
    assert_eq!(
        matches.len(),
        1,
        "expected unique kithara-derive library for fingerprint {target_fp}, found {matches:?}"
    );
    let library = matches.into_iter().next().expect("unique match");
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
