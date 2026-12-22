//! Drives one headless browser session through a local `WebDriver` binary.

use std::{
    env, fs, io,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    thread,
};

use anyhow::{Context, Result, bail};
use kithara_platform::time::{Duration, Instant, sleep, timeout};
use kithara_test_utils::free_loopback_port;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::oneshot,
};

/// How long a freshly spawned driver gets to bind its port.
const DRIVER_START: Duration = Duration::from_secs(5);
/// How long the driver gets to close the browser once the run is over.
const SESSION_CLOSE: Duration = Duration::from_secs(10);
/// Maximum driver stdout bytes retained for startup diagnostics.
const DRIVER_OUTPUT_LIMIT: usize = 1024;
/// Startup argument text kept in the failure record.
const DRIVER_ARGV_LIMIT: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Browser {
    Chrome,
    Firefox,
    Safari,
}

impl Browser {
    /// How the page hides its output, per browser, as `wasm-bindgen-test-runner`
    /// chose it.
    pub(crate) fn hidden_style(self) -> &'static str {
        match self {
            Self::Safari => "visibility:hidden",
            Self::Chrome | Self::Firefox => "display:none",
        }
    }

    /// The variable naming the driver binary; `<VAR>_ARGS` adds arguments.
    fn variable(self) -> &'static str {
        match self {
            Self::Chrome => "CHROMEDRIVER",
            Self::Firefox => "GECKODRIVER",
            Self::Safari => "SAFARIDRIVER",
        }
    }
}

/// The driver the environment names, else `chromedriver` from `PATH`.
pub(crate) fn locate() -> Result<(Browser, PathBuf)> {
    for browser in [Browser::Chrome, Browser::Firefox, Browser::Safari] {
        if let Some(path) = env::var_os(browser.variable()).filter(|path| !path.is_empty()) {
            return Ok((browser, path.into()));
        }
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("chromedriver").with_extension(env::consts::EXE_EXTENSION))
        .find(|candidate| candidate.is_file())
        .map(|path| (Browser::Chrome, path))
        .context("no WebDriver: set CHROMEDRIVER, GECKODRIVER or SAFARIDRIVER, or put chromedriver on PATH")
}

/// A running driver and the browser session it opened. `close` ends the
/// session; dropping it only stops the driver, which leaves the browser behind.
pub(crate) struct Session {
    http: reqwest::Client,
    base: String,
    id: String,
    driver: Child,
    /// Driver stdout. The test report stays on this process stdout.
    stdout_capture: DriverOutput,
}

impl Session {
    pub(crate) async fn activation_diagnostics(&self) -> Result<String> {
        let script = "return JSON.stringify({ \
                      ready: window.__kithara_tests_ready, \
                      started: window.__kithara_tests_started, \
                      visibility: document.visibilityState, \
                      focus: document.hasFocus(), \
                      userActive: navigator.userActivation ? navigator.userActivation.hasBeenActive : null, \
                      viewport: [window.innerWidth, window.innerHeight], \
                      console: (document.getElementById('console_output') || {}).textContent || '' \
                      });";
        let path = format!("/session/{}/execute/sync", self.id);
        let reply = self
            .call(
                reqwest::Method::POST,
                &path,
                Some(json!({ "script": script, "args": [] })),
            )
            .await?;
        Ok(reply
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("unavailable")
            .to_owned())
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("WebDriver {path}"))?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            bail!("WebDriver {path} answered {status}: {text}");
        }
        let reply: Value = serde_json::from_str(&text)
            .with_context(|| format!("WebDriver {path} answered {text}"))?;
        // The legacy protocol Chrome is driven with reports failures in a
        // non-zero `status` under a success HTTP code.
        if reply
            .get("status")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        {
            bail!("WebDriver {path} answered {text}");
        }
        Ok(reply)
    }

    pub(crate) async fn close(mut self) {
        let path = format!("/session/{}", self.id);
        match timeout(
            SESSION_CLOSE,
            self.call(reqwest::Method::DELETE, &path, None),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => eprintln!("closing the browser session failed: {error:#}"),
            Err(_) => {
                eprintln!("the driver did not close the browser session within {SESSION_CLOSE:?}");
            }
        }
        self.stop();
    }

    pub(crate) async fn page_flag(&self, name: &str) -> Result<bool> {
        let path = format!("/session/{}/execute/sync", self.id);
        let reply = self
            .call(
                reqwest::Method::POST,
                &path,
                Some(json!({
                    "script": "return window[arguments[0]] === true;",
                    "args": [name]
                })),
            )
            .await?;
        reply
            .get("value")
            .and_then(Value::as_bool)
            .with_context(|| format!("WebDriver returned a non-boolean value for {name}"))
    }

    pub(crate) async fn press_start_key(&self) -> Result<()> {
        let path = format!("/session/{}/actions", self.id);
        let actions = json!({
            "actions": [{
                "type": "key",
                "id": "keyboard",
                "actions": [
                    { "type": "keyDown", "value": " " },
                    { "type": "keyUp", "value": " " },
                ],
            }],
        });
        let perform = self.call(reqwest::Method::POST, &path, Some(actions)).await;
        let release = self.call(reqwest::Method::DELETE, &path, None).await;
        perform?;
        release?;
        Ok(())
    }

    pub(crate) async fn start(
        browser: Browser,
        path: PathBuf,
        capabilities: Map<String, Value>,
    ) -> Result<Self> {
        let variable = format!("{}_ARGS", browser.variable());
        let arguments = driver_arguments(&env::var(&variable).unwrap_or_default())
            .with_context(|| format!("{variable} does not split as a shell splits it"))?;
        Self::start_with_arguments(browser, path, arguments, capabilities).await
    }

    /// Spawn the driver with these arguments. This call appends `--port`.
    async fn start_with_arguments(
        browser: Browser,
        path: PathBuf,
        mut arguments: Vec<String>,
        capabilities: Map<String, Value>,
    ) -> Result<Self> {
        let port = free_loopback_port()?;
        arguments.push(format!("--port={port}"));
        let (stdout_capture, stdout) = DriverOutput::start()?;
        let driver = Command::new(&path)
            .args(&arguments)
            .stdout(stdout)
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("starting {}", path.display()))?;
        let pid = driver.id();
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let mut session = Self {
            http: reqwest::Client::new(),
            base: format!("http://{address}"),
            id: String::new(),
            driver,
            stdout_capture,
        };
        let deadline = Instant::now() + DRIVER_START;
        loop {
            match TcpStream::connect(address) {
                Ok(_) => break,
                Err(error) => {
                    if let Some(status) = session.driver.try_wait()? {
                        bail!(
                            "{}",
                            session.startup_failure(
                                &path,
                                pid,
                                port,
                                &arguments,
                                &StartupEnd::Exited(status),
                                Some(&error),
                            )
                        );
                    }
                    if Instant::now() >= deadline {
                        let end = session
                            .driver
                            .try_wait()?
                            .map_or(StartupEnd::Running, StartupEnd::Exited);
                        bail!(
                            "{}",
                            session.startup_failure(
                                &path,
                                pid,
                                port,
                                &arguments,
                                &end,
                                Some(&error),
                            )
                        );
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
        let reply = session
            .call(
                reqwest::Method::POST,
                "/session",
                Some(new_session(browser, capabilities)),
            )
            .await?;
        session.id = reply
            .get("sessionId")
            .or_else(|| reply.pointer("/value/sessionId"))
            .and_then(Value::as_str)
            .context("the driver answered a new session without an id")?
            .to_owned();
        Ok(session)
    }

    fn stop(&mut self) {
        let _ = self.driver.kill();
        let _ = self.driver.wait();
        self.stdout_capture.shutdown();
    }

    /// Record the driver port failure. The caller then stops the child.
    fn startup_failure(
        &mut self,
        program: &Path,
        pid: u32,
        port: u16,
        arguments: &[String],
        end: &StartupEnd,
        connect: Option<&io::Error>,
    ) -> String {
        let stdout = self.stdout_capture.text();
        let log = log_availability(arguments);
        format_startup_failure(&StartupFailure {
            program,
            pid,
            port,
            arguments,
            end,
            connect,
            stdout: &stdout,
            stderr: "inherited",
            log: &log,
        })
    }

    /// The text of element `id` past `offset`, and the offset after it.
    pub(crate) async fn text_since(
        &self,
        id: &str,
        offset: usize,
        deadline: Instant,
    ) -> Result<(String, usize)> {
        let script = "const el = document.getElementById(arguments[0]); \
                      const text = el ? el.textContent : ''; \
                      const start = Math.min(arguments[1], text.length); \
                      return { chunk: text.slice(start), next: text.length };";
        let path = format!("/session/{}/execute/sync", self.id);
        let reply = timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.call(
                reqwest::Method::POST,
                &path,
                Some(json!({ "script": script, "args": [id, offset] })),
            ),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!("reading #{id} through WebDriver {path} exceeded the report deadline")
        })??;
        let chunk = reply
            .pointer("/value/chunk")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let next = reply
            .pointer("/value/next")
            .and_then(Value::as_u64)
            .map_or(offset, |next| usize::try_from(next).unwrap_or(offset));
        Ok((chunk.to_owned(), next))
    }

    pub(crate) async fn visit(&self, url: &str) -> Result<()> {
        let path = format!("/session/{}/url", self.id);
        self.call(reqwest::Method::POST, &path, Some(json!({ "url": url })))
            .await?;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

enum StartupEnd {
    Exited(ExitStatus),
    Running,
}

struct StartupFailure<'a> {
    program: &'a Path,
    pid: u32,
    port: u16,
    arguments: &'a [String],
    end: &'a StartupEnd,
    connect: Option<&'a io::Error>,
    stdout: &'a str,
    stderr: &'a str,
    log: &'a str,
}

#[cfg(unix)]
mod capture_pipe {
    use std::{
        fs::File,
        io,
        os::{fd::OwnedFd, unix::net::UnixStream},
    };

    pub(super) async fn open() -> io::Result<(tokio::net::UnixStream, File, ())> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        Ok((
            tokio::net::UnixStream::from_std(reader)?,
            File::from(OwnedFd::from(writer)),
            (),
        ))
    }
}

#[cfg(windows)]
mod capture_pipe {
    use std::{fs::File, io};

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    pub(super) async fn open() -> io::Result<(NamedPipeServer, File, tempfile::TempDir)> {
        let name_guard = tempfile::Builder::new()
            .prefix("kithara-stdout-")
            .tempdir()?;
        let name = format!(
            r"\\.\pipe\{}",
            name_guard
                .path()
                .file_name()
                .expect("temporary directory has a name")
                .to_string_lossy()
        );
        let reader = ServerOptions::new()
            .first_pipe_instance(true)
            .access_inbound(true)
            .access_outbound(false)
            .create(&name)?;
        let writer = File::options().write(true).open(&name)?;
        reader.connect().await?;
        Ok((reader, writer, name_guard))
    }
}

struct DriverOutput {
    capture: DriverPrefix,
    cancel: Option<oneshot::Sender<()>>,
    reader: Option<thread::JoinHandle<()>>,
}

impl DriverOutput {
    fn start() -> Result<(Self, fs::File)> {
        let (sender, receiver) = sync_channel(DRIVER_OUTPUT_LIMIT + 1);
        let (ready, opened) = sync_channel(1);
        let (cancel, shutdown) = oneshot::channel();
        let reader = thread::Builder::new()
            .name("webdriver-stdout".to_owned())
            .spawn(move || read_driver_output(ready, sender, shutdown))
            .context("starting the driver stdout reader")?;
        let stdout = match opened.recv() {
            Ok(Ok(stdout)) => stdout,
            Ok(Err(error)) => {
                let _ = reader.join();
                return Err(error).context("opening driver stdout");
            }
            Err(error) => {
                let _ = reader.join();
                return Err(error).context("waiting for the stdout reader");
            }
        };
        Ok((
            Self {
                capture: DriverPrefix::new(receiver),
                cancel: Some(cancel),
                reader: Some(reader),
            },
            stdout,
        ))
    }

    fn text(&mut self) -> String {
        self.capture.text()
    }

    fn shutdown(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for DriverOutput {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn read_driver_output(
    ready: SyncSender<io::Result<fs::File>>,
    sender: SyncSender<io::Result<u8>>,
    shutdown: oneshot::Receiver<()>,
) {
    let run = || -> io::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()?;
        runtime.block_on(async {
            let (mut input, stdout, _name_guard) = capture_pipe::open().await?;
            if ready.send(Ok(stdout)).is_ok() {
                drain_driver_stdout(&mut input, sender, shutdown).await;
            }
            Ok(())
        })
    };
    if let Err(error) = run() {
        let _ = ready.send(Err(error));
    }
    drop(ready);
}

struct DriverPrefix {
    receiver: Receiver<io::Result<u8>>,
    prefix: Vec<u8>,
    deadline: Instant,
}

impl DriverPrefix {
    fn new(receiver: Receiver<io::Result<u8>>) -> Self {
        Self {
            receiver,
            prefix: Vec::with_capacity(DRIVER_OUTPUT_LIMIT),
            deadline: Instant::now() + DRIVER_START,
        }
    }

    fn text(&mut self) -> String {
        let mut read_error = None;
        while self.prefix.len() < DRIVER_OUTPUT_LIMIT {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            match self.receiver.recv_timeout(remaining) {
                Ok(Ok(byte)) => self.prefix.push(byte),
                Ok(Err(error)) => {
                    read_error = Some(error);
                    break;
                }
                Err(_) => break,
            }
        }
        let mut text = if self.prefix.is_empty() {
            "(empty)".to_owned()
        } else {
            String::from_utf8_lossy(&self.prefix).replace(['\r', '\n'], " ")
        };
        if self.prefix.len() == DRIVER_OUTPUT_LIMIT {
            text.push_str(" (output limit reached)");
        }
        if let Some(error) = read_error {
            text.push_str(&format!(" (read failed: {error})"));
        }
        text
    }
}

/// Retain a bounded prefix while draining until EOF or explicit shutdown.
async fn drain_driver_stdout(
    input: &mut (impl AsyncRead + Unpin),
    sender: SyncSender<io::Result<u8>>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let mut remaining = DRIVER_OUTPUT_LIMIT;
    let mut buffer = [0; 4096];
    loop {
        let read = tokio::select! {
            biased;
            _ = &mut shutdown => break,
            read = input.read(&mut buffer) => read,
        };
        match read {
            Ok(0) => break,
            Ok(count) => {
                let retained = count.min(remaining);
                for &byte in &buffer[..retained] {
                    let _ = sender.try_send(Ok(byte));
                }
                remaining -= retained;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                let _ = sender.try_send(Err(error));
                break;
            }
        }
    }
    drop(sender);
}

fn format_startup_failure(failure: &StartupFailure<'_>) -> String {
    let headline = match failure.end {
        StartupEnd::Exited(status) => format!(
            "{} exited before binding its port: {status}",
            failure.program.display()
        ),
        StartupEnd::Running => format!(
            "{} did not bind port {} within {DRIVER_START:?}",
            failure.program.display(),
            failure.port
        ),
    };
    let state = match failure.end {
        StartupEnd::Exited(status) => format!("exited: {status}"),
        StartupEnd::Running => "running".to_owned(),
    };
    let connect = failure
        .connect
        .map_or_else(|| "none".to_owned(), ToString::to_string);
    format!(
        "{headline}\npid {pid} {state}\nargv: {argv}\nlast connect: {connect}\nstdout: {stdout}\nstderr: {stderr}\nlog: {log}",
        pid = failure.pid,
        argv = render_argv(failure.program, failure.arguments),
        stdout = failure.stdout,
        stderr = failure.stderr,
        log = failure.log,
    )
}

fn render_argv(program: &Path, arguments: &[String]) -> String {
    let mut parts = Vec::with_capacity(arguments.len() + 1);
    parts.push(program.display().to_string());
    parts.extend(arguments.iter().map(|arg| redact_arg(arg)));
    let mut line = parts.join(" ");
    if line.len() > DRIVER_ARGV_LIMIT {
        let end = line.floor_char_boundary(DRIVER_ARGV_LIMIT);
        line.truncate(end);
        line.push_str(" (truncated)");
    }
    line
}

/// Keep flags and the numeric driver port; omit other argument values.
fn redact_arg(arg: &str) -> String {
    if let Some((name, value)) = arg.split_once('=') {
        if name == "--port" && value.parse::<u16>().is_ok() {
            return arg.to_owned();
        }
        return if name.starts_with("--") {
            format!("{name}=redacted")
        } else {
            "redacted".to_owned()
        };
    }
    if arg.starts_with("--") {
        arg.to_owned()
    } else {
        "redacted".to_owned()
    }
}

/// Say whether the driver log path exists. This does not read, create, or remove the file.
fn log_availability(arguments: &[String]) -> String {
    let Some(path) = log_path(arguments) else {
        return "no log path".to_owned();
    };
    let shown = bounded_path(&path);
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => format!("{shown} (empty)"),
        Ok(meta) if meta.is_file() => format!("{shown} ({} bytes)", meta.len()),
        Ok(_) => format!("{shown} (not a regular file)"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => format!("{shown} (absent)"),
        Err(error) => format!("{shown} (unavailable: {})", error.kind()),
    }
}

fn log_path(arguments: &[String]) -> Option<String> {
    let mut path = None;
    let mut args = arguments.iter();
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--log-path=") {
            path = Some(value.to_owned());
        } else if arg == "--log-path" {
            path = args.next().cloned();
        }
    }
    path.filter(|value| !value.is_empty())
}

fn bounded_path(path: &str) -> String {
    if path.len() <= 180 {
        return path.to_owned();
    }
    let end = path.floor_char_boundary(180);
    format!("{} (truncated)", &path[..end])
}

/// The extra driver arguments a `<VAR>_ARGS` value holds, split as a shell
/// splits them, so a quoted path with spaces stays one argument.
fn driver_arguments(value: &str) -> Option<Vec<String>> {
    shlex::split(value)
}

/// Chrome is opened with the legacy `desiredCapabilities` body that
/// `webdriver.json`'s `w3c: false` asks for; Firefox and Safari speak W3C.
fn new_session(browser: Browser, mut capabilities: Map<String, Value>) -> Value {
    let mut headless = |options: &str, arguments: &[&str]| {
        let entry = capabilities.entry(options).or_insert_with(|| json!({}));
        if let Some(options) = entry.as_object_mut() {
            let list = options.entry("args").or_insert_with(|| json!([]));
            if let Some(list) = list.as_array_mut() {
                list.extend(arguments.iter().map(|argument| json!(argument)));
            }
        }
    };
    match browser {
        Browser::Chrome => {
            headless(
                "goog:chromeOptions",
                &["headless", "disable-dev-shm-usage", "no-sandbox"],
            );
            json!({ "desiredCapabilities": capabilities, "requiredCapabilities": {} })
        }
        Browser::Firefox => {
            headless("moz:firefoxOptions", &["-headless"]);
            json!({ "capabilities": { "alwaysMatch": capabilities, "firstMatch": [{}] } })
        }
        Browser::Safari => json!({ "desiredCapabilities": {}, "capabilities": {} }),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io, path::Path, process::Command};

    use axum::{Router, routing::post};
    use kithara_platform::{time::sleep, tokio::sync::mpsc::unbounded_channel};
    use kithara_test_utils::{TestHttpServer, kithara};

    use super::*;

    fn test_session(server: &TestHttpServer) -> Session {
        let (stdout_capture, stdout) = DriverOutput::start().unwrap();
        let driver = Command::new(env::current_exe().unwrap())
            .arg("--list")
            .stdout(stdout)
            .spawn()
            .unwrap();
        Session {
            http: reqwest::Client::new(),
            base: server.base_url().as_str().trim_end_matches('/').to_owned(),
            id: "test".into(),
            driver,
            stdout_capture,
        }
    }

    #[kithara::test(native)]
    fn driver_arguments_split_as_a_shell_splits() {
        assert_eq!(
            driver_arguments(r"--verbose --log-path='/ci/job'\''s temp/chromedriver.log'"),
            Some(vec![
                "--verbose".to_owned(),
                "--log-path=/ci/job's temp/chromedriver.log".to_owned(),
            ])
        );
        assert_eq!(driver_arguments(""), Some(Vec::new()));
        assert_eq!(driver_arguments("--log-path='unclosed"), None);
    }

    /// Real loopback I/O requires the wall clock.
    #[kithara::test(native, tokio, flash(false), timeout(Long))]
    async fn text_since_reads_the_requested_element_and_offset() {
        let server = TestHttpServer::new(Router::new().route(
            "/session/test/execute/sync",
            post(|body: String| async move {
                let payload: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(payload["args"], json!(["output", 6]));
                json!({ "value": { "chunk": "next\n", "next": 11 } }).to_string()
            }),
        ))
        .await;
        let session = test_session(&server);

        let text = session
            .text_since("output", 6, Instant::now() + crate::CONSOLE_READ)
            .await
            .unwrap();
        assert_eq!(text, ("next\n".to_owned(), 11));
    }

    #[kithara::test(native, tokio, flash(false), timeout(Quick))]
    async fn report_deadline_bounds_a_stalled_script_call() {
        let server = TestHttpServer::new(Router::new().route(
            "/session/test/execute/sync",
            post(|| async { std::future::pending::<String>().await }),
        ))
        .await;
        let session = test_session(&server);

        let error = crate::report(Duration::from_millis(50), |id, offset, deadline| {
            session.text_since(id, offset, deadline)
        })
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains(
                "reading #output through WebDriver /session/test/execute/sync exceeded the report deadline"
            ),
            "{error:#}"
        );
    }

    #[kithara::test(native, tokio, timeout(Long))]
    async fn timeout_reads_console_output_instead_of_expiring_on_output_poll() {
        let (reads_tx, mut reads_rx) = unbounded_channel();
        for limit in [
            Duration::from_millis(60),
            crate::POLL + Duration::from_millis(15),
        ] {
            let started = Instant::now();
            // Exercise the report clock without spending its 20 ms margin on
            // loopback HTTP scheduling; stalled HTTP is covered separately.
            let error = crate::report(limit, |target, _, deadline| {
                let reads_tx = reads_tx.clone();
                async move {
                    reads_tx.send(target).unwrap();
                    match target {
                        "output" => {
                            assert!(deadline >= started + crate::POLL);
                            sleep(Duration::from_millis(80)).await;
                            Ok((String::new(), 0))
                        }
                        "console_output" => {
                            assert!(deadline >= started + crate::CONSOLE_READ);
                            Ok(("uncaught error\n".to_owned(), 15))
                        }
                        other => panic!("unexpected element id: {other}"),
                    }
                }
            })
            .await
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("the page never reported a result"),
                "{error:#}"
            );
            assert_eq!(reads_rx.try_recv().unwrap(), "output");
            assert_eq!(
                reads_rx.try_recv().unwrap(),
                "console_output",
                "timeout after {limit:?} must still fetch #console_output"
            );
            assert!(reads_rx.try_recv().is_err(), "each element is read once");
        }
    }

    #[kithara::test(native, tokio, flash(false), timeout(Long))]
    async fn press_start_key_uses_w3c_key_actions_and_releases_them() {
        #[derive(Debug, PartialEq)]
        enum Call {
            Perform(Value),
            Release,
        }

        let (tx, mut rx) = unbounded_channel();
        let server = TestHttpServer::new(
            Router::new().route(
                "/session/test/actions",
                post({
                    let tx = tx.clone();
                    move |body: String| {
                        let tx = tx.clone();
                        async move {
                            let _ = tx.send(Call::Perform(serde_json::from_str(&body).unwrap()));
                            json!({ "value": null }).to_string()
                        }
                    }
                })
                .delete(move || {
                    let tx = tx.clone();
                    async move {
                        let _ = tx.send(Call::Release);
                        json!({ "value": null }).to_string()
                    }
                }),
            ),
        )
        .await;

        test_session(&server).press_start_key().await.unwrap();

        assert_eq!(
            rx.try_recv().unwrap(),
            Call::Perform(json!({
                "actions": [{
                    "type": "key",
                    "id": "keyboard",
                    "actions": [
                        { "type": "keyDown", "value": " " },
                        { "type": "keyUp", "value": " " },
                    ],
                }],
            }))
        );
        assert_eq!(rx.try_recv().unwrap(), Call::Release);
        assert!(rx.try_recv().is_err());
    }

    #[kithara::test(native, tokio, flash(false), timeout(Long))]
    async fn wait_for_flag_returns_false_when_flag_never_becomes_true() {
        let server = TestHttpServer::new(Router::new().route(
            "/session/test/execute/sync",
            post(|| async { json!({ "value": false }).to_string() }),
        ))
        .await;
        let session = test_session(&server);

        let started = crate::wait_for_flag(
            &session,
            "__kithara_tests_started",
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        assert!(!started);
    }

    #[kithara::test(native, tokio)]
    async fn startup_diagnostic_bounds_output_and_redacts_secret_args() {
        let mut bytes = b"lead".to_vec();
        bytes.extend(std::iter::repeat_n(b's', DRIVER_OUTPUT_LIMIT));
        let mut input = io::Cursor::new(bytes);
        let (sender, receiver) = sync_channel(DRIVER_OUTPUT_LIMIT + 1);
        let (_cancel, shutdown) = oneshot::channel();
        drain_driver_stdout(&mut input, sender, shutdown).await;
        let mut capture = DriverPrefix::new(receiver);
        let captured = capture.text();
        assert!(captured.starts_with("lead"), "{captured}");
        assert!(captured.ends_with(" (output limit reached)"), "{captured}");
        assert_eq!(capture.prefix.len(), DRIVER_OUTPUT_LIMIT);
        assert!(!captured.contains('\n'), "{captured}");

        let secret = "session-token=supersecret";
        let message = format_startup_failure(&StartupFailure {
            program: Path::new("chromedriver"),
            pid: 42,
            port: 35085,
            arguments: &[
                "--verbose".to_owned(),
                secret.to_owned(),
                "--password".to_owned(),
                "split-value".to_owned(),
                "--proxy-server=https://user:credential@proxy".to_owned(),
                "--port=35085".to_owned(),
            ],
            end: &StartupEnd::Running,
            connect: Some(&io::Error::from_raw_os_error(61)),
            stdout: "ready",
            stderr: "inherited",
            log: "no log path",
        });
        assert!(
            message.contains("did not bind port 35085 within 5s"),
            "{message}"
        );
        assert!(message.contains("pid 42 running"), "{message}");
        assert!(message.contains("last connect:"), "{message}");
        assert!(message.contains("os error 61"), "{message}");
        assert!(message.contains("stdout: ready"), "{message}");
        assert!(message.contains("stderr: inherited"), "{message}");
        assert!(message.contains("redacted"), "{message}");
        assert!(!message.contains("supersecret"), "{message}");
        assert!(!message.contains("split-value"), "{message}");
        assert!(!message.contains("credential@proxy"), "{message}");
        assert!(!message.contains("CHROMEDRIVER"), "{message}");

        let long = format!("--{}", "p".repeat(DRIVER_ARGV_LIMIT));
        let argv = render_argv(Path::new("chromedriver"), &[long]);
        assert!(argv.ends_with(" (truncated)"), "{argv}");
        assert!(argv.len() < DRIVER_ARGV_LIMIT + 20, "{argv}");
    }

    #[kithara::test(native, tokio)]
    async fn startup_stdout_capture_drains_beyond_the_retained_limit() {
        let mut input = io::Cursor::new(vec![b'x'; DRIVER_OUTPUT_LIMIT * 128]);
        let (sender, receiver) = sync_channel(DRIVER_OUTPUT_LIMIT + 1);
        let (_cancel, shutdown) = oneshot::channel();
        drain_driver_stdout(&mut input, sender, shutdown).await;
        assert_eq!(input.position(), (DRIVER_OUTPUT_LIMIT * 128) as u64);
        let mut capture = DriverPrefix::new(receiver);
        capture.text();
        assert_eq!(capture.prefix.len(), DRIVER_OUTPUT_LIMIT);
    }

    #[kithara::test(native, tokio)]
    async fn startup_stdout_capture_drains_after_receiver_drops() {
        let mut input = io::Cursor::new(vec![b'x'; DRIVER_OUTPUT_LIMIT * 128]);
        let (sender, receiver) = sync_channel(DRIVER_OUTPUT_LIMIT + 1);
        drop(receiver);
        let (_cancel, shutdown) = oneshot::channel();
        drain_driver_stdout(&mut input, sender, shutdown).await;
        assert_eq!(input.position(), (DRIVER_OUTPUT_LIMIT * 128) as u64);
    }

    #[kithara::test(native)]
    fn startup_diagnostic_reports_log_bytes_without_changing_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("web-chromium.log");
        fs::write(&log, "keep").unwrap();
        let args = vec![format!("--log-path={}", log.display())];
        let text = log_availability(&args);
        assert!(text.contains("4 bytes"), "{text}");
        assert_eq!(fs::read(&log).unwrap(), b"keep");

        let missing = dir.path().join("missing.log");
        let absent = log_availability(&[format!("--log-path={}", missing.display())]);
        assert!(absent.contains("(absent)"), "{absent}");
        assert!(!missing.exists());

        let empty = dir.path().join("empty.log");
        fs::write(&empty, "").unwrap();
        let empty_text = log_availability(&[format!("--log-path={}", empty.display())]);
        assert!(empty_text.contains("(empty)"), "{empty_text}");
        assert_eq!(fs::read(&empty).unwrap(), b"");
        assert_eq!(log_availability(&[]), "no log path");
    }

    /// A perl script replaces `ChromeDriver`. These tests do not start a browser.
    #[cfg(unix)]
    mod fake_driver {
        use std::{os::unix::fs::PermissionsExt, process::Command};

        use kithara_test_utils::kithara;

        use super::*;

        fn perl_program(dir: &Path, body: &str) -> PathBuf {
            let path = dir.join("fake-driver.pl");
            fs::write(&path, format!("#!/usr/bin/perl\n{body}\n")).unwrap();
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
            path
        }

        async fn start_perl(body: &str, arguments: Vec<String>) -> anyhow::Error {
            let dir = tempfile::tempdir().unwrap();
            let program = perl_program(dir.path(), body);
            match Session::start_with_arguments(Browser::Chrome, program, arguments, Map::new())
                .await
            {
                Ok(_session) => panic!("the fake driver does not complete a browser session"),
                Err(error) => error,
            }
        }

        fn pid_alive(pid: u32) -> Result<bool> {
            pid_alive_with(Command::new("/usr/bin/perl"), pid)
        }

        fn pid_alive_with(mut command: Command, pid: u32) -> Result<bool> {
            let output = command
                .args([
                    "-e",
                    "use Errno qw(ESRCH); exit 0 if kill 0, $ARGV[0]; exit 3 if $! == ESRCH; die qq(process probe failed: $!\\n);",
                    &pid.to_string(),
                ])
                .output()
                .context("running the process existence probe")?;
            match output.status.code() {
                Some(0) => Ok(true),
                Some(3) => Ok(false),
                _ => bail!(
                    "process existence probe failed: {}; {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            }
        }

        #[kithara::test(native, flash(false), timeout(Long))]
        fn startup_cleanup_probe_rejects_execution_failures() {
            let pid = std::process::id();
            assert!(pid_alive(pid).expect("probe the current process"));
            let dir = tempfile::tempdir().unwrap();
            assert!(pid_alive_with(Command::new(dir.path().join("missing-probe")), pid).is_err());
            assert!(pid_alive_with(Command::new("/bin/false"), pid).is_err());
        }

        fn reported_pid(message: &str) -> u32 {
            message
                .lines()
                .find_map(|line| line.strip_prefix("pid "))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|pid| pid.parse().ok())
                .unwrap_or_else(|| panic!("pid line in {message}"))
        }

        struct HeldStdout {
            pid: u32,
            _directory: tempfile::TempDir,
        }

        impl Drop for HeldStdout {
            fn drop(&mut self) {
                let _ = Command::new("/bin/kill")
                    .args(["-TERM", &self.pid.to_string()])
                    .status();
            }
        }

        #[kithara::test(native, tokio, flash(false), timeout(Long))]
        async fn startup_reader_shutdown_interrupts_an_inherited_open_writer() {
            use std::io::Write;

            let (stdout_capture, stdout) = DriverOutput::start().unwrap();
            let mut probe = stdout.try_clone().unwrap();
            let directory = tempfile::tempdir().unwrap();
            let pid_path = directory.path().join("descendant.pid");
            // The orphan inherits stdout. Its alarm bounds cleanup even if the test fails.
            let mut driver = Command::new("/usr/bin/perl")
                .args([
                    "-e",
                    "my $pid = fork(); die $! unless defined $pid; if ($pid == 0) { alarm 30; sleep 30; exit 0; } open my $out, '>', $ARGV[0] or die $!; print {$out} $pid; close $out or die $!; exit 0;",
                ])
                .arg(&pid_path)
                .stdout(stdout)
                .spawn()
                .unwrap();
            assert!(driver.wait().unwrap().success());
            let holder = HeldStdout {
                pid: fs::read_to_string(pid_path).unwrap().parse().unwrap(),
                _directory: directory,
            };
            assert!(pid_alive(holder.pid).unwrap());
            probe.write_all(b"open").unwrap();
            let mut session = Session {
                http: reqwest::Client::new(),
                base: String::new(),
                id: String::new(),
                driver,
                stdout_capture,
            };
            let started = Instant::now();
            session.stop();
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!(session.stdout_capture.reader.is_none());
            assert!(pid_alive(holder.pid).unwrap());
            let error = probe.write_all(b"closed").unwrap_err();
            assert!(matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ));
        }

        #[kithara::test(native, tokio, flash(false), timeout(Long))]
        async fn startup_exit_records_status_output_and_reaps() {
            let body = format!(
                "syswrite STDOUT, qq(fake-driver-exited\\n); my $text = 'x' x {}; while (length $text) {{ my $n = syswrite STDOUT, $text; die $! unless defined $n; substr($text, 0, $n, ''); }} exit 7;",
                DRIVER_OUTPUT_LIMIT * 128,
            );
            let error = start_perl(&body, Vec::new()).await;
            let message = format!("{error:#}");
            assert!(
                message.contains("exited before binding its port: exit status: 7"),
                "{message}"
            );
            assert!(message.contains("stdout: fake-driver-exited"), "{message}");
            assert!(message.contains("last connect:"), "{message}");
            assert!(message.contains("os error"), "{message}");
            assert!(message.contains("--port="), "{message}");
            let pid = reported_pid(&message);
            assert!(
                !pid_alive(pid).expect("probe the driver after cleanup"),
                "pid {pid} is still alive\n{message}"
            );
        }

        #[kithara::test(native, tokio, flash(false), timeout(Long))]
        async fn startup_timeout_records_the_live_process_before_reap() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("web-chromium.log");
            fs::write(&log, "keep").unwrap();
            let error = start_perl(
                "syswrite STDOUT, qq(fake-driver-ready\\n); sleep 30;",
                vec![format!("--log-path={}", log.display())],
            )
            .await;
            let message = format!("{error:#}");
            assert!(
                message.contains("did not bind port") && message.contains("within 5s"),
                "{message}"
            );
            assert!(message.contains("running"), "{message}");
            assert!(message.contains("stdout: fake-driver-ready"), "{message}");
            assert!(message.contains("stderr: inherited"), "{message}");
            assert!(message.contains("last connect:"), "{message}");
            assert!(message.contains("os error"), "{message}");
            assert!(message.contains("4 bytes"), "{message}");
            assert_eq!(fs::read(&log).unwrap(), b"keep");
            let pid = reported_pid(&message);
            assert!(message.contains(&format!("pid {pid} running")), "{message}");
            assert!(
                !pid_alive(pid).expect("probe the driver after cleanup"),
                "pid {pid} is still alive\n{message}"
            );
        }
    }
}
