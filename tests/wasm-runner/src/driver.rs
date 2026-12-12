//! Drives one headless browser session through a local `WebDriver` binary.

use std::{
    env,
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
};

use anyhow::{Context, Result, bail};
use kithara_platform::time::{Duration, Instant, sleep, timeout};
use kithara_test_utils::free_loopback_port;
use serde_json::{Map, Value, json};

/// How long a freshly spawned driver gets to bind its port.
const DRIVER_START: Duration = Duration::from_secs(5);
/// How long the driver gets to close the browser once the run is over.
const SESSION_CLOSE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Browser {
    Chrome,
    Firefox,
    Safari,
}

impl Browser {
    /// The variable naming the driver binary; `<VAR>_ARGS` adds arguments.
    fn variable(self) -> &'static str {
        match self {
            Self::Chrome => "CHROMEDRIVER",
            Self::Firefox => "GECKODRIVER",
            Self::Safari => "SAFARIDRIVER",
        }
    }

    /// How the page hides its output, per browser, as `wasm-bindgen-test-runner`
    /// chose it.
    pub(crate) fn hidden_style(self) -> &'static str {
        match self {
            Self::Safari => "visibility:hidden",
            Self::Chrome | Self::Firefox => "display:none",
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
}

impl Session {
    pub(crate) async fn start(
        browser: Browser,
        path: PathBuf,
        capabilities: Map<String, Value>,
    ) -> Result<Self> {
        let port = free_loopback_port()?;
        let variable = format!("{}_ARGS", browser.variable());
        let arguments = driver_arguments(&env::var(&variable).unwrap_or_default())
            .with_context(|| format!("{variable} does not split as a shell splits it"))?;
        let driver = Command::new(&path)
            .args(arguments)
            .arg(format!("--port={port}"))
            .stdout(Stdio::null())
            .spawn()
            .with_context(|| format!("starting {}", path.display()))?;
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let mut session = Self {
            http: reqwest::Client::new(),
            base: format!("http://{address}"),
            id: String::new(),
            driver,
        };
        let deadline = Instant::now() + DRIVER_START;
        while TcpStream::connect(address).is_err() {
            if let Some(status) = session.driver.try_wait()? {
                bail!(
                    "{} exited before binding its port: {status}",
                    path.display()
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "{} did not bind port {port} within {DRIVER_START:?}",
                    path.display()
                );
            }
            sleep(Duration::from_millis(100)).await;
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

    pub(crate) async fn visit(&self, url: &str) -> Result<()> {
        let path = format!("/session/{}/url", self.id);
        self.call(reqwest::Method::POST, &path, Some(json!({ "url": url })))
            .await?;
        Ok(())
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

    fn stop(&mut self) {
        let _ = self.driver.kill();
        let _ = self.driver.wait();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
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
    use std::process::{Command, Stdio};

    use axum::{Router, routing::post};
    use kithara_platform::{time::sleep, tokio::sync::mpsc::unbounded_channel};
    use kithara_test_utils::{TestHttpServer, kithara};

    use super::*;

    fn test_session(server: &TestHttpServer) -> Session {
        let driver = Command::new(env::current_exe().unwrap())
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Session {
            http: reqwest::Client::new(),
            base: server.base_url().as_str().trim_end_matches('/').to_owned(),
            id: "test".into(),
            driver,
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
    #[kithara::test(native, tokio, flash(false), timeout(Duration::from_secs(5)))]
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

    #[kithara::test(native, tokio, flash(false), timeout(Duration::from_secs(1)))]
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

    #[kithara::test(native, tokio, timeout(Duration::from_secs(5)))]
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

    #[kithara::test(native, tokio, flash(false), timeout(Duration::from_secs(5)))]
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

    #[kithara::test(native, tokio, flash(false), timeout(Duration::from_secs(5)))]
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
}
