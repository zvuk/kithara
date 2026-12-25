use std::{
    ffi::OsStr,
    fs::File,
    io,
    io::ErrorKind,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use crate::{consts, process};

#[derive(Debug, derive_more::Display, derive_more::Error)]
#[error(ignore)]
pub enum ProcessError {
    #[display("Quality Lab executable `{_0}` is not installed")]
    MissingExecutable(String),
    #[display("{_0}")]
    Io(#[error(source)] io::Error),
}

pub use crate::process::ProcessOutcome;

pub struct ProcessRequest<'a> {
    pub cwd: &'a Path,
    pub stderr_path: &'a Path,
    pub stdout_path: &'a Path,
    pub args: &'a [String],
    pub program: &'a str,
    pub timeout: Duration,
}

#[must_use]
pub fn owned_cmd_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// Run a child process with captured files.
/// # Errors
/// Returns a file, launch, cancellation, or supervision error.
pub fn run_process(request: &ProcessRequest<'_>) -> Result<ProcessOutcome, ProcessError> {
    run_process_with_env(request, &[])
}

/// Run a child process with extra environment variables.
/// # Errors
/// Returns a file, launch, cancellation, or supervision error.
pub fn run_process_with_env(
    request: &ProcessRequest<'_>,
    environment: &[(&str, &OsStr)],
) -> Result<ProcessOutcome, ProcessError> {
    let stdout = File::create(request.stdout_path).map_err(ProcessError::Io)?;
    let stderr = File::create(request.stderr_path).map_err(ProcessError::Io)?;
    let mut command = Command::new(request.program);
    command
        .args(request.args)
        .current_dir(request.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    remove_secret_environment(&mut command);
    command.envs(environment.iter().copied());
    let cancel =
        process::Cancel::install().map_err(|error| ProcessError::Io(io::Error::other(error)))?;
    process::isolate(&mut command);
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            ProcessError::MissingExecutable(request.program.to_owned())
        } else {
            ProcessError::Io(error)
        }
    })?;

    process::wait(&mut child, &cancel, request.timeout)
        .map_err(|error| ProcessError::Io(io::Error::other(error)))
}

fn remove_secret_environment(command: &mut Command) {
    for key in consts::SECRET_ENV_KEYS {
        command.env_remove(key);
    }
}

#[cfg(test)]
mod tests {
    use std::{env, ffi::OsStr, fs, io, thread, time::Duration};

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn owned_cmd_args_collects_strings() {
        assert_eq!(
            owned_cmd_args(&["lint", "--quiet"]),
            vec!["lint".to_owned(), "--quiet".to_owned()]
        );
    }

    #[test]
    fn missing_executable_is_typed() {
        let temp = tempdir().expect("tempdir");
        let args = Vec::new();
        let error = run_process(&ProcessRequest {
            program: "quality-lab-command-that-does-not-exist",
            args: &args,
            cwd: temp.path(),
            stdout_path: &temp.path().join("stdout.log"),
            stderr_path: &temp.path().join("stderr.log"),
            timeout: consts::NOT_UNDER_TEST,
        })
        .expect_err("missing executable");

        assert!(matches!(error, ProcessError::MissingExecutable(_)));
    }

    #[test]
    fn external_processes_do_not_inherit_secret_environment() {
        let mut command = Command::new("env");

        remove_secret_environment(&mut command);

        let removed = command
            .get_envs()
            .filter_map(|(key, value)| value.is_none().then_some(key))
            .collect::<Vec<_>>();
        for key in consts::SECRET_ENV_KEYS {
            assert!(removed.iter().any(|removed| removed == key));
        }
    }

    #[test]
    fn captures_output_and_exit_status() {
        let temp = tempdir().expect("tempdir");
        let stdout = temp.path().join("stdout.log");
        let stderr = temp.path().join("stderr.log");
        let executable = env::current_exe().expect("current test executable");
        let args = crate::common::child_test_args(module_path!(), "emit_child_streams");

        let outcome = run_process_with_env(
            &ProcessRequest {
                program: executable.to_str().expect("UTF-8 path"),
                args: &args,
                cwd: temp.path(),
                stdout_path: &stdout,
                stderr_path: &stderr,
                timeout: consts::NOT_UNDER_TEST,
            },
            &[(consts::PROCESS_CHILD_ENV, OsStr::new(consts::CHILD_EMIT))],
        )
        .expect("process");

        let out = fs::read_to_string(&stdout).expect("stdout");
        let err = fs::read_to_string(&stderr).expect("stderr");
        assert_eq!(outcome.status.code(), Some(consts::PROCESS_CHILD_EXIT_CODE));
        assert!(
            out.contains(consts::PROCESS_STDOUT_MARKER),
            "stdout file: {out}"
        );
        assert!(
            !out.contains(consts::PROCESS_STDERR_MARKER),
            "stderr leaked into stdout: {out}"
        );
        assert!(
            err.contains(consts::PROCESS_STDERR_MARKER),
            "stderr file: {err}"
        );
        assert!(
            !err.contains(consts::PROCESS_STDOUT_MARKER),
            "stdout leaked into stderr: {err}"
        );
        assert!(!outcome.timed_out);
    }

    #[test]
    fn terminates_timed_out_process() {
        let temp = tempdir().expect("tempdir");
        let executable = env::current_exe().expect("current test executable");
        let args = crate::common::child_test_args(module_path!(), "sleep_past_any_budget");

        let outcome = run_process_with_env(
            &ProcessRequest {
                program: executable.to_str().expect("UTF-8 path"),
                args: &args,
                cwd: temp.path(),
                stdout_path: &temp.path().join("stdout.log"),
                stderr_path: &temp.path().join("stderr.log"),
                timeout: Duration::from_millis(30),
            },
            &[(consts::PROCESS_CHILD_ENV, OsStr::new(consts::CHILD_SLEEP))],
        )
        .expect("process");

        assert!(outcome.timed_out);
        assert!(outcome.duration < Duration::from_secs(2));
    }

    #[test]
    #[ignore = "subprocess entrypoint"]
    fn emit_child_streams() {
        assert_eq!(
            env::var(consts::PROCESS_CHILD_ENV).as_deref(),
            Ok(consts::CHILD_EMIT)
        );
        println!(
            "{STDOUT_MARKER}",
            STDOUT_MARKER = consts::PROCESS_STDOUT_MARKER
        );
        eprintln!(
            "{STDERR_MARKER}",
            STDERR_MARKER = consts::PROCESS_STDERR_MARKER
        );
        io::Write::flush(&mut io::stdout()).expect("flush stdout");
        io::Write::flush(&mut io::stderr()).expect("flush stderr");
        std::process::exit(consts::PROCESS_CHILD_EXIT_CODE);
    }

    #[test]
    #[ignore = "subprocess entrypoint"]
    fn sleep_past_any_budget() {
        assert_eq!(
            env::var(consts::PROCESS_CHILD_ENV).as_deref(),
            Ok(consts::CHILD_SLEEP)
        );
        thread::sleep(Duration::from_secs(5));
    }

    #[cfg(unix)]
    mod native {
        use std::{
            io::{BufRead as _, BufReader, Read as _},
            sync::mpsc,
        };

        use nix::{
            sys::signal::{Signal, killpg},
            unistd::Pid,
        };
        use signal_hook::consts::signal::{SIGINT, SIGTERM};

        use super::*;
        use crate::common::child_test_args;

        #[test]
        fn interrupt_stops_the_captured_group_and_spares_an_unrelated_command() {
            for signal in [SIGINT, SIGTERM] {
                interrupt_runner(signal);
            }
        }

        fn interrupt_runner(signal: i32) {
            let temp = tempdir().unwrap();
            let pipe = temp.path().join("stdout");
            assert!(
                Command::new("mkfifo")
                    .arg(&pipe)
                    .status()
                    .unwrap()
                    .success()
            );
            let (send, receive) = mpsc::channel();
            thread::spawn(move || {
                let mut reader = BufReader::new(File::open(pipe).unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                send.send(line).unwrap();
                let mut rest = String::new();
                reader.read_to_string(&mut rest).unwrap();
                send.send(rest).unwrap();
            });
            let mut runner = process::spawn(
                Command::new(env::current_exe().unwrap())
                    .args(child_test_args(module_path!(), "interrupted_runner"))
                    .env(consts::PROCESS_CHILD_ENV, signal.to_string())
                    .current_dir(temp.path()),
            )
            .unwrap();
            let group = Pid::from_raw(i32::try_from(runner.id()).unwrap());
            let bound = Duration::from_secs(5);
            assert_eq!(receive.recv_timeout(bound).unwrap(), "ready\n");
            let mut unrelated = process::spawn(Command::new("sleep").arg("30")).unwrap();
            killpg(group, Signal::try_from(signal).unwrap()).unwrap();
            let status = process::supervise(&mut runner, None, Some(bound));
            let survived = unrelated.try_wait().unwrap().is_none();
            process::stop(&mut unrelated, "unrelated command").unwrap();
            assert!(survived);
            assert!(status.unwrap().success());
            assert_eq!(
                receive
                    .recv_timeout(bound)
                    .expect("descendant kept stdout open"),
                ""
            );
        }

        #[test]
        #[ignore = "subprocess entrypoint"]
        fn interrupted_runner() {
            let signal = env::var(consts::PROCESS_CHILD_ENV).unwrap();
            let error = run_process(&ProcessRequest {
                program: "sh",
                args: &owned_cmd_args(&[
                    "-c",
                    "(trap '' INT TERM; echo ready; exec sleep 30) & wait",
                ]),
                cwd: Path::new("."),
                stdout_path: Path::new("stdout"),
                stderr_path: Path::new("stderr"),
                timeout: Duration::from_secs(20),
            })
            .expect_err("the caller received a termination signal");
            assert_eq!(
                error.to_string(),
                format!("run cancelled by signal {signal}")
            );
        }
    }
}
