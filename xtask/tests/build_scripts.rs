//! Cargo reruns a build script when a named path or variable changes.
//! Without one, it reruns whenever any package file is newer. On a shared
//! build directory, that happens on every claim. So every workspace build
//! script names what it reads before returning, and none reads a per-commit
//! value.

use std::{fs, path::PathBuf};

use syn::{Item, Stmt, visit::Visit};

fn workspace_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
        .parent()
        .expect("xtask has a workspace root")
        .to_path_buf()
}

/// Values that differ on every commit or pipeline: a script that reads one
/// reruns, and rebuilds everything that depends on it, on every job.
const PER_COMMIT: &[&str] = &[
    "CI_COMMIT_SHA",
    "GITHUB_SHA",
    "CI_PIPELINE_ID",
    "GITHUB_RUN_ID",
    "--git-path",
];

#[test]
fn every_build_script_tells_cargo_what_it_reads_before_it_can_return() {
    let root = workspace_root();
    let metadata = cargo_metadata::MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .no_deps()
        .exec()
        .expect("cargo metadata describes the workspace");
    let mut problems = Vec::new();
    let mut checked = 0;
    for package in &metadata.packages {
        for target in package
            .targets
            .iter()
            .filter(|target| target.is_custom_build())
        {
            let path = target.src_path.as_std_path();
            let source = fs::read_to_string(path).expect("a build script is readable");
            for value in PER_COMMIT {
                if source.contains(value) {
                    problems.push(format!(
                        "{}: reads {value}, which changes on every commit",
                        path.display()
                    ));
                }
            }
            let file = syn::parse_file(&source).expect("a build script parses");
            for item in &file.items {
                if let Item::Fn(main) = item
                    && main.sig.ident == "main"
                    && let Some(problem) = main_problem(&main.block.stmts)
                {
                    problems.push(format!("{}: {problem}", path.display()));
                }
            }
            checked += 1;
        }
    }
    assert!(checked > 0, "the workspace has build scripts");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every recipe gets the pinned `ffmpeg` keg on `PKG_CONFIG_PATH` from the root
/// `justfile`. A recipe that runs `just` again evaluates that export again.
/// Build scripts reading it rerun on changes, rebuilding dependents. So the
/// value must not depend on recipe nesting depth.
#[cfg(unix)]
#[test]
fn a_nested_just_hands_build_scripts_the_same_pkg_config_path() {
    use std::{env, os::unix::fs::PermissionsExt, process::Command};

    let root = workspace_root();
    let pins =
        fs::read_to_string(root.join(".config/ci-pins.toml")).expect("the pins are readable");
    let start = pins
        .find("ffmpeg@")
        .expect("the pins name an FFmpeg formula");
    let formula: String = pins[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '@')
        .collect();
    let machine = tempfile::tempdir().expect("a temporary machine prefix");
    let brew = machine.path().join("bin/brew");
    fs::create_dir_all(machine.path().join("bin")).expect("a bin directory");
    fs::write(&brew, "#!/bin/sh\n").expect("a package manager stand-in");
    fs::set_permissions(&brew, fs::Permissions::from_mode(0o755)).expect("an executable stand-in");
    fs::create_dir_all(
        machine
            .path()
            .join("opt")
            .join(&formula)
            .join("lib/pkgconfig"),
    )
    .expect("the keg the pins name");
    let path = format!(
        "{}:{}",
        machine.path().join("bin").display(),
        env::var("PATH").unwrap_or_default()
    );
    let evaluate = |inherited: &str| {
        let output = Command::new("just")
            .arg("--justfile")
            .arg(root.join("justfile"))
            .arg("--working-directory")
            .arg(&root)
            .args(["--evaluate", "PKG_CONFIG_PATH"])
            .env("PATH", &path)
            .env("PKG_CONFIG_PATH", inherited)
            .output()
            .expect("just runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("the value is UTF-8")
    };

    let own = "/elsewhere/lib/pkgconfig";
    let outer = evaluate(own);
    assert!(outer.contains(&formula), "the keg is on the path: {outer}");
    assert!(outer.ends_with(own), "the caller's own path stays: {outer}");
    assert_eq!(evaluate(&outer), outer, "a nested just changed the value");
}

#[cfg(unix)]
fn find_executable(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(unix)]
fn path_without_executable(name: &str, scratch: &std::path::Path) -> std::ffi::OsString {
    use std::os::unix::fs::symlink;

    let original = std::env::var_os("PATH").unwrap_or_default();
    let mut kept = Vec::new();
    for (index, dir) in std::env::split_paths(&original).enumerate() {
        if !dir.join(name).exists() {
            kept.push(dir);
            continue;
        }
        let filtered = scratch.join(format!("path-{index}"));
        fs::create_dir_all(&filtered).expect("create filtered PATH directory");
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_name() != name {
                    let _ = symlink(entry.path(), filtered.join(entry.file_name()));
                }
            }
        }
        kept.push(filtered);
    }
    std::env::join_paths(kept).expect("join filtered PATH entries")
}

#[cfg(unix)]
fn evaluate_just_var(
    root: &std::path::Path,
    just_bin: &std::path::Path,
    var: &str,
    path: &std::ffi::OsStr,
    extra_env: &[(&str, &str)],
) -> String {
    let mut command = std::process::Command::new(just_bin);
    command
        .arg("--justfile")
        .arg(root.join("justfile"))
        .arg("--working-directory")
        .arg(root)
        .args(["--evaluate", var])
        .env("PATH", path)
        .env_remove("KACHE_BUILD_SCRIPT_HERMETIC")
        .env_remove("CI_JOB_ID")
        .env_remove("GITHUB_RUN_ID");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let output = command.output().expect("just evaluates variable");
    assert!(
        output.status.success(),
        "just --evaluate {var} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("evaluated value is UTF-8")
}

#[cfg(unix)]
#[test]
fn local_just_enables_hermetic_build_scripts_and_ci_leaves_it_off() {
    use std::{env, os::unix::fs::PermissionsExt};

    let root = workspace_root();
    let host_path = env::var_os("PATH").unwrap_or_default();
    let just_bin = find_executable("just", &host_path).expect("just binary on PATH");
    let scratch = tempfile::tempdir().expect("temporary PATH fixture");
    let stub_bin = scratch.path().join("with-kache");
    fs::create_dir_all(&stub_bin).expect("create stub bin directory");
    let kache_stub = stub_bin.join("kache");
    fs::write(&kache_stub, "#!/bin/sh\nexit 0\n").expect("write kache stub");
    fs::set_permissions(&kache_stub, fs::Permissions::from_mode(0o755))
        .expect("mark kache stub executable");

    let path_without_kache = path_without_executable("kache", scratch.path());
    let mut entries = vec![stub_bin];
    entries.extend(env::split_paths(&path_without_kache));
    let path_with_kache = env::join_paths(entries).expect("join PATH with stub kache");

    assert_eq!(
        evaluate_just_var(
            &root,
            &just_bin,
            "KACHE_BUILD_SCRIPT_HERMETIC",
            &path_with_kache,
            &[]
        ),
        "1"
    );
    assert_eq!(
        evaluate_just_var(
            &root,
            &just_bin,
            "KACHE_BUILD_SCRIPT_HERMETIC",
            &path_with_kache,
            &[("CI_JOB_ID", "123")],
        ),
        ""
    );
    assert_eq!(
        evaluate_just_var(
            &root,
            &just_bin,
            "KACHE_BUILD_SCRIPT_HERMETIC",
            &path_with_kache,
            &[("GITHUB_RUN_ID", "456")],
        ),
        ""
    );
    assert_eq!(
        evaluate_just_var(
            &root,
            &just_bin,
            "KACHE_BUILD_SCRIPT_HERMETIC",
            &path_with_kache,
            &[("KACHE_BUILD_SCRIPT_HERMETIC", "0")],
        ),
        "0"
    );
    assert_eq!(
        evaluate_just_var(
            &root,
            &just_bin,
            "KACHE_BUILD_SCRIPT_HERMETIC",
            &path_without_kache,
            &[],
        ),
        ""
    );
}

#[cfg(unix)]
struct IsolatedKacheDaemon {
    kache_bin: PathBuf,
    env: Vec<(&'static str, String)>,
}

#[cfg(unix)]
impl Drop for IsolatedKacheDaemon {
    fn drop(&mut self) {
        use std::process::{Command, Stdio};

        let mut command = Command::new(&self.kache_bin);
        command
            .args(["daemon", "stop"])
            .env_remove("KACHE_SOCKET_PATH")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, value) in &self.env {
            command.env(key, value);
        }
        let _ = command.status();
    }
}

#[cfg(unix)]
fn count_tree_matches(dir: &std::path::Path, suffix: &str) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                count_tree_matches(&path, suffix)
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(suffix))
            {
                1
            } else {
                0
            }
        })
        .sum()
}

#[cfg(unix)]
fn build_script_out_dir(cargo_stdout: &[u8], package: &str) -> PathBuf {
    String::from_utf8_lossy(cargo_stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|message| {
            message["reason"] == "build-script-executed"
                && message["package_id"]
                    .as_str()
                    .is_some_and(|id| id.contains(package))
        })
        .and_then(|message| message["out_dir"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| panic!("Cargo reported no {package} build-script OUT_DIR"))
}

#[cfg(unix)]
fn write_hermetic_probe_package(pkg: &std::path::Path, counter: &std::path::Path) {
    fs::create_dir_all(pkg.join("src")).expect("create probe src");
    fs::write(
        pkg.join("Cargo.toml"),
        "[package]\nname = \"hermetic-probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .expect("write probe manifest");
    fs::write(
        pkg.join("src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\npub fn probe() -> (&'static str, &'static str) {\n    (TOOL, RAW_OUT)\n}\n",
    )
    .expect("write probe lib.rs");
    let build_rs = format!(
        r#"use std::{{env, fs::{{self, OpenOptions}}, io::Write, path::PathBuf}};

const COUNTER_PATH: &str = {counter:?};

fn main() {{
    println!("cargo::rerun-if-changed=build.rs");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(COUNTER_PATH)
        .expect("open execution counter");
    writeln!(log, "ran").expect("record build script run");
    let generated = format!(
        "pub const TOOL: &str = \"/usr/bin/cc\";\npub const RAW_OUT: &str = {{:?}};\n",
        out_dir.display().to_string()
    );
    fs::write(out_dir.join("generated.rs"), generated).expect("write generated.rs");
}}
"#,
        counter = counter.display().to_string(),
    );
    fs::write(pkg.join("build.rs"), build_rs).expect("write probe build.rs");
}

#[cfg(unix)]
#[test]
fn kache_hermetic_mode_reuses_out_dir_embedding_build_script_across_target_dirs() {
    use std::{
        env,
        process::{Command, Stdio},
    };

    let root = workspace_root();
    let host_path = env::var_os("PATH").unwrap_or_default();
    let just_bin = find_executable("just", &host_path).expect("just binary on PATH");
    let kache_bin = find_executable("kache", &host_path).expect("kache binary on PATH");
    let hermetic = evaluate_just_var(
        &root,
        &just_bin,
        "KACHE_BUILD_SCRIPT_HERMETIC",
        &host_path,
        &[],
    );
    assert_eq!(
        hermetic, "1",
        "local justfile must enable hermetic build scripts"
    );

    let scratch = tempfile::tempdir().expect("isolated kache test workspace");
    let pkg = scratch.path().join("pkg");
    let store = scratch.path().join("store");
    let runtime = scratch.path().join("runtime");
    let empty_cfg = scratch.path().join("kache.toml");
    let counter = scratch.path().join("counter.log");
    fs::create_dir_all(&store).expect("create isolated store");
    fs::create_dir_all(&runtime).expect("create isolated runtime");
    fs::write(&empty_cfg, "").expect("create empty kache config");
    write_hermetic_probe_package(&pkg, &counter);

    let kache_env = vec![
        ("KACHE_CACHE_DIR", store.display().to_string()),
        ("KACHE_RUNTIME_DIR", runtime.display().to_string()),
        ("KACHE_CONFIG", empty_cfg.display().to_string()),
        ("KACHE_HOST_CONFIG", empty_cfg.display().to_string()),
        ("KACHE_LOCAL_ONLY", "1".to_owned()),
        ("KACHE_PREFETCH_ENABLED", "false".to_owned()),
        ("KACHE_FALLBACK", String::new()),
        ("KACHE_BUILD_SCRIPT_HERMETIC", hermetic),
        ("RUSTC_WRAPPER", kache_bin.display().to_string()),
    ];
    let _daemon = IsolatedKacheDaemon {
        kache_bin: kache_bin.clone(),
        env: kache_env.clone(),
    };
    let mut start = Command::new(&kache_bin);
    start
        .args(["daemon", "start"])
        .env_remove("KACHE_SOCKET_PATH")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in &kache_env {
        start.env(key, value);
    }
    assert!(
        start
            .status()
            .expect("start isolated kache daemon")
            .success(),
        "isolated kache daemon failed to start"
    );

    let run_probe = |label: &str| {
        let target_dir = scratch.path().join(label);
        let mut cmd = Command::new("cargo");
        cmd.args(["check", "--offline", "--message-format=json"])
            .current_dir(&pkg)
            .env("CARGO_TARGET_DIR", &target_dir)
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("KACHE_SOCKET_PATH")
            .env_remove("RUSTC_WORKSPACE_WRAPPER");
        for (key, value) in &kache_env {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("run cargo check with kache");
        assert!(
            output.status.success(),
            "cargo check in {label} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let runs = fs::read_to_string(&counter)
            .expect("read execution counter")
            .lines()
            .count();
        (build_script_out_dir(&output.stdout, "hermetic-probe"), runs)
    };

    let (_t1, runs_t1) = run_probe("t1");
    let (_t2, runs_t2) = run_probe("t2");
    let (out_t3, runs_t3) = run_probe("t3");

    assert!(runs_t1 >= 1, "first build must execute build.rs once");
    assert_eq!(
        runs_t3, runs_t2,
        "third target dir must hit sealed hermetic OUT_DIR without running build.rs (t1={runs_t1}, t2={runs_t2}, t3={runs_t3})"
    );
    let out_v2 = store.join("out-dirs/v2");
    let sealed_dirs = fs::read_dir(&out_v2)
        .expect("out-dirs/v2 directory exists")
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .count();
    assert!(
        sealed_dirs >= 1,
        "expected at least one sealed out-dirs/v2 entry"
    );
    assert_eq!(
        count_tree_matches(&out_v2, ".refused"),
        0,
        "unexpected .refused markers"
    );
    assert!(
        fs::symlink_metadata(&out_t3)
            .expect("t3 out dir metadata")
            .file_type()
            .is_symlink(),
        "expected symlinked OUT_DIR at {}",
        out_t3.display()
    );
    let canonical_out = fs::canonicalize(&out_t3).expect("canonical t3 OUT_DIR");
    let canonical_v2 = fs::canonicalize(&out_v2).expect("canonical out-dirs/v2");
    assert!(
        canonical_out.starts_with(&canonical_v2),
        "{} should point inside {}",
        canonical_out.display(),
        canonical_v2.display()
    );
}

#[cfg(unix)]
#[test]
fn rustc_wrapper_comes_from_kache_environment_not_ci_run_id() {
    use std::{env, process::Command};

    let root = workspace_root();
    let just = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("just"))
        .find(|candidate| candidate.is_file())
        .expect("just is on PATH");
    let evaluate = |wrapper: Option<&str>| {
        let mut command = Command::new(&just);
        command
            .arg("--justfile")
            .arg(root.join("justfile"))
            .arg("--working-directory")
            .arg(&root)
            .args(["--evaluate", "RUSTC_WRAPPER"])
            .env("PATH", "/usr/bin:/bin")
            .env("GITHUB_RUN_ID", "46308167882")
            .env("CI_JOB_ID", "11076552")
            .env_remove("RUSTC_WRAPPER");
        if let Some(value) = wrapper {
            command.env("RUSTC_WRAPPER", value);
        }
        let output = command.output().expect("just runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("the value is UTF-8")
    };

    assert_eq!(
        evaluate(None),
        "",
        "bare-metal host runner without kache must not infer RUSTC_WRAPPER from CI IDs"
    );
    assert_eq!(
        evaluate(Some("kache")),
        "kache",
        "container lane environment declaring RUSTC_WRAPPER=kache must stay wrapped"
    );
}

/// Browser orchestration belongs to xtask; Just only routes its arguments.
#[test]
fn wasm_recipe_only_dispatches_to_its_rust_owner() {
    let root = workspace_root();
    let source = fs::read_to_string(root.join(".config/just/test.just")).unwrap();
    let body = source.split("wasm *ARGS:\n").nth(1).expect("wasm recipe");
    let commands: Vec<_> = body
        .lines()
        .take_while(|line| line.starts_with(' '))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(commands, ["just _xtask wasm test \"$@\""]);
}

#[cfg(unix)]
mod ui_font_cache {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::Path,
        process::{Command, ExitStatus},
    };

    use super::workspace_root;

    fn ui_recipe_script(source: &str, fonts_conf: &Path) -> String {
        let body = source
            .split("\nui:\n")
            .nth(1)
            .expect("test.just declares the ui recipe");
        let script = body
            .lines()
            .take_while(|line| line.is_empty() || line.starts_with(' '))
            .map(|line| line.strip_prefix("    ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            script.contains("/etc/fonts/fonts.conf"),
            "ui recipe still keys font-cache preparation on the system fonts.conf"
        );
        script.replace(
            "/etc/fonts/fonts.conf",
            fonts_conf
                .to_str()
                .expect("fixture fonts.conf path is UTF-8"),
        )
    }

    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).expect("write command double");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .expect("mark command double executable");
    }

    fn shell_single_quote(path: &Path) -> String {
        format!(
            "'{}'",
            path.to_str()
                .expect("fixture path is UTF-8")
                .replace('\'', "'\\''")
        )
    }

    struct UiRecipeRun {
        status: ExitStatus,
        stderr: String,
        fc_cache: String,
        just: String,
        cargo: String,
    }

    fn run_ui_recipe_with_command_doubles() -> UiRecipeRun {
        let root = workspace_root();
        let fixture = tempfile::tempdir().expect("ui recipe fixture");
        let workspace = fixture.path().join("workspace");
        let stub_bin = fixture.path().join("bin");
        let fonts_conf = workspace.join("fonts.conf");
        fs::create_dir_all(workspace.join(".config")).expect("fixture config directory");
        fs::create_dir_all(&stub_bin).expect("fixture command directory");
        fs::copy(
            root.join(".config/fontconfig-tests.conf"),
            workspace.join(".config/fontconfig-tests.conf"),
        )
        .expect("copy the UI fontconfig template");
        fs::write(&fonts_conf, "").expect("fixture system fonts.conf");

        let fc_cache_record = fixture.path().join("fc-cache.log");
        let just_record = fixture.path().join("just.log");
        let cargo_record = fixture.path().join("cargo.log");
        write_executable(
            &stub_bin.join("fc-cache"),
            &format!(
                "#!/bin/sh\nrecord={}\nif [ \"${{SOURCE_DATE_EPOCH+set}}\" = set ]; then\n  epoch=\"set:${{SOURCE_DATE_EPOCH}}\"\nelse\n  epoch=unset\nfi\n{{\n  printf 'called=1\\n'\n  printf 'epoch=%s\\n' \"$epoch\"\n  printf 'args=%s\\n' \"$*\"\n  printf 'fontconfig=%s\\n' \"${{FONTCONFIG_FILE-}}\"\n}} > \"$record\"\nexit 0\n",
                shell_single_quote(&fc_cache_record)
            ),
        );
        write_executable(
            &stub_bin.join("just"),
            &format!(
                "#!/bin/sh\nrecord={}\n{{\n  printf 'epoch=%s\\n' \"${{SOURCE_DATE_EPOCH-unset}}\"\n  printf 'cflags=%s\\n' \"${{CFLAGS-}}\"\n  printf 'cxxflags=%s\\n' \"${{CXXFLAGS-}}\"\n  printf 'args=%s\\n' \"$*\"\n  printf -- '--\\n'\n}} >> \"$record\"\nexit 0\n",
                shell_single_quote(&just_record)
            ),
        );
        write_executable(
            &stub_bin.join("cargo"),
            &format!(
                "#!/bin/sh\nrecord={}\n{{\n  printf 'epoch=%s\\n' \"${{SOURCE_DATE_EPOCH-unset}}\"\n  printf 'cflags=%s\\n' \"${{CFLAGS-}}\"\n  printf 'cxxflags=%s\\n' \"${{CXXFLAGS-}}\"\n  printf 'args=%s\\n' \"$*\"\n}} > \"$record\"\nexit 0\n",
                shell_single_quote(&cargo_record)
            ),
        );

        let source =
            fs::read_to_string(root.join(".config/just/test.just")).expect("test.just is readable");
        let script_path = fixture.path().join("ui-recipe.sh");
        fs::write(&script_path, ui_recipe_script(&source, &fonts_conf))
            .expect("write extracted ui recipe");

        let output = Command::new("bash")
            .arg(&script_path)
            .current_dir(&workspace)
            .env("PATH", format!("{}:/usr/bin:/bin", stub_bin.display()))
            .env("SOURCE_DATE_EPOCH", "0")
            .env("CFLAGS", "-g -ffile-prefix-map=/slot=/alias")
            .env("CXXFLAGS", "-O2 -ffile-prefix-map=/slot=/alias")
            .env_remove("FONTCONFIG_FILE")
            .output()
            .expect("extracted ui recipe runs");

        UiRecipeRun {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            fc_cache: fs::read_to_string(&fc_cache_record).unwrap_or_default(),
            just: fs::read_to_string(&just_record).unwrap_or_default(),
            cargo: fs::read_to_string(&cargo_record).unwrap_or_default(),
        }
    }

    #[test]
    fn ui_recipe_fills_the_font_cache_without_the_lane_source_date_epoch() {
        let run = run_ui_recipe_with_command_doubles();
        assert!(run.status.success(), "ui recipe failed: {}", run.stderr);
        assert!(
            run.fc_cache.contains("called=1"),
            "ui recipe skipped fc-cache: {}",
            run.fc_cache
        );
        assert!(
            run.fc_cache.contains("epoch=unset"),
            "fc-cache inherited SOURCE_DATE_EPOCH: {}",
            run.fc_cache
        );
        assert!(
            run.fc_cache.contains("args=-v"),
            "fc-cache arguments changed: {}",
            run.fc_cache
        );
        assert_eq!(
            run.just.matches("epoch=0").count(),
            4,
            "later just commands lost SOURCE_DATE_EPOCH=0: {}",
            run.just
        );
        assert!(
            !run.just.contains("epoch=unset"),
            "later just commands lost SOURCE_DATE_EPOCH: {}",
            run.just
        );
        assert!(
            run.cargo.contains("epoch=0"),
            "later cargo command lost SOURCE_DATE_EPOCH=0: {}",
            run.cargo
        );
        assert!(
            run.just
                .contains("cflags=-g -ffile-prefix-map=/slot=/alias"),
            "later just commands lost CFLAGS: {}",
            run.just
        );
        assert!(
            run.just
                .contains("cxxflags=-O2 -ffile-prefix-map=/slot=/alias"),
            "later just commands lost CXXFLAGS: {}",
            run.just
        );
        assert!(
            run.cargo
                .contains("cflags=-g -ffile-prefix-map=/slot=/alias"),
            "later cargo command lost CFLAGS: {}",
            run.cargo
        );
        assert!(
            run.cargo
                .contains("cxxflags=-O2 -ffile-prefix-map=/slot=/alias"),
            "later cargo command lost CXXFLAGS: {}",
            run.cargo
        );
    }
}

#[test]
fn apple_recipe_only_dispatches_to_its_rust_owner() {
    let root = workspace_root();
    let source = fs::read_to_string(root.join(".config/just/platform.just")).unwrap();
    let body = source
        .split("apple MODE=\"xcframework\" *ARGS:\n")
        .nth(1)
        .expect("apple recipe");
    let commands: Vec<_> = body
        .lines()
        .take_while(|line| line.starts_with(' '))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(commands, ["just _xtask apple \"$@\""]);
}

#[test]
fn trunk_postbuild_hooks_use_the_cached_xtask_entry() {
    let root = workspace_root();
    for package in ["kithara-ffi", "kithara-app"] {
        let source = fs::read_to_string(root.join(format!("crates/{package}/Trunk.toml")))
            .expect("Trunk configuration is readable");
        let config: toml::Value = toml::from_str(&source).expect("Trunk configuration parses");
        let hook = config["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hook| hook["stage"].as_str() == Some("post_build"))
            .expect("Trunk has a post-build hook");
        assert_eq!(hook["command"].as_str(), Some("just"), "{package}");
        let args: Vec<_> = hook["command_arguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "tooling",
                "xtask",
                "wasm",
                "postbuild",
                "--package",
                package
            ],
            "{package}"
        );
    }
}

/// What is wrong with a `main` that can return, or ends, before it names a
/// path or a variable to cargo.
fn main_problem(stmts: &[Stmt]) -> Option<&'static str> {
    for stmt in stmts {
        if is_directive(stmt) {
            return None;
        }
        let mut exit = Exit::default();
        exit.visit_stmt(stmt);
        if exit.found {
            return Some("returns before printing a rerun-if directive");
        }
    }
    Some("prints no rerun-if directive")
}

/// A `println!` whose format string starts with a rerun-if directive.
fn is_directive(stmt: &Stmt) -> bool {
    let Stmt::Macro(stmt) = stmt else {
        return false;
    };
    stmt.mac.path.is_ident("println")
        && stmt
            .mac
            .tokens
            .clone()
            .into_iter()
            .next()
            .is_some_and(|token| {
                let text = token.to_string();
                text.starts_with("\"cargo::rerun-if") || text.starts_with("\"cargo:rerun-if")
            })
}

/// Whether a statement can leave `main`: a `return` or a `?` outside any
/// closure or nested item.
#[derive(Default)]
struct Exit {
    found: bool,
}

impl<'ast> Visit<'ast> for Exit {
    fn visit_expr_return(&mut self, _: &'ast syn::ExprReturn) {
        self.found = true;
    }

    fn visit_expr_try(&mut self, _: &'ast syn::ExprTry) {
        self.found = true;
    }

    /// A closure's `return` leaves the closure, not `main`.
    fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}

    /// A nested item's `return` leaves that item.
    fn visit_item(&mut self, _: &'ast Item) {}
}
