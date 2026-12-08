use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::{Command, ExitStatus},
};

use anyhow::{Context, Result, ensure};

use crate::child;

pub(super) fn run(
    command: &mut Command,
    logcat: &mut Command,
    log: &Path,
    cancel: &child::Cancel,
    output: &mut impl Write,
) -> Result<ExitStatus> {
    let file = fs::File::create(log).context("creating Gradle log")?;
    command.stdout(file.try_clone()?).stderr(file);
    let mut reader = fs::File::open(log)?;
    let mut progress = child::spawn(logcat)?;
    let mut forward = || {
        io::copy(&mut reader, output).context("streaming Gradle log")?;
        output.flush().context("flushing Gradle output")
    };
    let result = (|| {
        child::check(Some(cancel))?;
        let mut running = child::spawn(command)?;
        let outcome = child::supervise_observed(&mut running, Some(cancel), None, || {
            ensure!(
                progress.try_wait()?.is_none(),
                "instrumentation log stream exited before Gradle"
            );
            forward()
        });
        let drained = forward();
        outcome.and_then(|status| drained.map(|()| status))
    })();
    let stopped = child::stop(&mut progress, "instrumentation progress");
    result.and_then(|status| stopped.map(|_| status))
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        io::{self, Write},
        os::{fd::OwnedFd, unix::net::UnixStream},
        process::Stdio,
        time::Duration,
    };

    use super::*;

    struct Acknowledge {
        socket: UnixStream,
        bytes: Vec<u8>,
    }

    impl Write for Acknowledge {
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            if self.bytes.ends_with(b"case finished\n") {
                self.socket.write_all(b"visible\n")?;
            }
            Ok(bytes.len())
        }
    }

    #[test]
    fn progress_reaches_the_console_before_gradle_exits_and_keeps_its_failure() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("gradle.log");
        let (input, socket) = UnixStream::pair().unwrap();
        input
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let input: OwnedFd = input.into();
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "printf 'gradle output\n'; printf 'case finished\n' >&2; read ack || exit 37; test \"$ack\" = visible || exit 38; exit 23",
            ])
            .stdin(Stdio::from(input));
        let mut progress = Command::new("sleep");
        progress.arg("30");
        let mut output = Acknowledge {
            socket,
            bytes: Vec::new(),
        };

        let status = run(
            &mut command,
            &mut progress,
            &log,
            &child::Cancel::install().unwrap(),
            &mut output,
        )
        .unwrap();

        assert_eq!(status.code(), Some(23));
        assert_eq!(output.bytes, fs::read(log).unwrap());
        assert_eq!(output.bytes, b"gradle output\ncase finished\n");
    }

    #[test]
    fn a_lost_device_log_stops_gradle_and_preserves_its_output() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("gradle.log");
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'preparing tests\n'; exec sleep 30"]);
        let mut progress = Command::new("sh");
        progress.args(["-c", "exit 41"]);
        let mut output = Vec::new();

        let error = run(
            &mut command,
            &mut progress,
            &log,
            &child::Cancel::install().unwrap(),
            &mut output,
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("instrumentation log stream exited")
        );
        assert_eq!(output, fs::read(log).unwrap());
    }
}
