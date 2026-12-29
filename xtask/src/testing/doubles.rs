//! Test doubles for the external programs `xtask` spawns.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Installs `fake-tool` at `bin/<role>` from the active Cargo profile dir.
pub(crate) fn install_double(bin: &Path, role: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("current test executable");
    let source = kithara_devtools::cargo::profile_dir(&exe)
        .expect("the test binary lives under a Cargo profile directory")
        .join(format!("fake-tool{}", std::env::consts::EXE_SUFFIX));
    assert!(
        source.is_file(),
        "build the fake tool first: cargo build -p xtask --bin fake-tool ({})",
        source.display()
    );
    fs::create_dir_all(bin).expect("create the tool directory");
    let destination = bin.join(format!("{role}{}", std::env::consts::EXE_SUFFIX));
    publish_platform::publish(&source, &destination);
    destination
}

#[cfg(unix)]
mod publish_platform {
    use std::path::Path;

    /// Symlinks instead of copying to avoid ETXTBSY across forked test threads.
    pub(super) fn publish(source: &Path, destination: &Path) {
        std::os::unix::fs::symlink(source, destination).expect("publish the fake tool");
    }
}

#[cfg(not(unix))]
mod publish_platform {
    use std::{fs, path::Path};

    pub(super) fn publish(source: &Path, destination: &Path) {
        fs::copy(source, destination).expect("publish the fake tool");
    }
}

#[cfg(unix)]
pub(super) mod native {
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::{Mutex, MutexGuard, PoisonError},
    };

    /// Serializes tests that install `Cancel` signal handlers in one process.
    pub(crate) fn signals() -> MutexGuard<'static, ()> {
        static SIGNALS: Mutex<()> = Mutex::new(());
        SIGNALS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `body` through `fake-tool` (`<role>.sh`), avoiding macOS Gatekeeper
    /// stalls on new executables and Linux ETXTBSY.
    pub(crate) fn install_scripted_double(bin: &Path, role: &str, body: &str) -> PathBuf {
        let double = super::install_double(bin, role);
        let mut script = double.clone().into_os_string();
        script.push(".sh");
        fs::write(&script, body).expect("write the double's script");
        double
    }

    /// Writes an executable script with a reaped child shell to avoid ETXTBSY
    /// from leaked writable FDs on forked threads.
    pub(crate) fn install_script(path: &Path, body: &str) {
        let status = Command::new("sh")
            .args([
                "-c",
                r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#,
                "sh",
                body,
            ])
            .arg(path)
            .status()
            .expect("spawn the script writer");
        assert!(status.success(), "write the script {}", path.display());
    }

    /// Copies with a reaped child `cp` to avoid ETXTBSY from leaked FDs.
    pub(crate) fn install_copy(source: &Path, path: &Path) {
        let status = Command::new("cp")
            .arg(source)
            .arg(path)
            .status()
            .expect("spawn the program copier");
        assert!(
            status.success(),
            "copy {} to {}",
            source.display(),
            path.display()
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, process::Command};

    use super::{install_double, native::*};

    #[test]
    fn executable_alias_preserves_the_tool_role() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let executable = install_double(directory.path(), "launchctl");
        assert!(executable.is_file());
        let status = Command::new(executable)
            .arg("bootout")
            .env("KITHARA_TEST_RULES", "launchctl:bootout:*=7,*:*:*=9")
            .status()
            .expect("execute the published tool alias");
        assert_eq!(status.code(), Some(7));
    }

    #[test]
    fn a_scripted_double_runs_its_body_through_the_built_tool() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let said = directory.path().join("said");
        let double = install_scripted_double(
            directory.path(),
            "tool",
            &format!("printf '%s' \"$*\" > '{}'\nexit 7\n", said.display()),
        );

        assert_eq!(
            fs::canonicalize(&double)
                .expect("the double exists")
                .file_name()
                .and_then(|name| name.to_str()),
            Some("fake-tool"),
            "the double is the built tool, not a newly written executable"
        );
        let status = Command::new(&double)
            .args(["a", "b"])
            .status()
            .expect("run the double");
        assert_eq!(status.code(), Some(7));
        assert_eq!(fs::read_to_string(&said).expect("the body ran"), "a b");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_installed_script_runs_while_other_threads_fork() {
        use std::{
            sync::mpsc::{self, TryRecvError},
            thread,
        };

        let directory = tempfile::tempdir().expect("temporary directory");
        let (running, stopped) = mpsc::channel::<()>();
        thread::scope(move |scope| {
            scope.spawn(move || {
                while matches!(stopped.try_recv(), Err(TryRecvError::Empty)) {
                    Command::new("true").status().expect("fork a bystander");
                }
            });
            for index in 0..200 {
                let script = directory.path().join(format!("script-{index}"));
                install_script(&script, "#!/bin/sh\nexit 7\n");
                let status = Command::new(&script)
                    .status()
                    .expect("execute the installed script");
                assert_eq!(status.code(), Some(7));
            }
            drop(running);
        });
    }
}
