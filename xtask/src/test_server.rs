//! Fixture server startup, readiness and owned process cleanup.

use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread::{self, JoinHandle},
    time::Instant,
};

use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use tracing::warn;

use crate::{child, ci::process::Process, consts};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct TestServer {
    /// Absent when the process only recorded the request to start one.
    child: Option<Child>,
    drain: Option<JoinHandle<()>>,
    #[field(get(deref = str), vis = "pub(crate)")]
    url: String,
}

impl TestServer {
    /// A run that adopted a stranger's server would report another job's
    /// fixtures as its own.
    fn await_bound_url(
        &mut self,
        announced: &Receiver<String>,
        cancel: Option<&child::Cancel>,
    ) -> Result<String> {
        let deadline = Instant::now() + consts::READY;
        loop {
            child::check(cancel)?;
            match announced.recv_timeout(consts::TEST_SERVER_POLL) {
                Ok(line) => {
                    let bound = bound_port(&line)?;
                    return Ok(format!("http://127.0.0.1:{bound}"));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("{}", self.exit_context("closed its output"))
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(status) = self.exited()? {
                        bail!("the hermetic test server exited with {status} before it bound");
                    }
                    if Instant::now() >= deadline {
                        bail!(
                            "the hermetic test server did not report a bound address within {}s",
                            consts::READY.as_secs()
                        );
                    }
                }
            }
        }
    }

    fn await_health(&mut self, cancel: Option<&child::Cancel>) -> Result<()> {
        let client = Client::builder()
            .timeout(consts::TEST_SERVER_POLL)
            .build()
            .context("building the readiness client")?;
        let endpoint = format!("{}/health", self.url);
        let deadline = Instant::now() + consts::READY;
        loop {
            child::check(cancel)?;
            if let Some(status) = self.exited()? {
                bail!("the hermetic test server exited with {status} before it answered");
            }
            if let Ok(response) = client.get(&endpoint).send()
                && response.status().is_success()
                && response.text().is_ok_and(|body| body.trim() == "ok")
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "the hermetic test server did not answer {endpoint} within {}s",
                    consts::READY.as_secs()
                );
            }
            thread::sleep(consts::TEST_SERVER_POLL);
        }
    }

    fn exit_context(&mut self, what: &str) -> String {
        match self.exited() {
            Ok(Some(status)) => {
                format!("the hermetic test server {what} and exited with {status}")
            }
            Ok(None) => format!("the hermetic test server {what} while still running"),
            Err(error) => format!("the hermetic test server {what}: {error}"),
        }
    }

    fn exited(&mut self) -> Result<Option<std::process::ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        child
            .try_wait()
            .context("checking on the hermetic test server")
    }

    fn shutdown(&mut self) -> Result<()> {
        let outcome = self.child.take().map_or(Ok(()), |mut child| {
            child::stop(&mut child, "the hermetic test server").map(drop)
        });
        if let Some(drain) = self.drain.take()
            && outcome.is_ok()
            && drain.join().is_err()
        {
            warn!("the hermetic test server log writer panicked");
        }
        outcome
    }

    /// Returns once the server answers `/health`. `log` collects everything
    /// the child writes.
    pub(crate) fn start(
        process: &Process,
        log: &Path,
        cancel: Option<&child::Cancel>,
    ) -> Result<Self> {
        child::check(cancel)?;
        let mut build = process.command("cargo");
        build.args([
            "build",
            "-p",
            "kithara-integration-tests",
            "--no-default-features",
            "--features",
            "audio",
            "--bin",
            "test_server",
        ]);
        child::isolate(&mut build);
        if let Some(mut build) = process.spawn(&mut build, "hermetic test server")? {
            let status = child::supervise(&mut build, cancel, None)?;
            if !status.success() {
                bail!("hermetic test server build failed: {status}");
            }
        }

        if let Some(parent) = log.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let log_file = File::create(log).with_context(|| format!("creating {}", log.display()))?;

        let binary = process.target_dir().join("debug/test_server");
        let mut command = process.command(&binary);
        command
            .env("TEST_SERVER_PORT", "0")
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log_file));
        child::check(cancel)?;
        child::isolate(&mut command);
        let Some(mut child) = process.spawn(&mut command, "hermetic test server")? else {
            return Ok(Self {
                child: None,
                drain: None,
                url: "http://127.0.0.1:<assigned at run time>".to_owned(),
            });
        };

        let mut server = Self {
            child: None,
            drain: None,
            url: String::new(),
        };
        let stdout = child.stdout.take();
        server.child = Some(child);
        let started = (|| {
            let stdout = stdout.context("fixture server stdout was not captured")?;
            let (announced, drain) = drain_stdout(stdout, log)?;
            server.drain = Some(drain);
            server.url = server.await_bound_url(&announced, cancel)?;
            server.await_health(cancel)
        })();
        if let Err(error) = started {
            return Err(match server.shutdown() {
                Ok(()) => error.context("fixture server cleanup: ok"),
                Err(stop_error) => error.context(stop_error),
            });
        }

        Ok(server)
    }

    /// [`Drop`] does the same silently for a caller that leaves early.
    pub(crate) fn stop(mut self) -> Result<()> {
        self.shutdown()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            warn!(%error, "the hermetic test server did not stop cleanly");
        }
    }
}

/// Reading continues past the address line: a full pipe stops the server
/// mid-run.
fn drain_stdout(
    stdout: std::process::ChildStdout,
    log: &Path,
) -> Result<(Receiver<String>, JoinHandle<()>)> {
    let mut file = OpenOptions::new()
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    let (sender, receiver) = mpsc::channel();
    let drain = thread::spawn(move || {
        let mut announced = false;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = writeln!(file, "{line}");
            if !announced && line.contains(consts::STARTUP_RECORD) {
                announced = sender.send(line).is_ok();
            }
        }
    });
    Ok((receiver, drain))
}

/// The port out of `test server listening on http://127.0.0.1:34809/`.
fn bound_port(line: &str) -> Result<u16> {
    let address = line
        .trim()
        .rsplit_once(consts::STARTUP_RECORD)
        .map(|(_, address)| address.trim())
        .context("the hermetic test server announced no address")?;
    let authority = address
        .trim_end_matches('/')
        .strip_prefix("http://")
        .with_context(|| format!("`{address}` is not an HTTP address"))?;
    let (_, port) = authority
        .rsplit_once(':')
        .with_context(|| format!("`{address}` carries no port"))?;
    port.parse()
        .with_context(|| format!("`{address}` carries no numeric port"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_port_reads_the_announced_address() {
        assert_eq!(
            bound_port("test server listening on http://127.0.0.1:34809/").unwrap(),
            34_809
        );
    }

    #[test]
    fn bound_port_reads_an_address_without_a_trailing_slash() {
        assert_eq!(
            bound_port("test server listening on http://127.0.0.1:45015").unwrap(),
            45_015
        );
    }

    #[test]
    fn bound_port_rejects_a_line_that_carries_no_address() {
        assert!(bound_port("test server listening on ").is_err());
    }

    #[test]
    fn bound_port_rejects_a_non_http_address() {
        assert!(bound_port("test server listening on unix:/tmp/socket").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn two_live_servers_report_distinct_bound_urls() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("Cargo.toml"),
            r#"[package]
name = "kithara-integration-tests"
version = "0.0.0"
edition = "2024"

[features]
audio = []

[[bin]]
name = "test_server"
path = "server.rs"
required-features = ["audio"]
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("server.rs"),
            include_str!("../tests/fixtures/test-server.rs"),
        )
        .unwrap();
        let process = Process::new(
            root,
            [(
                "CARGO_TARGET_DIR".into(),
                root.join("target").into_os_string(),
            )]
            .into(),
        );

        let first = TestServer::start(&process, &root.join("first.log"), None).unwrap();
        let second = TestServer::start(&process, &root.join("second.log"), None).unwrap();
        assert_ne!(first.url(), second.url());
        second.stop().unwrap();
        first.stop().unwrap();
    }
}
