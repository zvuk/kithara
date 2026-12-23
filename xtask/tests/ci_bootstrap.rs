#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn executable(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write compiler-cache fixture executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .expect("make compiler-cache fixture executable runnable");
}

#[cfg(target_os = "linux")]
#[test]
fn cache_exec_refuses_a_full_volume_before_starting_the_compiler_cache() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    let required = u64::MAX.to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["ci", "cache", "exec", "network", "sh", "-c", "exit 19"])
        .current_dir(temp.path())
        .env("CI", "true")
        .env("CARGO_TARGET_DIR", &target)
        .env_remove("KITHARA_CI_BUILD_SLOTS")
        .env("KITHARA_CI_JOB_ROOM_BYTES", &required)
        .env("KITHARA_CI_JOB_ROOM_WAIT_SECONDS", "0")
        .env("KACHE_HOST_CONFIG", temp.path().join("absent-host.toml"))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains(&target.display().to_string()), "{stderr}");
    assert!(
        stderr.contains(&format!("job needs {required}")),
        "{stderr}"
    );
    assert!(kithara_devtools::lease::evict(&target).unwrap().is_some());
}

#[test]
fn local_compilation_does_not_require_ci_services() {
    let temp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
        .current_dir(temp.path())
        .args(["cache", "local", "sh", "-c", "exit 7"])
        .env_remove("CI_JOB_ID")
        .env_remove("GITHUB_RUN_ID")
        .env_remove("KACHE_HOST_CONFIG")
        .env_remove("SCCACHE_BUCKET")
        .env_remove("SCCACHE_ENDPOINT")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
}

#[test]
fn the_target_lease_preserves_the_ci_context_and_child_exit() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
        .current_dir(temp.path())
        .arg("lease")
        .arg(&target)
        .args([
            "context",
            "sh",
            "-c",
            "test \"$GITHUB_ACTIONS\" = true && test \"$GITLAB_CI\" = true || exit 9; exit 7",
        ])
        .env("CI_JOB_ID", "42")
        .env("GITHUB_RUN_ID", "43")
        .env("GITHUB_ACTIONS", "true")
        .env("GITLAB_CI", "true")
        .env_remove("KACHE_HOST_CONFIG")
        .env_remove("SCCACHE_BUCKET")
        .env_remove("SCCACHE_ENDPOINT")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(target.join(".kithara-job-lease").is_file());
    assert!(!target.join(".kithara-job-heartbeat").exists());
}

#[test]
fn an_unused_local_startup_runtime_needs_no_compiler_cache_service() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("kithara-bootstrap.123456");
    fs::create_dir(&runtime).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
        .current_dir(temp.path())
        .arg("--bootstrap-runtime")
        .arg(&runtime)
        .arg("lease")
        .arg(temp.path().join("target"))
        .args(["local", "sh", "-c", "exit 7"])
        .env("TMPDIR", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .env_remove("CI_JOB_ID")
        .env_remove("GITHUB_RUN_ID")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!runtime.exists());
}

#[test]
fn the_initial_runtime_cannot_delete_other_data_or_follow_a_symlink() {
    let temp = tempfile::tempdir().unwrap();
    let owned = temp.path().join("tmp");
    fs::create_dir(&owned).unwrap();
    let foreign = temp.path().join("foreign/kithara-bootstrap.123456");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("keep"), "keep").unwrap();
    let alias = owned.join("kithara-bootstrap.234567");
    std::os::unix::fs::symlink(&foreign, &alias).unwrap();
    let file = owned.join("kithara-bootstrap.345678");
    fs::write(&file, "keep").unwrap();
    let called = temp.path().join("called");
    executable(
        &temp.path().join("kache"),
        "#!/bin/sh\ntouch \"$BOOTSTRAP_CALLED\"\nexit 0\n",
    );
    let path = std::env::join_paths(std::iter::once(temp.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    for runtime in [&foreign, &alias, &file] {
        let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
            .arg("--bootstrap-runtime")
            .arg(runtime)
            .args(["cache", "unsafe-runtime", "sh", "-c", "exit 0"])
            .current_dir(temp.path())
            .env("PATH", &path)
            .env("CI_JOB_ID", "42")
            .env("TMPDIR", &owned)
            .env("BOOTSTRAP_CALLED", &called)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(!called.exists());
        assert_eq!(fs::read_to_string(foreign.join("keep")).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        assert!(alias.is_symlink());
    }
}

#[test]
fn cache_exec_prepares_its_retained_ci_target_before_the_compiler_cache() {
    let target = tempfile::tempdir().unwrap();
    let scratch = target.path().join("tmp").join("interrupted-test");
    fs::create_dir_all(scratch.parent().unwrap()).unwrap();
    fs::write(&scratch, b"disposable build scratch").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["ci", "cache", "exec", "probe", "sh", "-c", "exit 7"])
        .env("GITHUB_RUN_ID", "retained-target-fixture")
        .env("CI", "true")
        .env("GITHUB_ACTIONS", "true")
        .env("CARGO_TARGET_DIR", target.path())
        // This target owns its admission policy, independent of the CI runner.
        .env_remove("KITHARA_CI_BUILD_SLOTS")
        .env("KITHARA_CI_JOB_ROOM_BYTES", "1")
        .env("KITHARA_CI_JOB_ROOM_WAIT_SECONDS", "0")
        .env_remove("KACHE_HOST_CONFIG")
        .env_remove("KACHE_RUNTIME_DIR")
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a missing cache configuration must still refuse compilation"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("KACHE_HOST_CONFIG"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !scratch.exists(),
        "cache-exec left disposable files in its retained CI target: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        kithara_devtools::lease::evict(target.path())
            .unwrap()
            .is_some(),
        "the failed phase must release its target"
    );
}
