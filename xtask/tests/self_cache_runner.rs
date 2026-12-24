#![cfg(unix)]

use std::{
    env, fs,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    os::unix::{fs::PermissionsExt, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Barrier, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, anyhow};
use kithara_devtools::lock::FileLock;
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill, killpg},
    unistd::Pid,
};
use tempfile::TempDir;

fn bin_exe_xtask() -> std::ffi::OsString {
    env::var_os("CARGO_BIN_EXE_xtask")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_xtask").into())
}

fn bin_exe_fake_tool() -> std::ffi::OsString {
    env::var_os("CARGO_BIN_EXE_fake-tool")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_fake-tool").into())
}

fn bin_exe_ci_bootstrap() -> std::ffi::OsString {
    env::var_os("CARGO_BIN_EXE_ci-bootstrap")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_ci-bootstrap").into())
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
        .parent()
        .expect("xtask has a workspace root")
        .to_path_buf()
}

struct Fixture {
    _temp: TempDir,
    bootstrap_artifact: PathBuf,
    bootstrap_cargo: PathBuf,
    /// The Cargo home this fixture hands to every command it spawns.
    ///
    /// Discovering the xtask source closure runs `cargo metadata`, which
    /// takes the package cache lock of its Cargo home even for a workspace
    /// without dependencies. A CI host shares one Cargo home between its
    /// runners, so the inherited one would make this fixture wait for
    /// whatever another job is downloading.
    cargo_home: PathBuf,
    cargo_log: PathBuf,
    fake_bin: PathBuf,
    git_log: PathBuf,
    justfile: PathBuf,
    root: PathBuf,
    /// The build directory this fixture hands to every command it spawns.
    ///
    /// `_xtask-bootstrap` exports `CARGO_TARGET_DIR` for the self-cache build
    /// and `layout::target_dir` reads it back. The commands spawned here stand
    /// in for that recipe, so they name this directory instead of inheriting
    /// the one the surrounding lane is building into.
    target: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("repo");
        let fake_bin = temp.path().join("bin");
        let cargo_log = temp.path().join("cargo.log");
        let git_log = temp.path().join("git.log");
        let bootstrap_cargo = temp.path().join("bootstrap-cargo");
        let cargo_home = temp.path().join("cargo-home");
        let justfile = root.join("justfile");
        fs::create_dir_all(root.join(".config"))?;
        fs::create_dir_all(root.join(".config/ci"))?;
        fs::create_dir_all(root.join(".git/xtask-cache"))?;
        fs::create_dir_all(root.join("xtask/src"))?;
        fs::create_dir_all(&fake_bin)?;
        fs::create_dir_all(&cargo_home)?;
        fs::write(temp.path().join("kache-host.toml"), "[cache]\n")?;
        write_executable(
            &fake_bin.join("kache"),
            r#"#!/bin/sh
case "$1 $2" in
  'daemon start') exec "$BOOTSTRAP_FAKE_KACHE" --kache-start ;;
  'stats --json') printf '%s' '{"remote":"s3://fixture/kache","daemon_connected":true,"daemon_remote_readonly":false}' ;;
  'daemon stop') ;;
  *) exec "$@" ;;
esac
"#,
        )?;
        let repository = workspace_root();
        fs::copy(repository.join("justfile"), &justfile)?;
        fs::copy(
            repository.join(".config/ci-pins.toml"),
            root.join(".config/ci-pins.toml"),
        )?;
        fs::copy(bin_exe_ci_bootstrap(), fake_bin.join("ci-bootstrap"))?;
        let module_source = repository.join(".config/just");
        let module_target = root.join(".config/just");
        fs::create_dir_all(&module_target)?;
        for entry in fs::read_dir(&module_source)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                fs::copy(entry.path(), module_target.join(entry.file_name()))?;
            }
        }
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"xtask\"]\n",
        )?;
        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"xtask\"\nversion = \"0.0.0\"\n",
        )?;
        fs::write(
            root.join("xtask/Cargo.toml"),
            "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )?;
        fs::write(root.join("xtask/src/main.rs"), "fn main() {}\n")?;
        write_config(&root, false)?;
        write_executable(
            &fake_bin.join("cargo"),
            r#"#!/bin/sh
set -eu
if test -n "${SELF_CACHE_TOOLCHAIN_LOG-}"; then
    printf '%s\n' "${RUSTUP_TOOLCHAIN-}" >> "$SELF_CACHE_TOOLCHAIN_LOG"
fi
case "$*" in
  *'-p xtask --no-default-features --bin ci-bootstrap'*)
    driver_target=; driver_host=
    while test "$#" -gt 0; do
      case "$1" in
        --target-dir) driver_target=$2; shift ;;
        --target) driver_host=$2; shift ;;
      esac
      shift
    done
    if test -n "${KACHE_RUNTIME_DIR-}"; then mkdir -p "$KACHE_RUNTIME_DIR"; fi
    mkdir -p "$driver_target/$driver_host/debug"
    cp "$(command -v ci-bootstrap)" "$driver_target/$driver_host/debug/ci-bootstrap"
    exit 0
    ;;
esac
printf '%s\n' "$*" >> "$SELF_CACHE_CARGO_LOG"
printf 'target=%s\n' "${CARGO_TARGET_DIR-}" >> "$SELF_CACHE_CARGO_LOG"
printf '%s\n' 'compiler-cache diagnostic from the failed build'
exit 97
"#,
        )?;
        let target = fs::canonicalize(&root)
            .context("resolve fixture root")?
            .join("target/xtask-self-cache");
        let bootstrap_artifact = target.join("debug/xtask");
        fs::create_dir_all(
            bootstrap_artifact
                .parent()
                .context("bootstrap artifact has no parent")?,
        )?;
        fs::copy(bin_exe_xtask(), &bootstrap_artifact)?;
        let mut permissions = fs::metadata(&bootstrap_artifact)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&bootstrap_artifact, permissions)?;
        write_executable(
            &bootstrap_cargo,
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$SELF_CACHE_BOOTSTRAP_ARTIFACT\"\n",
        )?;
        write_executable(
            &fake_bin.join("git"),
            r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$SELF_CACHE_GIT_LOG"
exit 98
"#,
        )?;
        Ok(Self {
            _temp: temp,
            bootstrap_artifact,
            bootstrap_cargo,
            cargo_home,
            cargo_log,
            fake_bin,
            git_log,
            justfile,
            root,
            target,
        })
    }

    fn use_git_checkout(&self) -> Result<()> {
        fs::remove_file(self.fake_bin.join("git"))?;
        fs::write(self.root.join(".gitignore"), "/target/\n/.ci-bootstrap/\n")?;
        for args in [["init", "--quiet"], ["add", "--all"]] {
            let output = Command::new("git")
                .current_dir(&self.root)
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE")
                .args(args)
                .output()?;
            assert_success(&output);
        }
        Ok(())
    }

    fn apply_base_env(&self, command: &mut Command) -> Result<()> {
        command
            .env("CI", "")
            .env("CI_JOB_ID", "")
            .env("GITHUB_RUN_ID", "")
            .env("CARGO", env!("CARGO"))
            .env("CARGO_HOME", &self.cargo_home)
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env("PATH", self.fake_path()?);
        Ok(())
    }

    fn bootstrap_command(&self) -> Command {
        let mut command = Command::new(bin_exe_xtask());
        self.apply_base_env(&mut command).expect("fixture PATH");
        command
            .args(["self-cache", "bootstrap"])
            .current_dir(&self.root)
            .env_remove("KITHARA_BOOTSTRAP_TARGET")
            .env("CARGO_TARGET_DIR", &self.target)
            .env(
                "KACHE_HOST_CONFIG",
                self._temp.path().join("kache-host.toml"),
            )
            .env("BOOTSTRAP_FAKE_KACHE", bin_exe_fake_tool())
            .env("KITHARA_TEST_STDOUT", r#"{"remote":"s3://fixture/kache","daemon_connected":true,"daemon_remote_readonly":false}"#)
            .env("SCCACHE_BUCKET", "fixture")
            .env("SCCACHE_ENDPOINT", "http://cache:9000")
            .env("XTASK_SELF_CACHE_CARGO", &self.bootstrap_cargo)
            .env("SELF_CACHE_BOOTSTRAP_ARTIFACT", &self.bootstrap_artifact)
            .stdin(Stdio::null());
        command
    }

    fn bootstrap(&self) -> Result<Output> {
        self.bootstrap_command()
            .output()
            .context("bootstrap self-cache fixture")
    }

    fn active_generation(&self) -> Result<PathBuf> {
        let body = fs::read_to_string(locator(&self.root)?)?;
        Ok(PathBuf::from(body.trim()))
    }

    fn active_binary(&self) -> Result<PathBuf> {
        Ok(self.active_generation()?.join("xtask"))
    }

    fn cached(&self, args: &[&str]) -> Result<Output> {
        self.cached_from(&self.root, args)
    }

    fn cached_with_input(&self, args: &[&str], input: &[u8]) -> Result<Output> {
        let mut command = Command::new(self.active_binary()?);
        command
            .args(args)
            .current_dir(&self.root)
            .env("CI", "")
            .env("CI_JOB_ID", "")
            .env("GITHUB_RUN_ID", "")
            .env("CARGO_TARGET_DIR", &self.target)
            .env("CARGO_HOME", &self.cargo_home)
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env("PATH", self.fake_path()?)
            .env("SELF_CACHE_CARGO_LOG", &self.cargo_log)
            .env("SELF_CACHE_GIT_LOG", &self.git_log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        child
            .stdin
            .take()
            .context("open cached xtask stdin")?
            .write_all(input)?;
        child.wait_with_output().context("run cached xtask")
    }

    fn cached_from(&self, root: &Path, args: &[&str]) -> Result<Output> {
        self.cached_in(root, args, Some(&self.target))
    }

    fn cached_in(&self, root: &Path, args: &[&str], target: Option<&Path>) -> Result<Output> {
        self.cached_command(root, args, target)?
            .output()
            .context("run cached xtask")
    }

    fn cached_command(&self, root: &Path, args: &[&str], target: Option<&Path>) -> Result<Command> {
        let fake_cargo = self.fake_bin.join("cargo");
        let mut command = Command::new(self.active_binary()?);
        self.apply_base_env(&mut command)?;
        command
            .args(args)
            .current_dir(root)
            .env("XTASK_SELF_CACHE_CARGO", &fake_cargo)
            .env("SELF_CACHE_CARGO_LOG", &self.cargo_log)
            .env("SELF_CACHE_GIT_LOG", &self.git_log)
            .stdin(Stdio::null());
        match target {
            Some(target) => command.env("CARGO_TARGET_DIR", target),
            None => command.env_remove("CARGO_TARGET_DIR"),
        };
        Ok(command)
    }

    fn transport(&self, root: &Path) -> Result<Output> {
        self.just(
            root,
            &["_xtask-cached", "strict", "self-cache", "probe"],
            None,
        )
    }

    fn just(&self, root: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Output> {
        let mut command = self.just_command(root, args)?;
        command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().context("start Just self-cache transport")?;
        if let Some(input) = input {
            let mut stdin = child.stdin.take().context("open Just transport stdin")?;
            let written = stdin.write_all(input);
            drop(stdin);
            accept_a_refused_payload(written)?;
        }
        child
            .wait_with_output()
            .context("run Just self-cache transport")
    }

    fn just_command(&self, root: &Path, args: &[&str]) -> Result<Command> {
        let mut command = Command::new("just");
        command
            .arg("--justfile")
            .arg(&self.justfile)
            .arg("--working-directory")
            .arg(root)
            .args(args)
            .env("CI", "")
            .env("CI_JOB_ID", "")
            .env("GITHUB_RUN_ID", "")
            .env_remove("KITHARA_XTASK_TARGET")
            .env_remove("KITHARA_BOOTSTRAP_TARGET")
            .env(
                "KACHE_HOST_CONFIG",
                self._temp.path().join("kache-host.toml"),
            )
            .env("BOOTSTRAP_FAKE_KACHE", bin_exe_fake_tool())
            .env("KITHARA_TEST_STDOUT", r#"{"remote":"s3://fixture/kache","daemon_connected":true,"daemon_remote_readonly":false}"#)
            .env("SCCACHE_BUCKET", "fixture")
            .env("SCCACHE_ENDPOINT", "http://cache:9000")
            .env("CARGO_TARGET_DIR", &self.target)
            .env("CARGO", env!("CARGO"))
            .env("CARGO_HOME", &self.cargo_home)
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env("PATH", self.fake_path()?)
            .env("SELF_CACHE_CARGO_LOG", &self.cargo_log)
            .env("SELF_CACHE_GIT_LOG", &self.git_log)
            .env("SELF_CACHE_TEST_XTASK", bin_exe_xtask())
            .env("XTASK_SELF_CACHE_CARGO", &self.bootstrap_cargo)
            .env("SELF_CACHE_BOOTSTRAP_ARTIFACT", &self.bootstrap_artifact);
        Ok(command)
    }

    fn install_fake_transport(&self) -> Result<()> {
        let generation = self.root.join(".git/xtask-cache/generation-fake");
        fs::create_dir_all(&generation)?;
        write_executable(
            &generation.join("xtask"),
            r#"#!/bin/sh
set -eu
case "${1-}" in
  self-cache)
    case "${2-}" in
      probe) ;;
      status) printf 'current\n' ;;
      refresh) printf 'target=%s\n' "${CARGO_TARGET_DIR-}" >> "$SELF_CACHE_CARGO_LOG" ;;
      *) exit 2 ;;
    esac
    ;;
  record)
    shift
    for argument in "$@"; do
      printf 'arg=<%s>\n' "$argument"
    done
    IFS= read -r input || true
    printf 'stdin=<%s>\n' "$input"
    ;;
  exit-status)
    exit "$2"
    ;;
  terminate)
    kill -TERM "$$"
    exit 99
    ;;
  lease-check)
    : > "$SELF_CACHE_READY"
    while [ ! -e "$SELF_CACHE_RELEASE" ]; do sleep 0.01; done
    ;;
  *)
    exit 3
    ;;
esac
"#,
        )?;
        fs::write(locator(&self.root)?, format!("{}\n", generation.display()))?;
        Ok(())
    }

    fn install_outer_bootstrap_cargo(&self) -> Result<()> {
        write_executable(
            &self.fake_bin.join("cargo"),
            r#"#!/bin/sh
set -eu
case "$*" in
  *'-p xtask --no-default-features --bin ci-bootstrap'*)
    driver_target=; driver_host=
    while test "$#" -gt 0; do
      case "$1" in
        --target-dir) driver_target=$2; shift ;;
        --target) driver_host=$2; shift ;;
      esac
      shift
    done
    if test -n "${KACHE_RUNTIME_DIR-}"; then mkdir -p "$KACHE_RUNTIME_DIR"; fi
    mkdir -p "$driver_target/$driver_host/debug"
    cp "$(command -v ci-bootstrap)" "$driver_target/$driver_host/debug/ci-bootstrap"
    exit 0
    ;;
esac
printf '%s\n' "$*" >> "$SELF_CACHE_CARGO_LOG"
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
[ "$#" -gt 0 ] || { printf 'fixture cargo received no run arguments\n' >&2; exit 2; }
shift
exec "$SELF_CACHE_TEST_XTASK" "$@"
"#,
        )
    }

    fn observe_bootstrap_launcher(&self) -> Result<()> {
        write_executable(
            &self.fake_bin.join("rustc"),
            "#!/bin/sh\nprintf '%s\\n' \"$RUSTUP_TOOLCHAIN:$*\" > \"$SELF_CACHE_HOST_LOG\"\nprintf 'fixture-host\\n'\n",
        )?;
        write_executable(
            &self.fake_bin.join("cargo"),
            r#"#!/bin/sh
set -eu
{
    printf 'arg=<%s>\n' "$@"
    printf 'target=<%s>\nsocket=<%s>\ngithub=<%s>\ngitlab=<%s>\n' "${CARGO_TARGET_DIR-}" "${KACHE_SOCKET_PATH-unset}" "$GITHUB_ACTIONS" "$GITLAB_CI"
    printf 'runtime=<%s>\ntimeout=<%s>\nprefetch=<%s>\ntoolchain=<%s>\n' "$KACHE_RUNTIME_DIR" "$KACHE_DAEMON_IDLE_TIMEOUT" "$KACHE_PREFETCH_ENABLED" "$RUSTUP_TOOLCHAIN"
} >> "$SELF_CACHE_BUILD_LOG"
[ "$SELF_CACHE_BUILD_STATUS" = 0 ] || exit "$SELF_CACHE_BUILD_STATUS"
driver_target=; driver_host=
while test "$#" -gt 0; do
    case "$1" in
        --target-dir) driver_target=$2; shift ;;
        --target) driver_host=$2; shift ;;
    esac
    shift
done
mkdir -p "$driver_target/$driver_host/debug"
cp "$(command -v ci-bootstrap)" "$driver_target/$driver_host/debug/ci-bootstrap"
"#,
        )?;
        write_executable(
            &self.fake_bin.join("ci-bootstrap"),
            r#"#!/bin/sh
set -eu
{
    printf 'arg=<%s>\n' "$@"
    printf 'target=<%s>\nsocket=<%s>\ngithub=<%s>\ngitlab=<%s>\n' "$CARGO_TARGET_DIR" "$KACHE_SOCKET_PATH" "$GITHUB_ACTIONS" "$GITLAB_CI"
    printf 'runtime=<%s>\ntimeout=<%s>\nprefetch=<%s>\n' "$KACHE_RUNTIME_DIR" "$KACHE_DAEMON_IDLE_TIMEOUT" "$KACHE_PREFETCH_ENABLED"
    cat
} > "$SELF_CACHE_OPERATION_LOG"
exit "$SELF_CACHE_OPERATION_STATUS"
"#,
        )
    }

    fn fake_path(&self) -> Result<std::ffi::OsString> {
        let mut paths = vec![self.fake_bin.clone()];
        if let Some(path) = env::var_os("PATH") {
            paths.extend(env::split_paths(&path));
        }
        env::join_paths(paths).context("construct fixture PATH")
    }

    fn generation_count(&self) -> Result<usize> {
        let cache = self.root.join(".git/xtask-cache");
        Ok(fs::read_dir(cache)?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("generation-"))
            })
            .count())
    }

    fn use_linked_git_dir(&self, git_dir: &Path) -> Result<()> {
        fs::remove_dir_all(self.root.join(".git"))?;
        fs::create_dir_all(git_dir)?;
        fs::write(
            self.root.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )?;
        Ok(())
    }

    fn assert_no_tool_process(&self) {
        assert!(!self.cargo_log.exists(), "self-cache invoked Cargo");
        assert!(!self.git_log.exists(), "self-cache invoked Git");
    }
}

#[test]
fn fixture_metadata_does_not_inherit_compiler_wrappers() -> Result<()> {
    const CHILD: &str = "SELF_CACHE_FIXTURE_WRAPPER_CHILD";
    if env::var_os(CHILD).is_some() {
        let fixture = Fixture::new()?;
        assert_success(&fixture.bootstrap()?);
        let refresh = fixture.cached(&["self-cache", "refresh", "--force"])?;
        assert!(!refresh.status.success());
        assert_eq!(
            fs::read_to_string(&fixture.cargo_log)?,
            cargo_build_log(&fs::canonicalize(&fixture.root)?, &fixture.target)
        );
        return Ok(());
    }

    let temp = tempfile::tempdir()?;
    let wrapper = temp.path().join("compiler-wrapper");
    let log = temp.path().join("wrapper.log");
    write_executable(
        &wrapper,
        "#!/bin/sh\nprintf 'unexpected inherited compiler wrapper\\n' > \"$SELF_CACHE_WRAPPER_LOG\"\nexit 91\n",
    )?;
    for variable in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
        let output = Command::new(env::current_exe()?)
            .args([
                "--exact",
                stringify!(fixture_metadata_does_not_inherit_compiler_wrappers),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SELF_CACHE_WRAPPER_LOG", &log)
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env(variable, &wrapper)
            .output()?;
        assert_success(&output);
        assert!(!log.exists(), "fixture invoked inherited {variable}");
    }
    Ok(())
}

#[test]
fn source_discovery_keeps_compiler_wrappers_for_builds_only() -> Result<()> {
    for variable in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
        let fixture = Fixture::new()?;
        let wrapper = fixture.fake_bin.join("compiler-wrapper");
        let log = fixture.root.join("metadata-wrapper.log");
        let build_log = fixture.root.join("build-wrappers.log");
        write_executable(
            &wrapper,
            "#!/bin/sh\nprintf 'metadata invoked compiler wrapper\n' > \"$SELF_CACHE_WRAPPER_LOG\"\nexit 91\n",
        )?;
        write_executable(
            &fixture.bootstrap_cargo,
            r#"#!/bin/sh
set -eu
printf '%s\n' "${RUSTC_WRAPPER-}" "${RUSTC_WORKSPACE_WRAPPER-}" > "$SELF_CACHE_BUILD_WRAPPERS"
printf '%s\n' "$SELF_CACHE_BOOTSTRAP_ARTIFACT"
"#,
        )?;
        let output = fixture
            .bootstrap_command()
            .env(variable, &wrapper)
            .env("SELF_CACHE_WRAPPER_LOG", &log)
            .env("SELF_CACHE_BUILD_WRAPPERS", &build_log)
            .output()?;
        assert_success(&output);
        assert!(!log.exists(), "source discovery invoked {variable}");
        let expected = if variable == "RUSTC_WRAPPER" {
            format!("{}\n\n", wrapper.display())
        } else {
            format!("\n{}\n", wrapper.display())
        };
        assert_eq!(fs::read_to_string(build_log)?, expected);
    }
    Ok(())
}

/// A command whose stdout is its answer keeps it clean while it waits: the
/// wait is announced on stderr.
#[test]
fn a_waiting_command_announces_on_stderr_and_keeps_stdout_for_its_answer() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.active_generation()?.join("lease.lock"))?;
    let cleanup = FileLock::try_exclusive(lease)
        .ok()
        .context("the generation lease is free before the command starts")?;
    let mut child = fixture
        .cached_command(
            &fixture.root,
            &["self-cache", "status"],
            Some(&fixture.target),
        )?
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let lines = stream_lines(&mut child)?;

    let (stream, waiting) = lines_until(&lines, "waiting for self-cache generation")?;
    assert_eq!(stream, Stream::Stderr, "{waiting}");
    drop(cleanup);
    let rest = lines.iter().collect::<Vec<_>>();
    assert!(child.wait()?.success());

    let answer = rest
        .iter()
        .filter(|(stream, _)| *stream == Stream::Stdout)
        .map(|(_, line)| line.as_str())
        .collect::<Vec<_>>();
    assert_eq!(answer, ["current"]);
    assert!(
        rest.iter().any(|(stream, line)| *stream == Stream::Stderr
            && line.contains("took self-cache generation")),
        "{rest:?}"
    );
    Ok(())
}

#[test]
fn warm_probe_and_status_are_cargo_and_git_free() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let binary = fixture.active_binary()?;

    let probe = fixture.cached(&["self-cache", "probe"])?;
    let status = fixture.cached(&["self-cache", "status"])?;

    assert_success(&probe);
    assert_success(&status);
    assert_eq!(probe.stdout, format!("{}\n", binary.display()).as_bytes());
    assert_eq!(status.stdout, b"current\n");
    fixture.assert_no_tool_process();
    Ok(())
}

#[test]
fn warm_public_just_runner_and_hook_are_cargo_and_git_free() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);

    let help = fixture.just(&fixture.root, &["tooling", "xtask", "--help"], None)?;
    assert_success(&help);
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: xtask"));

    write_config(&fixture.root, true)?;
    let payload = br#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"cargo test"}}"#;
    let direct = fixture.cached_with_input(&["agent-hook"], payload)?;
    assert_success(&direct);
    assert!(
        String::from_utf8_lossy(&direct.stdout).contains("\"permissionDecision\":\"deny\""),
        "unexpected direct hook output: stdout={} stderr={}",
        String::from_utf8_lossy(&direct.stdout),
        String::from_utf8_lossy(&direct.stderr)
    );
    let hook = fixture.just(&fixture.root, &["_agent-hook"], Some(payload))?;
    assert_success(&hook);
    assert!(
        String::from_utf8_lossy(&hook.stdout).contains("\"permissionDecision\":\"deny\""),
        "unexpected hook output: stdout={} stderr={}",
        String::from_utf8_lossy(&hook.stdout),
        String::from_utf8_lossy(&hook.stderr)
    );
    fixture.assert_no_tool_process();
    Ok(())
}

/// On CI, the executor names where xtask builds, and jobs hold that directory
/// while running. It sits in the runner's build root, where eviction would
/// drop it. Holding marks it used now for eviction ordering. The wrapper
/// ignores the lane build directory; leasing that alias would replace it with
/// a directory.
#[test]
fn ci_public_just_runner_holds_the_xtask_build_before_xtask() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install_fake_transport()?;
    let builds = fixture._temp.path().join("builds");
    let xtask = builds.join("xtask");
    let alias = builds.join("build");
    let lease_path = xtask.join(".kithara-job-lease");
    fs::create_dir_all(&xtask)?;
    let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    fs::File::create(&lease_path)?.set_modified(long_ago)?;
    let ready = fixture._temp.path().join("ready");
    let release = fixture._temp.path().join("release");
    let mut command = fixture.just_command(&fixture.root, &["_xtask", "lease-check"])?;
    command
        .env("CI", "true")
        .env("CI_JOB_ID", "lease-test")
        .env("KITHARA_XTASK_TARGET", &xtask)
        .env("CARGO_TARGET_DIR", &alias)
        .env("SELF_CACHE_READY", &ready)
        .env("SELF_CACHE_RELEASE", &release)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    wait_for_file(&ready, &mut child)?;
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lease_path)?;
    let heartbeat = xtask.join(".kithara-job-heartbeat");

    assert!(FileLock::try_exclusive(lease).is_err());
    assert!(heartbeat.is_file());
    assert!(
        fs::metadata(&lease_path)?.modified()? > long_ago,
        "taking the lease marks the xtask build used"
    );
    assert!(
        !alias.exists(),
        "the wrapper made a directory where the alias belongs"
    );

    fs::write(release, [])?;
    assert_success(&child.wait_with_output()?);
    assert!(!heartbeat.exists());
    Ok(())
}

/// The host's cache cleanup holds a build's lease exclusively while it
/// decides whether to evict. A job arriving then says so instead of sitting
/// silent, and starts its command only once it holds the lease.
#[test]
fn ci_public_just_runner_announces_a_wait_for_the_build_target_lease() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install_fake_transport()?;
    let ready = fixture._temp.path().join("ready");
    let release = fixture._temp.path().join("release");
    let xtask = fixture._temp.path().join("builds/xtask");
    fs::create_dir_all(&xtask)?;
    let cleanup = FileLock::try_exclusive(fs::File::create(xtask.join(".kithara-job-lease"))?)
        .ok()
        .context("the build target lease is free before the job starts")?;
    let mut command = fixture.just_command(&fixture.root, &["_xtask", "lease-check"])?;
    command
        .env("CI", "true")
        .env("CI_JOB_ID", "lease-test")
        .env("KITHARA_XTASK_TARGET", &xtask)
        .env("SELF_CACHE_READY", &ready)
        .env("SELF_CACHE_RELEASE", &release)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let lines = stream_lines(&mut child)?;

    let (stream, waiting) = lines_until(&lines, "waiting for the CI build target lease")?;
    assert_eq!(stream, Stream::Stderr, "{waiting}");
    assert!(
        !ready.exists(),
        "the command ran before the lease was taken"
    );
    drop(cleanup);
    let (stream, took) = lines_until(&lines, "took the CI build target lease")?;
    assert_eq!(stream, Stream::Stderr, "{took}");
    wait_for_file(&ready, &mut child)?;
    fs::write(&release, [])?;
    assert!(child.wait()?.success());
    Ok(())
}

/// Eviction moves a build away before releasing its lease. A waiting job then
/// locks a gone directory, so it holds the directory standing at the path
/// instead.
#[test]
fn ci_public_just_runner_holds_the_xtask_build_an_eviction_moved_away() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install_fake_transport()?;
    let ready = fixture._temp.path().join("ready");
    let release = fixture._temp.path().join("release");
    let builds = fixture._temp.path().join("builds");
    let xtask = builds.join("xtask");
    fs::create_dir_all(&xtask)?;
    let eviction = FileLock::try_exclusive(fs::File::create(xtask.join(".kithara-job-lease"))?)
        .ok()
        .context("the build target lease is free before the job starts")?;
    let mut command = fixture.just_command(&fixture.root, &["_xtask", "lease-check"])?;
    command
        .env("CI", "true")
        .env("CI_JOB_ID", "lease-test")
        .env("KITHARA_XTASK_TARGET", &xtask)
        .env("SELF_CACHE_READY", &ready)
        .env("SELF_CACHE_RELEASE", &release)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let lines = stream_lines(&mut child)?;
    lines_until(&lines, "waiting for the CI build target lease")?;

    fs::rename(&xtask, builds.join(".evicting-xtask"))?;
    drop(eviction);
    wait_for_file(&ready, &mut child)?;
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(xtask.join(".kithara-job-lease"))?;

    assert!(
        FileLock::try_exclusive(lease).is_err(),
        "the job holds the directory standing at the path"
    );
    fs::write(&release, [])?;
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn ci_bootstrap_builds_where_the_executor_names() -> Result<()> {
    let fixture = Fixture::new()?;
    let xtask = fixture._temp.path().join("builds/xtask");
    let toolchain_log = fixture._temp.path().join("toolchain.log");
    let pins: toml::Value = toml::from_str(&fs::read_to_string(
        fixture.root.join(".config/ci-pins.toml"),
    )?)?;
    let stable = pins["stable_toolchain"].as_str().context("stable pin")?;
    let nightly = pins["nightly_toolchain"].as_str().context("nightly pin")?;
    let output = fixture
        .just_command(&fixture.root, &["_xtask-bootstrap", "--force"])?
        .env("CI", "true")
        .env("KITHARA_XTASK_TARGET", &xtask)
        .env("RUSTUP_TOOLCHAIN", stable)
        .env("SELF_CACHE_TOOLCHAIN_LOG", &toolchain_log)
        .output()?;

    assert_eq!(output.status.code(), Some(97));
    assert!(
        fs::read_to_string(&fixture.cargo_log)?.contains(&format!("target={}\n", xtask.display()))
    );
    assert_eq!(
        fs::read_to_string(toolchain_log)?
            .lines()
            .collect::<Vec<_>>(),
        [nightly, nightly]
    );
    Ok(())
}

#[test]
fn bootstrap_callers_preserve_launcher_inputs_and_failed_builds() -> Result<()> {
    for (recipe, operation_status) in [("_xtask", 0), ("_xtask-bootstrap", 97)] {
        let fixture = Fixture::new()?;
        fixture.observe_bootstrap_launcher()?;
        let bootstrap = fixture._temp.path().join("bootstrap cache");
        let inherited_target = fixture._temp.path().join("inherited target");
        let xtask = fixture._temp.path().join("xtask target");
        let build_log = fixture._temp.path().join("build.log");
        let operation_log = fixture._temp.path().join("operation.log");
        let host_log = fixture._temp.path().join("host.log");
        let pins: toml::Value = toml::from_str(&fs::read_to_string(
            fixture.root.join(".config/ci-pins.toml"),
        )?)?;
        let nightly = pins["nightly_toolchain"].as_str().context("nightly pin")?;
        let target = if recipe == "_xtask" {
            &inherited_target
        } else {
            &xtask
        };
        let manifest_root = fs::canonicalize(&fixture.root)?;
        let mut runtimes = Vec::new();
        for build_status in [0, 0, 43] {
            let mut command =
                fixture.just_command(&fixture.root, &[recipe, "with spaces", "", "*"])?;
            command
                .env("KITHARA_XTASK_TARGET", &xtask)
                .env("KITHARA_BOOTSTRAP_TARGET", &bootstrap)
                .env("CARGO_TARGET_DIR", &inherited_target)
                .env("GITHUB_ACTIONS", "true")
                .env("GITLAB_CI", "true")
                .env("KACHE_SOCKET_PATH", "inherited-socket")
                .env("KACHE_RUNTIME_DIR", "inherited-runtime")
                .env("KACHE_DAEMON_IDLE_TIMEOUT", "999")
                .env("KACHE_PREFETCH_ENABLED", "true")
                .env("SELF_CACHE_HOST_LOG", &host_log)
                .env("SELF_CACHE_BUILD_LOG", &build_log)
                .env("SELF_CACHE_OPERATION_LOG", &operation_log)
                .env("SELF_CACHE_BUILD_STATUS", build_status.to_string())
                .env("SELF_CACHE_OPERATION_STATUS", operation_status.to_string())
                .env("TMPDIR", fixture._temp.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command.spawn()?;
            let mut stdin = child.stdin.take().context("launcher stdin is piped")?;
            accept_a_refused_payload(stdin.write_all(b"launcher input\n"))?;
            drop(stdin);
            let output = child.wait_with_output()?;
            assert_eq!(
                output.status.code(),
                Some(if build_status == 0 {
                    operation_status
                } else {
                    build_status
                }),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(&host_log)?,
                format!("{nightly}:--print host-tuple\n")
            );
            let build = fs::read_to_string(&build_log)?;
            let runtime = build
                .lines()
                .find_map(|line| {
                    line.strip_prefix("runtime=<")
                        .and_then(|value| value.strip_suffix('>'))
                })
                .context("build runtime was recorded")?;
            assert!(Path::new(runtime).is_dir());
            assert!(!runtimes.iter().any(|previous| previous == runtime));
            assert_eq!(
                build,
                format!(
                    "arg=<build>\narg=<--quiet>\narg=<--locked>\narg=<--manifest-path>\narg=<{}/Cargo.toml>\narg=<--target-dir>\narg=<{}>\narg=<--target>\narg=<fixture-host>\narg=<-p>\narg=<xtask>\narg=<--no-default-features>\narg=<--bin>\narg=<ci-bootstrap>\ntarget=<{}>\nsocket=<unset>\ngithub=<>\ngitlab=<>\nruntime=<{runtime}>\ntimeout=<180>\nprefetch=<false>\ntoolchain=<{nightly}>\n",
                    manifest_root.display(),
                    bootstrap.display(),
                    target.display()
                )
            );
            if build_status == 0 {
                let tail = if recipe == "_xtask" {
                    format!(
                        "arg=<lease>\narg=<{}>\narg=<bootstrap>\narg=<just>\narg=<_xtask-unleased>\n",
                        xtask.display()
                    )
                } else {
                    format!(
                        "arg=<cache>\narg=<bootstrap>\narg=<cargo>\narg=<run>\narg=<--locked>\narg=<--manifest-path>\narg=<{}/Cargo.toml>\narg=<-p>\narg=<xtask>\narg=<--bin>\narg=<xtask>\narg=<-->\narg=<self-cache>\narg=<bootstrap>\n",
                        manifest_root.display()
                    )
                };
                assert_eq!(
                    fs::read_to_string(&operation_log)?,
                    format!(
                        "arg=<--bootstrap-runtime>\narg=<{runtime}>\n{tail}arg=<with spaces>\narg=<>\narg=<*>\ntarget=<{}>\nsocket=<inherited-socket>\ngithub=<true>\ngitlab=<true>\nruntime=<inherited-runtime>\ntimeout=<999>\nprefetch=<true>\nlauncher input\n",
                        target.display()
                    )
                );
                fs::remove_file(&operation_log)?;
            } else {
                assert!(
                    !operation_log.exists(),
                    "failed build must not launch an operation or its child"
                );
            }
            runtimes.push(runtime.to_owned());
            fs::remove_file(&build_log)?;
        }
    }
    Ok(())
}

#[test]
fn ci_lease_driver_builds_in_its_executor_owned_cache() -> Result<()> {
    let host = Command::new("rustc")
        .args(["--print", "host-tuple"])
        .output()?;
    assert_success(&host);
    let host = String::from_utf8(host.stdout)?;
    for (args, expected) in [
        (&["_xtask", "exit-status", "0"][..], 0),
        (&["_xtask-bootstrap", "--force"][..], 97),
    ] {
        let fixture = Fixture::new()?;
        fixture.install_fake_transport()?;
        let xtask = fixture._temp.path().join("builds/xtask");
        let bootstrap = fixture._temp.path().join("builds/bootstrap cache");
        let output = fixture
            .just_command(&fixture.root, args)?
            .env("CI", "true")
            .env("KITHARA_XTASK_TARGET", &xtask)
            .env("KITHARA_BOOTSTRAP_TARGET", &bootstrap)
            .output()?;

        assert_eq!(output.status.code(), Some(expected));
        assert!(
            bootstrap
                .join(host.trim())
                .join("debug/ci-bootstrap")
                .is_file()
        );
        assert!(!fixture.root.join(".ci-bootstrap").exists());
    }
    Ok(())
}

#[test]
fn cached_just_transport_preserves_arguments_stdin_and_exit_codes() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install_fake_transport()?;

    let output = fixture.just(
        &fixture.root,
        &[
            "_xtask-cached",
            "strict",
            "record",
            "",
            "two words",
            "*",
            "; echo injected",
            "'quoted'",
        ],
        Some(b"payload\n"),
    )?;
    assert_success(&output);
    assert_eq!(
        output.stdout,
        b"arg=<>\narg=<two words>\narg=<*>\narg=<; echo injected>\narg=<'quoted'>\nstdin=<payload>\n"
    );

    for code in [42, 126, 127] {
        let code = code.to_string();
        let output = fixture.just(
            &fixture.root,
            &["_xtask-cached", "strict", "exit-status", &code],
            None,
        )?;
        assert_eq!(output.status.code(), Some(code.parse()?));
    }
    for code in [126, 127] {
        let code = code.to_string();
        let output = fixture.just(
            &fixture.root,
            &["_xtask-cached", "optional", "exit-status", &code],
            None,
        )?;
        assert_eq!(output.status.code(), Some(code.parse()?));
    }
    let terminated = fixture.just(
        &fixture.root,
        &["_xtask-cached", "optional", "terminate"],
        None,
    )?;
    assert_eq!(terminated.status.code(), Some(128 + Signal::SIGTERM as i32));
    fixture.assert_no_tool_process();
    Ok(())
}

#[test]
fn drive_rooted_windows_transport_uses_the_executable_suffix() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install_fake_transport()?;
    write_executable(
        &fixture.fake_bin.join("uname"),
        "#!/bin/sh\nset -eu\nprintf 'MINGW64_NT-10.0\\n'\n",
    )?;
    let original = fixture.root.join(".git/xtask-cache/generation-fake");
    let generation = fixture.root.join(r"C:\cache\generation-fake");
    fs::rename(original, &generation)?;
    fs::rename(generation.join("xtask"), generation.join("xtask.exe"))?;
    fs::write(locator(&fixture.root)?, "C:\\cache\\generation-fake\n")?;

    let output = fixture.transport(&fixture.root)?;

    assert_success(&output);
    fixture.assert_no_tool_process();
    Ok(())
}

#[test]
fn optional_transport_fails_open_before_policy_starts() -> Result<()> {
    let fixture = Fixture::new()?;

    let missing = fixture.just(&fixture.root, &["_agent-hook"], Some(b"ignored"))?;

    assert_success(&missing);
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("cached xtask transport is unavailable"),
        "unexpected optional output: stdout={} stderr={}",
        String::from_utf8_lossy(&missing.stdout),
        String::from_utf8_lossy(&missing.stderr)
    );
    fixture.assert_no_tool_process();
    Ok(())
}

/// A generation compiled against an older config schema fails before reading
/// any hook route. Because the hook is non-blocking, unguarded failure spams
/// every tool call. The guard must reach the transport branch built for this
/// case.
#[test]
fn the_optional_transport_refuses_a_config_it_cannot_read() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    fs::write(
        fixture.root.join(".config/xtask.toml"),
        "this is not valid TOML\n",
    )?;

    let hook = fixture.just(&fixture.root, &["_agent-hook"], Some(b"ignored"))?;

    assert_success(&hook);
    assert!(
        String::from_utf8_lossy(&hook.stderr).contains("cached xtask transport is unavailable"),
        "unexpected hook output: stdout={} stderr={}",
        String::from_utf8_lossy(&hook.stdout),
        String::from_utf8_lossy(&hook.stderr)
    );
    fixture.assert_no_tool_process();
    Ok(())
}

#[test]
fn source_changes_stale_but_hook_routes_do_not() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    write_config(&fixture.root, true)?;

    let route_only = fixture.cached(&["self-cache", "status"])?;
    assert_success(&route_only);
    assert_eq!(route_only.stdout, b"current\n");

    fs::write(
        fixture.root.join("xtask/src/main.rs"),
        "fn main() { changed(); }\n",
    )?;
    let source = fixture.cached(&["self-cache", "status"])?;
    assert_success(&source);
    assert_eq!(source.stdout, b"stale\n");

    let payload = br#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"cargo test"}}"#;
    let hook = fixture.just(&fixture.root, &["_agent-hook"], Some(payload))?;
    assert_success(&hook);
    assert!(
        String::from_utf8_lossy(&hook.stdout).contains("\"permissionDecision\":\"deny\""),
        "unexpected stale hook output: stdout={} stderr={}",
        String::from_utf8_lossy(&hook.stdout),
        String::from_utf8_lossy(&hook.stderr)
    );
    fixture.assert_no_tool_process();
    Ok(())
}

#[test]
fn foreign_schema_drift_does_not_wedge_the_cached_transport() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let config = fixture.root.join(".config/xtask.toml");
    let drifted = format!(
        "{}\n[ext.apple]\nfield_from_a_later_schema = true\n",
        fs::read_to_string(&config)?
    );
    fs::write(&config, drifted)?;

    let status = fixture.cached(&["self-cache", "status"])?;
    assert_success(&status);
    assert_eq!(status.stdout, b"current\n");

    let warm = fixture.just(&fixture.root, &["tooling", "xtask", "--help"], None)?;
    assert_success(&warm);
    fixture.assert_no_tool_process();
    Ok(())
}

#[test]
fn linked_worktrees_publish_distinct_caches() -> Result<()> {
    let common = tempfile::tempdir()?;
    let first = Fixture::new()?;
    let second = Fixture::new()?;
    let worktrees = common.path().join("common.git/worktrees");
    let first_git = worktrees.join("first");
    let second_git = worktrees.join("second");
    first.use_linked_git_dir(&first_git)?;
    second.use_linked_git_dir(&second_git)?;

    assert_success(&first.bootstrap()?);
    assert_success(&second.bootstrap()?);

    let first_generation = first.active_generation()?;
    let second_generation = second.active_generation()?;
    let first_cache = fs::canonicalize(first_git)?.join("xtask-cache");
    let second_cache = fs::canonicalize(second_git)?.join("xtask-cache");
    assert_eq!(first_generation.parent(), Some(first_cache.as_path()));
    assert_eq!(second_generation.parent(), Some(second_cache.as_path()));
    assert_ne!(first_generation, second_generation);
    assert_success(&first.transport(&first.root)?);
    assert_success(&second.transport(&second.root)?);
    first.assert_no_tool_process();
    second.assert_no_tool_process();
    Ok(())
}

#[test]
fn public_status_errors_do_not_start_cargo() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    fs::write(
        fixture.root.join(".config/xtask.toml"),
        "this is not valid TOML\n",
    )?;

    let output = fixture.just(&fixture.root, &["tooling", "xtask", "--help"], None)?;

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("parse"),
        "unexpected status error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fixture.assert_no_tool_process();
    Ok(())
}

#[test]
fn a_stale_cache_with_an_incompatible_refresh_bootstraps_from_source() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let before = fixture.active_generation()?;
    write_executable(
        &fixture.active_binary()?,
        r#"#!/bin/sh
case "$1 $2" in
  'self-cache probe') exit 0 ;;
  'self-cache status') printf 'stale\n' ;;
  'self-cache refresh') printf 'incompatible refresh config\n' >&2; exit 92 ;;
  *) exit 2 ;;
esac
"#,
    )?;
    fs::write(
        fixture.root.join("xtask/src/main.rs"),
        "fn main() { changed(); }\n",
    )?;
    fixture.install_outer_bootstrap_cargo()?;
    let current = fs::read_to_string(&fixture.justfile)?;
    fs::write(
        &fixture.justfile,
        current.replace(
            "stale) exec just _xtask-refresh stale </dev/null ;;",
            "stale) ;;",
        ),
    )?;
    let before_fix = fixture.just(&fixture.root, &["_xtask-ready"], None)?;
    assert!(!before_fix.status.success());
    assert!(String::from_utf8_lossy(&before_fix.stderr).contains("incompatible refresh config"));
    fs::write(&fixture.justfile, current)?;

    let output = fixture.just(&fixture.root, &["_xtask-ready"], None)?;

    assert_success(&output);
    assert_ne!(fixture.active_generation()?, before);
    assert_success(&fixture.cached(&["self-cache", "status"])?);
    Ok(())
}

#[test]
fn legacy_status_errors_are_rechecked_by_the_refresh_owner() -> Result<()> {
    for valid_config in [true, false] {
        let fixture = Fixture::new()?;
        assert_success(&fixture.bootstrap()?);
        let before = fixture.active_generation()?;
        write_executable(
            &fixture.active_binary()?,
            r#"#!/bin/sh
set -eu
case "$1 $2" in
  'self-cache probe') exit 0 ;;
  'self-cache status') printf 'legacy cache input was removed\n' >&2; exit 1 ;;
  'self-cache refresh') exec "$SELF_CACHE_TEST_XTASK" "$@" ;;
  *) exit 2 ;;
esac
"#,
        )?;
        fs::write(
            fixture.root.join("xtask/src/main.rs"),
            "fn main() { changed(); }\n",
        )?;
        write_executable(
            &fixture.bootstrap_cargo,
            r#"#!/bin/sh
set -eu
case "$*" in
  *'-p xtask --no-default-features --bin ci-bootstrap'*)
    driver_target=; driver_host=
    while test "$#" -gt 0; do
      case "$1" in
        --target-dir) driver_target=$2; shift ;;
        --target) driver_host=$2; shift ;;
      esac
      shift
    done
    if test -n "${KACHE_RUNTIME_DIR-}"; then mkdir -p "$KACHE_RUNTIME_DIR"; fi
    mkdir -p "$driver_target/$driver_host/debug"
    cp "$(command -v ci-bootstrap)" "$driver_target/$driver_host/debug/ci-bootstrap"
    exit 0
    ;;
esac
printf '%s\n' "$*" >> "$SELF_CACHE_CARGO_LOG"
printf '%s\n' "$SELF_CACHE_BOOTSTRAP_ARTIFACT"
"#,
        )?;
        if !valid_config {
            fs::write(fixture.root.join(".config/xtask.toml"), "invalid TOML\n")?;
        }

        let output = fixture.just(&fixture.root, &["tooling", "xtask", "--help"], None)?;

        if valid_config {
            assert_success(&output);
            assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: xtask"));
            assert_ne!(fixture.active_generation()?, before);
            assert_eq!(fs::read_to_string(&fixture.cargo_log)?.lines().count(), 1);
            let status = fixture.cached(&["self-cache", "status"])?;
            assert_success(&status);
            assert_eq!(status.stdout, b"current\n");
        } else {
            assert!(!output.status.success());
            assert_eq!(fixture.active_generation()?, before);
            fixture.assert_no_tool_process();
        }
    }
    Ok(())
}

#[test]
fn concurrent_public_stale_refreshes_build_once() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    fs::write(
        fixture.root.join("xtask/src/main.rs"),
        "fn main() { changed(); }\n",
    )?;
    write_executable(
        &fixture.bootstrap_cargo,
        r#"#!/bin/sh
set -eu
case "$*" in
  *'-p xtask --no-default-features --bin ci-bootstrap'*)
    driver_target=; driver_host=
    while test "$#" -gt 0; do
      case "$1" in
        --target-dir) driver_target=$2; shift ;;
        --target) driver_host=$2; shift ;;
      esac
      shift
    done
    if test -n "${KACHE_RUNTIME_DIR-}"; then mkdir -p "$KACHE_RUNTIME_DIR"; fi
    mkdir -p "$driver_target/$driver_host/debug"
    cp "$(command -v ci-bootstrap)" "$driver_target/$driver_host/debug/ci-bootstrap"
    exit 0
    ;;
esac
printf '%s\n' "$*" >> "$SELF_CACHE_CARGO_LOG"
printf '%s\n' "$SELF_CACHE_BOOTSTRAP_ARTIFACT"
"#,
    )?;
    let held = FileLock::try_exclusive(
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.root.join(".git/xtask-cache/refresh.lock"))?,
    )
    .map_err(|error| anyhow!("claim fixture refresh lock: {error}"))?;
    let start = || -> Result<_> {
        let mut child = fixture
            .just_command(&fixture.root, &["tooling", "xtask", "--help"])?
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let lines = stream_lines(&mut child)?;
        Ok((child, lines))
    };
    let children = [start()?, start()?];
    for (_, lines) in &children {
        let (stream, waiting) = lines_until(lines, "waiting for self-cache refresh")?;
        assert_eq!(stream, Stream::Stderr, "{waiting}");
    }
    drop(held);
    for (mut child, lines) in children {
        let remaining = lines.iter().collect::<Vec<_>>();
        assert!(child.wait()?.success(), "{remaining:?}");
    }

    assert_eq!(fs::read_to_string(&fixture.cargo_log)?.lines().count(), 1);
    assert_eq!(fixture.generation_count()?, 2);
    assert!(!fixture.git_log.exists());
    Ok(())
}

#[test]
fn a_delayed_stale_observation_does_not_rebuild_a_current_generation() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let old_binary = fixture.active_binary()?;
    let ready = fixture._temp.path().join("observed-stale");
    let release = fixture._temp.path().join("release-stale");
    write_executable(
        &old_binary,
        r#"#!/bin/sh
case "$1 $2" in
  'self-cache probe') exit 0 ;;
  'self-cache status')
    if [ -n "${SELF_CACHE_DELAY_READY-}" ]; then
      : > "$SELF_CACHE_DELAY_READY"
      waited=0
      while [ ! -e "$SELF_CACHE_DELAY_RELEASE" ]; do
        waited=$((waited + 1))
        if [ "$waited" -gt 6000 ]; then
          printf 'delayed stale status release wait expired\n' >&2
          exit 1
        fi
        sleep 0.01
      done
    fi
    printf 'stale\n'
    exit 0
    ;;
esac
exec "$SELF_CACHE_TEST_XTASK" "$@"
"#,
    )?;
    fs::write(
        fixture.root.join("xtask/src/main.rs"),
        "fn main() { changed(); }\n",
    )?;
    write_executable(
        &fixture.bootstrap_cargo,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SELF_CACHE_CARGO_LOG\"\nprintf '%s\\n' \"$SELF_CACHE_BOOTSTRAP_ARTIFACT\"\n",
    )?;
    let child = fixture
        .just_command(&fixture.root, &["_xtask-ready"])?
        .env("SELF_CACHE_DELAY_READY", &ready)
        .env("SELF_CACHE_DELAY_RELEASE", &release)
        .process_group(0)
        .spawn()?;
    let mut delayed = DelayedStatus {
        child,
        release: &release,
        reaped: false,
    };
    let readiness = wait_for_file(&ready, &mut delayed.child);
    delayed.reaped = delayed.child.try_wait()?.is_some();
    readiness?;
    assert_success(&fixture.just(&fixture.root, &["_xtask-ready"], None)?);
    let published = fixture.active_generation()?;
    fs::write(&release, [])?;
    let status = delayed.child.wait()?;
    delayed.reaped = true;
    assert!(status.success(), "delayed status command failed: {status}");
    assert_eq!(fixture.active_generation()?, published);
    assert_eq!(fs::read_to_string(&fixture.cargo_log)?.lines().count(), 1);
    Ok(())
}

struct DelayedStatus<'a> {
    child: Child,
    release: &'a Path,
    reaped: bool,
}

impl Drop for DelayedStatus<'_> {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        let _ = fs::write(self.release, []);
        if let Ok(pid) = i32::try_from(self.child.id()) {
            let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn corrupt_and_cross_worktree_locators_are_rejected() -> Result<()> {
    let first = Fixture::new()?;
    let second = Fixture::new()?;
    assert_success(&first.bootstrap()?);
    assert_success(&second.bootstrap()?);
    fs::write(
        locator(&second.root)?,
        format!("{}\n", first.active_generation()?.display()),
    )?;

    let cross_worktree = second.transport(&second.root)?;
    assert!(!cross_worktree.status.success());

    fs::write(locator(&second.root)?, "relative\n")?;
    let corrupt = second.transport(&second.root)?;
    assert!(!corrupt.status.success());
    first.assert_no_tool_process();
    second.assert_no_tool_process();
    Ok(())
}

#[test]
fn corrupt_executable_is_repaired_by_public_just_runner() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let before = fixture.active_generation()?;
    fs::write(fixture.active_binary()?, b"not an executable format\n")?;
    fixture.install_outer_bootstrap_cargo()?;

    let help = fixture.just(&fixture.root, &["tooling", "xtask", "--help"], None)?;

    assert_success(&help);
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: xtask"));
    assert_ne!(fixture.active_generation()?, before);
    assert!(fixture.cargo_log.exists());
    Ok(())
}

#[test]
fn failed_refresh_preserves_locator_and_uses_canonical_cargo_args() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let locator = locator(&fixture.root)?;
    let before = fs::read(&locator)?;

    let refresh = fixture.cached(&["self-cache", "refresh", "--force"])?;

    assert!(!refresh.status.success());
    assert!(
        String::from_utf8_lossy(&refresh.stderr)
            .contains("compiler-cache diagnostic from the failed build"),
        "failed compilation stdout must remain visible on stderr"
    );
    assert_eq!(fs::read(locator)?, before);
    let canonical_root = fs::canonicalize(&fixture.root)?;
    assert_eq!(
        fs::read_to_string(&fixture.cargo_log)?,
        cargo_build_log(
            &canonical_root,
            &canonical_root.join("target/xtask-self-cache")
        )
    );
    assert!(!fixture.git_log.exists());
    Ok(())
}

#[test]
fn a_named_cargo_target_directory_carries_the_refresh_build() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let elsewhere = fixture.root.join("../shared-target");
    fs::create_dir_all(&elsewhere)?;
    let elsewhere = fs::canonicalize(&elsewhere)?;

    let refresh = fixture.cached_in(
        &fixture.root,
        &["self-cache", "refresh", "--force"],
        Some(&elsewhere),
    )?;

    assert!(!refresh.status.success());
    assert_eq!(
        fs::read_to_string(&fixture.cargo_log)?,
        cargo_build_log(&fs::canonicalize(&fixture.root)?, &elsewhere)
    );
    Ok(())
}

#[test]
fn an_unnamed_cargo_target_directory_builds_inside_the_checkout() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);

    let refresh = fixture.cached_in(&fixture.root, &["self-cache", "refresh", "--force"], None)?;

    assert!(!refresh.status.success());
    let root = fs::canonicalize(&fixture.root)?;
    assert_eq!(
        fs::read_to_string(&fixture.cargo_log)?,
        cargo_build_log(&root, &root.join("target/xtask-self-cache"))
    );
    Ok(())
}

/// A CI job links `target` to the last lane's build. Refreshing a stale
/// self-cache into `target` would pollute that directory. The refresh builds
/// where the bootstrap does.
#[test]
fn a_stale_ci_self_cache_refreshes_where_the_bootstrap_builds() -> Result<()> {
    writeln!(io::stderr(), "self-cache-ci-refresh fixture:start")?;
    let fixture = Fixture::new()?;
    fixture.use_git_checkout()?;
    writeln!(
        io::stderr(),
        "self-cache-ci-refresh bootstrap:start root={} target={}",
        fixture.root.display(),
        fixture.target.display()
    )?;
    let mut bootstrap = fixture
        .bootstrap_command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start self-cache fixture bootstrap")?;
    writeln!(
        io::stderr(),
        "self-cache-ci-refresh bootstrap:spawned pid={}",
        bootstrap.id()
    )?;
    for (stream, line) in stream_lines(&mut bootstrap)? {
        writeln!(
            io::stderr(),
            "self-cache-ci-refresh bootstrap {stream:?}: {line}"
        )?;
    }
    let bootstrap = bootstrap.wait_with_output()?;
    writeln!(
        io::stderr(),
        "self-cache-ci-refresh bootstrap:finished status={}",
        bootstrap.status
    )?;
    assert_success(&bootstrap);
    fs::write(
        fixture.root.join("xtask/src/main.rs"),
        "fn main() { changed(); }\n",
    )?;
    let xtask = fixture._temp.path().join("builds/xtask");

    writeln!(
        io::stderr(),
        "self-cache-ci-refresh ready:start target={}",
        xtask.display()
    )?;
    let mut ready = fixture
        .just_command(&fixture.root, &["_xtask-ready"])?
        .env("CI", "true")
        .env_remove("CARGO_TARGET_DIR")
        .env("KITHARA_XTASK_TARGET", &xtask)
        .env("XTASK_SELF_CACHE_CARGO", fixture.fake_bin.join("cargo"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start stale self-cache ready check")?;
    writeln!(
        io::stderr(),
        "self-cache-ci-refresh ready:spawned pid={}",
        ready.id()
    )?;
    for (stream, line) in stream_lines(&mut ready)? {
        writeln!(
            io::stderr(),
            "self-cache-ci-refresh ready {stream:?}: {line}"
        )?;
    }
    let output = ready.wait_with_output()?;
    writeln!(
        io::stderr(),
        "self-cache-ci-refresh ready:finished status={}",
        output.status
    )?;

    assert!(
        !output.status.success(),
        "the fixture cargo refuses every build"
    );
    assert_eq!(
        fs::read_to_string(&fixture.cargo_log)?,
        format!(
            "{}run --locked --manifest-path {}/Cargo.toml -p xtask --bin xtask -- self-cache bootstrap\ntarget={}\n",
            cargo_build_log(&fs::canonicalize(&fixture.root)?, &xtask),
            fixture.root.display(),
            xtask.display(),
        )
    );
    assert!(xtask.join("sources.tsv").is_file());
    Ok(())
}

#[test]
fn ci_bootstrap_driver_owns_the_target_lease() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install_fake_transport()?;
    let output = fixture
        .just_command(&fixture.root, &["_xtask", "exit-status", "0"])?
        .env("CI", "true")
        .env("CI_JOB_ID", "42")
        .env("KITHARA_XTASK_TARGET", &fixture.target)
        .env_remove("KACHE_RUNTIME_DIR")
        .env("TMPDIR", fixture._temp.path())
        .output()?;
    assert_success(&output);
    assert!(fixture.target.join(".kithara-job-lease").is_file());
    assert!(!fixture.target.join(".kithara-job-heartbeat").exists());
    Ok(())
}

#[test]
fn a_cached_ci_worker_refreshes_a_checkout_without_its_bootstrap_driver() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.use_git_checkout()?;
    assert_success(&fixture.bootstrap()?);
    assert!(!fixture.root.join("xtask/bin/ci-bootstrap.rs").exists());
    fs::write(
        fixture.root.join("xtask/src/main.rs"),
        "fn main() { changed(); }\n",
    )?;
    let output = fixture
        .just_command(&fixture.root, &["_xtask-ready"])?
        .env("CI", "true")
        .env("GITHUB_RUN_ID", "checkout-transition")
        .env("GITHUB_ACTIONS", "true")
        .env_remove("KACHE_RUNTIME_DIR")
        .env("XTASK_SELF_CACHE_CARGO", fixture.fake_bin.join("cargo"))
        .output()?;

    assert!(!output.status.success(), "the fixture Cargo refuses builds");
    assert_eq!(
        fs::read_to_string(&fixture.cargo_log)?,
        format!(
            "{}run --locked --manifest-path {}/Cargo.toml -p xtask --bin xtask -- self-cache bootstrap\ntarget={}\n",
            cargo_build_log(&fs::canonicalize(&fixture.root)?, &fixture.target),
            fixture.root.display(),
            fixture.target.display(),
        )
    );
    assert!(fixture.target.join("sources.tsv").is_file());
    Ok(())
}

/// Outside CI the refresh builds where `_xtask-bootstrap` does, not in a
/// build directory the caller happened to export.
#[test]
fn a_local_refresh_builds_where_the_local_bootstrap_does() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install_fake_transport()?;
    let lane = fixture._temp.path().join("lane");

    let output = fixture
        .just_command(&fixture.root, &["_xtask-refresh"])?
        .env("CARGO_TARGET_DIR", &lane)
        .output()?;

    assert_success(&output);
    let log = fs::read_to_string(&fixture.cargo_log)?;
    let target = PathBuf::from(
        log.trim()
            .strip_prefix("target=")
            .context("the refresh logged its target")?,
    );
    assert!(target.ends_with("target/xtask-self-cache"), "{log}");
    assert_eq!(
        fs::canonicalize(
            target
                .parent()
                .and_then(Path::parent)
                .context("the target has a workspace root")?
        )?,
        fs::canonicalize(&fixture.root)?
    );
    Ok(())
}

#[test]
fn concurrent_cold_bootstraps_publish_one_generation() -> Result<()> {
    let fixture = Arc::new(Fixture::new()?);
    let barrier = Arc::new(Barrier::new(9));
    let handles = (0..8)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let fixture = Arc::clone(&fixture);
            thread::spawn(move || {
                barrier.wait();
                fixture.bootstrap()
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    for handle in handles {
        let output = handle
            .join()
            .map_err(|_| anyhow!("bootstrap thread panicked"))??;
        assert_success(&output);
    }

    assert_eq!(fixture.generation_count()?, 1);
    Ok(())
}

#[test]
fn killed_refresh_parent_does_not_leave_builder_descendants() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_success(&fixture.bootstrap()?);
    let before = fs::read(locator(&fixture.root)?)?;
    let cargo_pid = fixture.root.join("cargo.pid");
    let descendant_pid = fixture.root.join("descendant.pid");
    let worker_pid = fixture.root.join("worker.pid");
    write_executable(
        &fixture.fake_bin.join("cargo"),
        r#"#!/bin/sh
set -eu
trap 'exit 0' TERM
publish_pid() {
    printf '%s\n' "$1" > "$2.pending"
    mv "$2.pending" "$2"
}
publish_pid "$PPID" "$SELF_CACHE_WORKER_PID"
publish_pid "$$" "$SELF_CACHE_CARGO_PID"
sh -c 'trap "" TERM; while :; do sleep 300; done' &
descendant=$!
publish_pid "$descendant" "$SELF_CACHE_DESCENDANT_PID"
wait "$descendant"
"#,
    )?;
    let mut command = fixture.cached_command(
        &fixture.root,
        &["self-cache", "refresh", "--force"],
        Some(&fixture.target),
    )?;
    command
        .env("SELF_CACHE_CARGO_PID", &cargo_pid)
        .env("SELF_CACHE_DESCENDANT_PID", &descendant_pid)
        .env("SELF_CACHE_WORKER_PID", &worker_pid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut refresh = command.spawn()?;
    wait_for_file(&cargo_pid, &mut refresh)?;
    wait_for_file(&descendant_pid, &mut refresh)?;
    wait_for_file(&worker_pid, &mut refresh)?;
    let cargo = read_pid(&cargo_pid)?;
    let descendant = read_pid(&descendant_pid)?;
    let worker = read_pid(&worker_pid)?;

    refresh.kill()?;
    refresh.wait()?;

    wait_for_exit(cargo)?;
    wait_for_exit(descendant)?;
    wait_for_exit(worker)?;
    assert_eq!(fs::read(locator(&fixture.root)?)?, before);
    Ok(())
}

/// The Git directory a checkout uses, spelled as a directory or, for a linked
/// worktree, named by the `.git` file.
fn git_dir(root: &Path) -> Result<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    let body = fs::read_to_string(&dot_git)?;
    let named = body
        .trim()
        .strip_prefix("gitdir: ")
        .context("fixture .git file has no gitdir")?;
    Ok(PathBuf::from(named))
}

/// Where the pointer to the active generation lives, beside the generations
/// themselves rather than in the working tree the runner cleans.
fn locator(root: &Path) -> Result<PathBuf> {
    Ok(git_dir(root)?.join("xtask-cache/active"))
}

fn write_config(root: &Path, with_route: bool) -> Result<()> {
    let route = if with_route {
        r#"
[ext.agent_hook]
destructive_git_override_env = "OVERRIDE"

[[ext.agent_hook.routes]]
event = "pre-tool-use"
tool_kind = "shell"
handler = "command-guard"
"#
    } else {
        ""
    };
    fs::write(
        root.join(".config/xtask.toml"),
        format!(
            "[project]\nname = \"fixture\"\n\n[ext.xtask.cache]\nextra_inputs = []\nkeep_generations = 2\ngeneration_grace_secs = 3600\n{route}"
        ),
    )?;
    Ok(())
}

fn cargo_build_log(root: &Path, target: &Path) -> String {
    format!(
        "run --locked --manifest-path {}/Cargo.toml -p xtask --bin xtask -- self-cache artifact\ntarget={}\n",
        root.display(),
        target.display()
    )
}

fn write_executable(path: &Path, body: &str) -> Result<()> {
    fs::write(path, body)?;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

// A transport that is unavailable refuses before it reads the payload, so the
// read end can already be closed when the write lands. Who wins that race
// decides nothing: the exit status and the stderr each caller asserts on still
// have to say why. Failing the write instead would make the test's verdict
// depend on scheduling.
fn accept_a_refused_payload(written: io::Result<()>) -> Result<()> {
    match written {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => {
            Err(error).context("write the transport payload")
        }
        _ => Ok(()),
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stream {
    Stdout,
    Stderr,
}

/// Every line the child prints, tagged with the stream it came on, until
/// both streams close.
fn stream_lines(child: &mut Child) -> Result<mpsc::Receiver<(Stream, String)>> {
    let (sender, receiver) = mpsc::channel();
    forward(
        child.stdout.take().context("child stdout is not piped")?,
        Stream::Stdout,
        sender.clone(),
    );
    forward(
        child.stderr.take().context("child stderr is not piped")?,
        Stream::Stderr,
        sender,
    );
    Ok(receiver)
}

fn forward<R: Read + Send + 'static>(
    reader: R,
    stream: Stream,
    sender: mpsc::Sender<(Stream, String)>,
) {
    thread::spawn(move || {
        for line in BufReader::new(reader)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if sender.send((stream, line)).is_err() {
                break;
            }
        }
    });
}

/// The first line containing `needle`. The condition is the child's output,
/// not the clock: an error means the child closed both streams first.
fn lines_until(lines: &mpsc::Receiver<(Stream, String)>, needle: &str) -> Result<(Stream, String)> {
    lines
        .iter()
        .find(|(_, line)| line.contains(needle))
        .with_context(|| format!("the child closed its output without printing `{needle}`"))
}

/// Waits for `path` while `process` is still alive.
///
/// The condition is the process, not the clock. Spawning `just` compiles the
/// lease helper with `rustc` first. A wall-clock deadline measures host load,
/// not runner health, timing out during compilation. Exiting without the file
/// is the real defect, reported with its exit status.
fn wait_for_file(path: &Path, process: &mut Child) -> Result<()> {
    while !path.is_file() {
        if let Some(status) = process.try_wait()? {
            return Err(anyhow!(
                "the supervised process exited ({status}) without producing {}",
                path.display()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn read_pid(path: &Path) -> Result<i32> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .with_context(|| format!("parse process id from {}", path.display()))
}

fn wait_for_exit(process: i32) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match kill(Pid::from_raw(process), None) {
            Err(Errno::ESRCH) => return Ok(()),
            Ok(()) | Err(Errno::EPERM) => {}
            Err(error) => return Err(error).context("probe supervised process"),
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("supervised process {process} did not exit"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}
