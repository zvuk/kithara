use std::{
    env, fs,
    io::{BufRead, BufReader},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::IntoResponse,
};
use kithara::platform::{
    sync::{Arc, Mutex},
    time::{self, Duration, Instant},
    tokio,
};
use kithara_test_fixtures::SignalAsset;
use kithara_test_utils::{TestBudget, http_server::TestHttpServer};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use thirtyfour::{
    bidi::modules::script::GetRealms,
    common::capabilities::{chromium::ChromiumLikeCapabilities, firefox::FirefoxPreferences},
    prelude::*,
};
use tower_http::services::ServeDir;
use tracing::warn;

// Browser playback, worker cleanup and child processes cannot use Rust's virtual clock.
// Split independent real-time scenarios across cases under the Heavy budget.
#[derive(Clone, Copy)]
enum PlayerScenario {
    Mp3,
    Hls,
    Switches,
}

#[derive(Clone, Copy)]
enum DiagnosticScenario {
    Crossfade,
    SeekHang,
    PlaylistCrash,
    HlsPlayback,
    DrmPlayback,
}

mod consts {
    use super::{Duration, SignalAsset};

    /// Generated MPEG clip the playlist loads as its local file track.
    pub(super) const MP3: SignalAsset = SignalAsset::MP3_SINE880_48K_162S;
    pub(super) const CHECK_INTERVAL: Duration = Duration::from_millis(250);
    pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(500);
    pub(super) const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(180);
    pub(super) const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(45);
    pub(super) const CLEANUP_RESERVE: Duration = Duration::from_secs(5);
    pub(super) const REPORT_MARGIN: Duration = Duration::from_secs(1);

    /// The `script.RealmType` a Web Worker's realm reports.
    pub(super) const DEDICATED_WORKER_REALM: &str = "dedicated-worker";

    /// Installed before page scripts run through CDP
    /// `Page.addScriptToEvaluateOnNewDocument` on Chrome, or after `goto()`
    /// otherwise. Captures `console.log/warn/error`, uncaught errors, and
    /// unhandled rejections into `window.__consoleLogs`. Bootstrap failures
    /// like failed `import()` or rejected top-level `await` remain visible
    /// instead of showing a bare timeout.
    pub(super) const CONSOLE_CAPTURE_JS: &str = r#"
        if (!window.__consoleLogs) {
            window.__consoleLogs = [];
            const push = (msg) => {
                window.__consoleLogs.push(msg);
                if (window.__consoleLogs.length > 200) {
                    window.__consoleLogs.splice(0, window.__consoleLogs.length - 200);
                }
            };
            const origLog = console.log.bind(console);
            console.log = (...args) => { push(args.map(String).join(' ')); origLog(...args); };
            const origWarn = console.warn.bind(console);
            console.warn = (...args) => { push('[WARN] ' + args.map(String).join(' ')); origWarn(...args); };
            const origErr = console.error.bind(console);
            console.error = (...args) => { push('[ERROR] ' + args.map(String).join(' ')); origErr(...args); };
            window.addEventListener('error', (e) => {
                push(`[UNCAUGHT] ${e.message} at ${e.filename}:${e.lineno}:${e.colno}`);
            });
            window.addEventListener('unhandledrejection', (e) => {
                const reason = e.reason && e.reason.stack ? e.reason.stack : e.reason;
                push(`[UNHANDLED-REJECTION] ${reason}`);
            });
        }
    "#;
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum BrowserKind {
    Chrome,
    Firefox,
}

impl BrowserKind {
    fn from_env() -> Self {
        match env::var("KITHARA_SELENIUM_BROWSER")
            .unwrap_or_else(|_| "chrome".to_string())
            .to_lowercase()
            .as_str()
        {
            "firefox" | "ff" => Self::Firefox,
            _ => Self::Chrome,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Firefox => "firefox",
        }
    }

    fn webdriver_binary(self, cfg: &SeleniumConfig) -> &str {
        match self {
            Self::Chrome => &cfg.chromedriver_path,
            Self::Firefox => &cfg.geckodriver_path,
        }
    }
}

#[derive(Debug, Clone)]
struct SeleniumConfig {
    browser: BrowserKind,
    chromedriver_path: String,
    geckodriver_path: String,
    headless: bool,
    page_url_override: Option<String>,
    startup_timeout: Duration,
    switch_wait_seconds: u64,
    test_server_port: Option<u16>,
    trunk_port: Option<u16>,
    wait_timeout: Duration,
    webdriver_port: Option<u16>,
    webdriver_url_override: Option<String>,
}

impl SeleniumConfig {
    fn from_env() -> Self {
        Self {
            browser: BrowserKind::from_env(),
            chromedriver_path: env::var("CHROMEDRIVER")
                .unwrap_or_else(|_| "chromedriver".to_string()),
            geckodriver_path: env::var("GECKODRIVER").unwrap_or_else(|_| "geckodriver".to_string()),
            headless: env_bool("KITHARA_SELENIUM_HEADLESS", true),
            page_url_override: env::var("KITHARA_SELENIUM_PAGE_URL")
                .ok()
                .map(|url| url.trim().to_string())
                .filter(|url| !url.is_empty()),
            startup_timeout: Duration::from_secs(env_u64(
                "KITHARA_SELENIUM_STARTUP_TIMEOUT_SECS",
                consts::DEFAULT_STARTUP_TIMEOUT.as_secs(),
            )),
            switch_wait_seconds: env_u64("KITHARA_SELENIUM_SWITCH_WAIT_SECS", 12),
            test_server_port: env_u16_opt("KITHARA_SELENIUM_TEST_SERVER_PORT"),
            trunk_port: env_u16_opt("KITHARA_SELENIUM_TRUNK_PORT"),
            wait_timeout: Duration::from_secs(env_u64(
                "KITHARA_SELENIUM_WAIT_TIMEOUT_SECS",
                consts::DEFAULT_WAIT_TIMEOUT.as_secs(),
            )),
            webdriver_port: env_u16_opt("KITHARA_SELENIUM_WEBDRIVER_PORT"),
            webdriver_url_override: env::var("KITHARA_SELENIUM_WEBDRIVER_URL").ok(),
        }
    }
}

#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
struct PortLease {
    listener: Option<TcpListener>,
    #[field(get, vis = "")]
    port: u16,
}

impl PortLease {
    fn release(&mut self) {
        self.listener = None;
    }

    fn reserve(pin: Option<u16>, label: &str) -> Result<Self, String> {
        let requested_port = pin.unwrap_or(0);
        let listener = TcpListener::bind(("127.0.0.1", requested_port)).map_err(|err| {
            pin.map_or_else(
                || format!("failed to reserve {label} port: {err}"),
                |port| {
                    format!(
                        "{label} port {port} is already in use; this harness will not attach to a \
                         server it did not start: {err}"
                    )
                },
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|err| format!("failed to read reserved {label} port: {err}"))?
            .port();

        Ok(Self {
            listener: Some(listener),
            port,
        })
    }
}

#[derive(Debug, Clone, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
struct Endpoints {
    test_server_port: u16,
    #[field(get, vis = "")]
    page_url: String,
    #[field(get, vis = "")]
    webdriver_url: String,
}

impl Endpoints {
    fn drm_url(&self) -> String {
        format!("{}/assets/drm/master.m3u8", self.test_server_base_url())
    }

    fn hls_url(&self) -> String {
        format!("{}/assets/hls/master.m3u8", self.test_server_base_url())
    }

    fn mp3_url(&self) -> String {
        format!("{}{}", self.test_server_base_url(), consts::MP3.path())
    }

    fn test_server_base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.test_server_port)
    }

    fn webdriver_status_url(&self) -> String {
        format!("{}/status", self.webdriver_url())
    }
}

#[derive(Debug)]
struct ChildGuard {
    child: Child,
    name: &'static str,
}

impl ChildGuard {
    fn spawn(name: &'static str, mut cmd: Command) -> Result<Self, String> {
        let program = cmd.get_program().to_string_lossy().into_owned();
        let child = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| format!("failed to spawn {name} (`{program}`): {err}"))?;
        Ok(Self { child, name })
    }

    fn spawn_piped(name: &'static str, mut cmd: Command) -> Result<(Self, ChildStdout), String> {
        let program = cmd.get_program().to_string_lossy().into_owned();
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| format!("failed to spawn {name} (`{program}`): {err}"))?;
        let mut guard = Self { child, name };
        let stdout = guard
            .child
            .stdout
            .take()
            .ok_or_else(|| format!("failed to capture {name} stdout"))?;
        Ok((guard, stdout))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        println!("[selenium] stopped {}", self.name);
    }
}

fn forward_test_server_stdout(
    stdout: ChildStdout,
    port_sender: mpsc::Sender<u16>,
) -> Result<(), String> {
    let reader_thread = thread::Builder::new()
        .name("selenium-test-server-stdout".to_string())
        .spawn(move || {
            let reader = BufReader::new(stdout);
            let mut port_sent = false;

            for line in reader.lines() {
                let line = match line {
                    Ok(line) => line,
                    Err(err) => {
                        println!("[selenium] failed to read test server stdout: {err}");
                        break;
                    }
                };

                if !port_sent && let Some(raw_url) = line.strip_prefix("test server listening on ")
                {
                    match Url::parse(raw_url.trim()) {
                        Ok(url) => match url.port() {
                            Some(port) => {
                                port_sent = true;
                                let _ = port_sender.send(port);
                            }
                            None => println!(
                                "[selenium] test server listening URL has no explicit port: {url}"
                            ),
                        },
                        Err(err) => println!(
                            "[selenium] failed to parse test server listening URL \
                             `{raw_url}`: {err}"
                        ),
                    }
                }

                println!("{line}");
            }
        })
        .map_err(|err| format!("failed to start test server stdout thread: {err}"))?;
    // The reader outlives this call: the child's stdout closes when the
    // `ChildGuard` kills it, which ends the thread.
    drop(reader_thread);
    Ok(())
}

struct SeleniumHarness {
    config: SeleniumConfig,
    endpoints: Endpoints,
    _test_server: ChildGuard,
    _page_server: Option<TestHttpServer>,
    webdriver_server: Option<ChildGuard>,
}

impl SeleniumHarness {
    async fn ensure_test_server(config: &SeleniumConfig) -> Result<(ChildGuard, u16), String> {
        let mut port_lease = match config.test_server_port {
            Some(port) => Some(PortLease::reserve(Some(port), "test server")?),
            None => None,
        };
        let requested_port = config.test_server_port.unwrap_or(0);
        let binary = shared_build(&TEST_SERVER_BIN, build_test_server).await?;
        println!("[selenium] starting test server on port {requested_port}");
        let mut cmd = Command::new(binary);
        cmd.current_dir(repo_root())
            .env("TEST_SERVER_PORT", requested_port.to_string());

        if let Some(lease) = port_lease.as_mut() {
            lease.release();
        }
        let (guard, stdout) = ChildGuard::spawn_piped("test_server", cmd)?;
        let (port_sender, port_receiver) = mpsc::channel();
        forward_test_server_stdout(stdout, port_sender)?;
        let port = wait_test_server_port(port_receiver, config.startup_timeout).await?;

        if let Some(pin) = config.test_server_port
            && port != pin
        {
            return Err(format!(
                "test server reported port {port}, but pinned port {pin} was requested"
            ));
        }

        let health_url = format!("http://127.0.0.1:{port}/health");
        wait_url_ready(&health_url, config.startup_timeout, "test server").await?;
        Ok((guard, port))
    }

    /// Serve the trunk dist this process shares, without a trunk rebuild.
    ///
    /// `trunk serve` rebuilds the whole wasm bundle on start, so every test paid
    /// for a second bindgen, opt and post-build pass on an unchanged dist. The
    /// dist is built once per process and served from disk instead.
    async fn ensure_page_server(
        config: &SeleniumConfig,
    ) -> Result<(Option<TestHttpServer>, String), String> {
        if let Some(url) = config.page_url_override.as_ref() {
            println!("[selenium] using external wasm page: {url}");
            wait_url_ready(url, config.startup_timeout, "wasm page").await?;
            return Ok((None, url.clone()));
        }

        let dist_dir = shared_build(&TRUNK_DIST, build_trunk_dist).await?;
        let router = Router::new().fallback_service(ServeDir::new(&dist_dir));
        let server = match config.trunk_port {
            Some(port) => TestHttpServer::bind(&format!("127.0.0.1:{port}"), router).await,
            None => TestHttpServer::new(router).await,
        };
        let page_url = server.url("/").to_string();
        println!("[selenium] serving {} at {page_url}", dist_dir.display());
        wait_url_ready(&page_url, config.startup_timeout, "wasm page").await?;
        Ok((Some(server), page_url))
    }

    async fn ensure_webdriver_server(
        &mut self,
        port_lease: Option<&mut PortLease>,
    ) -> Result<(), String> {
        let status_url = self.endpoints.webdriver_status_url();

        if self.config.webdriver_url_override.is_some() {
            println!(
                "[selenium] using external webdriver: {}",
                self.endpoints.webdriver_url()
            );
            return wait_url_ready(&status_url, self.config.startup_timeout, "webdriver").await;
        }

        let port_lease = port_lease.ok_or_else(|| "webdriver port lease is missing".to_string())?;
        let webdriver_port = port_lease.port();
        println!(
            "[selenium] starting {}driver on port {webdriver_port}",
            self.config.browser.name(),
        );
        let binary = self
            .config
            .browser
            .webdriver_binary(&self.config)
            .to_string();
        let mut cmd = Command::new(binary);
        match self.config.browser {
            BrowserKind::Chrome => {
                cmd.arg(format!("--port={webdriver_port}"));
            }
            BrowserKind::Firefox => {
                cmd.arg("--port").arg(webdriver_port.to_string());
            }
        }

        port_lease.release();
        self.webdriver_server = Some(ChildGuard::spawn("webdriver", cmd)?);
        wait_url_ready(&status_url, self.config.startup_timeout, "webdriver").await
    }

    async fn new_session(
        &self,
        bidi: bool,
        deadline: Instant,
    ) -> Result<WasmPlayerSelenium, String> {
        let driver = build_webdriver(&self.config, &self.endpoints, bidi).await?;
        let session = WasmPlayerSelenium {
            config: self.config.clone(),
            deadline,
            driver,
            endpoints: self.endpoints.clone(),
        };
        // Installed once per session, before the first navigation: a boot
        // failure inside the page's top-level module script (a rejected
        // dynamic import, a thrown error before the test gets a chance to
        // inject anything) must still be visible in `wait_for`'s timeout
        // error instead of vanishing into a bare timeout.
        session.install_boot_capture().await;
        Ok(session)
    }

    async fn start(config: SeleniumConfig) -> Result<Self, String> {
        let (mut webdriver_lease, webdriver_url) =
            if let Some(url) = config.webdriver_url_override.as_ref() {
                (None, url.clone())
            } else {
                let lease = PortLease::reserve(config.webdriver_port, "webdriver")?;
                let webdriver_url = format!("http://127.0.0.1:{}", lease.port());
                (Some(lease), webdriver_url)
            };
        let (test_server, test_server_port) = Self::ensure_test_server(&config).await?;
        let (page_server, page_url) = Self::ensure_page_server(&config).await?;
        let endpoints = Endpoints {
            test_server_port,
            page_url,
            webdriver_url,
        };
        let mut harness = Self {
            config,
            endpoints,
            _test_server: test_server,
            _page_server: page_server,
            webdriver_server: None,
        };

        harness
            .ensure_webdriver_server(webdriver_lease.as_mut())
            .await?;

        Ok(harness)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Snapshot {
    active_index: Option<usize>,
    dur: Option<f64>,
    playlist: Vec<String>,
    pos: Option<f64>,
    playing_rate: Option<f32>,
    /// Audio-thread process calls the session has served. The render callback
    /// runs inside an invisible `AudioWorkletProcessor`. Two equal counts mean
    /// the browser stopped calling it, resembling a stalled decode.
    rt_process_calls: Option<u64>,
    /// Underruns recorded over the same window: a callback that keeps running
    /// while this climbs is starving rather than stopped.
    rt_underruns: Option<u64>,
    status: String,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            active_index: None,
            dur: None,
            playlist: Vec::new(),
            pos: None,
            playing_rate: None,
            rt_process_calls: None,
            rt_underruns: None,
            status: "<snapshot-unavailable>".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TrackIndexes {
    drm: usize,
    hls: usize,
    mp3: usize,
}

#[derive(Debug)]
struct WasmPlayerSelenium {
    config: SeleniumConfig,
    deadline: Instant,
    driver: WebDriver,
    endpoints: Endpoints,
}

impl WasmPlayerSelenium {
    async fn add_track(&self, url: &str) -> Result<(), String> {
        let snap = self.snapshot().await;
        if snap.playlist.iter().any(|item| item.contains(url)) {
            return Ok(());
        }

        let input = self
            .driver
            .find(By::Id("url-input"))
            .await
            .map_err(|err| format!("url-input not found: {err}"))?;
        input
            .clear()
            .await
            .map_err(|err| format!("failed to clear url input: {err}"))?;
        input
            .send_keys(url)
            .await
            .map_err(|err| format!("failed to type url: {err}"))?;

        let add_btn = self
            .driver
            .find(By::Id("add-btn"))
            .await
            .map_err(|err| format!("add-btn not found: {err}"))?;
        add_btn
            .click()
            .await
            .map_err(|err| format!("failed to click add button: {err}"))?;

        self.wait_for(
            "track added to playlist",
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |current| current.playlist.iter().any(|item| item.contains(url)),
        )
        .await
        .map(|_| ())
    }

    async fn assert_motion(
        &self,
        description: &str,
        window: Duration,
        min_pos_delta_ms: f64,
    ) -> Result<(), String> {
        let start = match self.try_snapshot().await {
            Ok(start) => start,
            Err(err) => {
                return Err(format!(
                    "{description}: browser session lost during motion window: {err}"
                ));
            }
        };
        time::sleep(window).await;
        let end = match self.try_snapshot().await {
            Ok(end) => end,
            Err(err) => {
                return Err(format!(
                    "{description}: browser session lost during motion window: {err}"
                ));
            }
        };

        let pos_delta = end.pos.unwrap_or(0.0) - start.pos.unwrap_or(0.0);
        if pos_delta >= min_pos_delta_ms {
            return Ok(());
        }

        Err(format!(
            "{description}: playback did not advance enough; start={start:?} end={end:?}"
        ))
    }

    async fn check_playback_advancing(
        &self,
        duration: Duration,
        interval: Duration,
    ) -> Result<(bool, f64), String> {
        let mut positions = Vec::new();
        let steps = (duration.as_millis() / interval.as_millis()).max(2) as usize;

        for _ in 0..steps {
            time::sleep(interval).await;
            let position = self.get_position_ms().await?;
            if position >= 0.0 {
                positions.push(position);
            }
        }

        if positions.len() < 2 {
            return Ok((false, positions.last().copied().unwrap_or(-1.0)));
        }

        let advancing = positions.last().copied().unwrap_or(0.0) > positions[0] + 100.0;
        Ok((advancing, positions.last().copied().unwrap_or(-1.0)))
    }

    async fn clear_playlist(&self) -> Result<(), String> {
        self.driver
            .execute(
                "typeof clearPlaylist === 'function' \
                 ? clearPlaylist() \
                 : (window.playlist && (window.playlist.length = 0), \
                    typeof renderPlaylist === 'function' && renderPlaylist());",
                Vec::<Value>::new(),
            )
            .await
            .map_err(|err| format!("clear playlist failed: {err}"))?;
        Ok(())
    }

    async fn click_button(&self, button_id: &str) -> Result<(), String> {
        let button = self
            .driver
            .find(By::Id(button_id))
            .await
            .map_err(|err| format!("button '{button_id}' not found: {err}"))?;
        button
            .click()
            .await
            .map_err(|err| format!("failed to click '{button_id}': {err}"))
    }

    async fn click_playlist_item(&self, index: usize) -> Result<(), String> {
        let items = self
            .driver
            .find_all(By::Css("#playlist li"))
            .await
            .map_err(|err| format!("failed to query playlist items: {err}"))?;

        if index >= items.len() {
            return Err(format!(
                "playlist item {index} not found; count={}",
                items.len()
            ));
        }

        items[index]
            .click()
            .await
            .map_err(|err| format!("failed to click playlist item #{index}: {err}"))
    }

    async fn close(self) {
        let remaining = remaining_until(self.deadline);
        if remaining.is_zero() {
            warn!("no time left for webdriver quit");
        } else {
            match time::timeout(remaining, self.driver.clone().quit()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => warn!("webdriver quit failed: {err}"),
                Err(_) => warn!("webdriver quit timed out"),
            }
        }
        // Quit has one bounded try. Do not retry it synchronously in Drop
        // after timeout or when no time remains.
        let _ = self.driver.leak();
    }

    async fn collect_browser_logs(&self) -> String {
        let mut logs = Vec::new();

        let isolation_script = r#"
            return "crossOriginIsolated=" + String(window.crossOriginIsolated)
              + " sharedArrayBuffer=" + String(typeof SharedArrayBuffer !== "undefined")
              + " serviceWorkerController=" + String(Boolean(navigator.serviceWorker && navigator.serviceWorker.controller))
              + " readyState=" + document.readyState
              + " url=" + location.href;
        "#;
        match self.diagnostic_string(isolation_script, false).await {
            Ok(s) if !s.is_empty() => logs.push(format!("--- page isolation ---\n{s}")),
            Ok(_) => {}
            Err(err) => logs.push(format!("--- page isolation ---\n{err}")),
        }

        // The page pumps the host from `requestAnimationFrame`, so a window
        // that saw no motion has to say whether that loop was still running:
        // a throttled or hidden page stops it, and the snapshots alone read
        // exactly like a stalled decode.
        let frames_script = r#"
            const callback = arguments[arguments.length - 1];
            let frames = 0;
            const started = performance.now();
            const report = () => "visibility=" + document.visibilityState
              + " frames=" + frames
              + " over=" + Math.round(performance.now() - started) + "ms";
            // A loop that never runs is the answer this report exists for, so
            // it is read off the clock rather than waited for forever.
            const timer = setTimeout(() => callback(report()), 1000);
            const done = (text) => { clearTimeout(timer); callback(text); };
            const step = () => {
              frames += 1;
              if (performance.now() - started < 250) {
                requestAnimationFrame(step);
                return;
              }
              done(report());
            };
            requestAnimationFrame(step);
        "#;
        match self.diagnostic_string(frames_script, true).await {
            Ok(s) => logs.push(format!("--- page loop ---\n{s}")),
            Err(err) => logs.push(format!("--- page loop ---\n{err}")),
        }

        let script = r#"
            return [...document.querySelectorAll('#event-log > div')]
                .slice(-30)
                .map(el => el.textContent ?? '')
                .join('\n');
        "#;
        match self.diagnostic_string(script, false).await {
            Ok(s) if !s.is_empty() => logs.push(format!("--- UI event log ---\n{s}")),
            Ok(_) => {}
            Err(err) => logs.push(format!("--- UI event log ---\n{err}")),
        }

        let console_script = "return (window.__consoleLogs || []).slice(-80).join('\\n');";
        match self.diagnostic_string(console_script, false).await {
            Ok(s) if !s.is_empty() && s != "<no console capture>" => {
                logs.push(format!("--- console logs ---\n{s}"));
            }
            Ok(_) => logs.push("--- console logs ---\n<empty or capture missing>".to_string()),
            Err(err) => logs.push(format!("--- console logs ---\n{err}")),
        }

        logs.join("\n\n")
    }

    /// Count dedicated Web Workers, through `WebDriver` `BiDi`.
    ///
    /// Returns `(worker_count, worker_origins)` - only dedicated workers, not
    /// service workers, shared workers or worklets. The equivalent Chrome
    /// `DevTools` call answers this browser only; every browser this lane can
    /// name speaks `BiDi`.
    ///
    /// Realm type is filtered here instead of through `script.getRealms`'s
    /// `type` argument. Firefox supports only `"window"` and rejects other
    /// values. Reading each realm's type works in both browsers.
    async fn count_web_workers(&self) -> Result<(usize, Vec<String>), String> {
        let bidi = self
            .driver
            .bidi()
            .await
            .map_err(|err| format!("BiDi session unavailable: {err}"))?;
        let realms = bidi
            .send(GetRealms {
                context: None,
                r#type: None,
            })
            .await
            .map_err(|err| format!("BiDi script.getRealms failed: {err}"))?;

        let workers: Vec<String> = realms
            .realms
            .into_iter()
            .filter(|realm| realm.realm_type == consts::DEDICATED_WORKER_REALM)
            .map(|realm| realm.origin)
            .collect();

        Ok((workers.len(), workers))
    }

    fn diagnostic_deadline(&self) -> Instant {
        Instant::now() + remaining_until(self.deadline).saturating_sub(consts::CLEANUP_RESERVE)
    }

    async fn diagnostic_string(&self, script: &str, asynchronous: bool) -> Result<String, String> {
        let remaining = remaining_until(self.diagnostic_deadline());
        if remaining.is_zero() {
            return Err("timed out".to_string());
        }
        let result = if asynchronous {
            time::timeout(
                remaining,
                self.driver.execute_async(script, Vec::<Value>::new()),
            )
            .await
        } else {
            time::timeout(remaining, self.driver.execute(script, Vec::<Value>::new())).await
        };
        match result {
            Ok(Ok(ret)) => ret
                .convert::<String>()
                .map_err(|err| format!("conversion failed: {err}")),
            Ok(Err(err)) => Err(format!("webdriver failed: {err}")),
            Err(_) => Err("timed out".to_string()),
        }
    }

    /// Like [`seek_and_verify`] but with a longer seek window for DRM.
    async fn drm_seek_and_verify(
        &self,
        target_ms: f64,
        label: &str,
    ) -> Result<(bool, bool), String> {
        self.driver
            .execute(
                "window.__player && window.__player.seek(arguments[0]);",
                vec![json!(target_ms)],
            )
            .await
            .map_err(|err| format!("seek '{label}' command failed: {err}"))?;

        let low = (target_ms - 5000.0).max(0.0);
        let high = target_ms + 15_000.0;
        let deadline = Instant::now() + Duration::from_secs(15);

        let mut seek_ok = false;
        let mut position_samples = Vec::new();
        while Instant::now() < deadline {
            time::sleep(consts::POLL_INTERVAL).await;
            let pos = self.get_position_ms().await?;
            position_samples.push(pos);
            if (low..=high).contains(&pos) {
                seek_ok = true;
                break;
            }
        }

        if !seek_ok {
            warn!("[drm_seek] {label}: seek NOT ok, positions={position_samples:?}");
            return Ok((false, false));
        }

        let mut positions = Vec::new();
        let steps = 16;
        for _ in 0..steps {
            time::sleep(consts::POLL_INTERVAL).await;
            let pos = self.get_position_ms().await?;
            positions.push(pos);
        }

        let advancing =
            positions.len() >= 2 && positions.last().copied().unwrap_or(0.0) > positions[0] + 100.0;

        if !advancing {
            warn!("[drm_seek] {label}: NOT advancing, positions={positions:?}");
        }

        Ok((true, advancing))
    }

    async fn find_track_index(&self, needle: &str) -> Result<usize, String> {
        let snap = self.snapshot().await;
        snap.playlist
            .iter()
            .position(|line| line.contains(needle))
            .ok_or_else(|| format!("playlist entry containing '{needle}' not found: {snap:?}"))
    }

    async fn get_position_ms(&self) -> Result<f64, String> {
        self.driver
            .execute(
                "return window.__player ? window.__player.currentTimeMs() : -1;",
                Vec::<Value>::new(),
            )
            .await
            .map_err(|err| format!("currentTimeMs script failed: {err}"))?
            .convert::<f64>()
            .map_err(|err| format!("currentTimeMs conversion failed: {err}"))
    }

    /// Install [`consts::CONSOLE_CAPTURE_JS`] through CDP
    /// `Page.addScriptToEvaluateOnNewDocument` before page scripts run on each
    /// navigation, including the first. Chrome-only (CDP); Firefox relies on
    /// post-`goto()` injection in [`Self::install_console_capture`].
    async fn install_boot_capture(&self) {
        if self.config.browser != BrowserKind::Chrome {
            return;
        }
        let dev_tools = self.driver.cdp();
        let _ = dev_tools
            .send_raw(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": consts::CONSOLE_CAPTURE_JS }),
            )
            .await;
    }

    /// Best-effort same-origin install, run right after `goto()`. Covers
    /// non-CDP browsers (Firefox) and reinforces CDP install below. No-op when
    /// [`consts::CONSOLE_CAPTURE_JS`] is already installed.
    async fn install_console_capture(&self) {
        let _ = self
            .driver
            .execute(consts::CONSOLE_CAPTURE_JS, Vec::<Value>::new())
            .await;
    }

    async fn measure_source_rate(&self) -> Result<f64, String> {
        let before = self.try_snapshot().await?;
        let started = Instant::now();
        time::sleep(Duration::from_secs(3)).await;
        let after = self.try_snapshot().await?;
        let callbacks = after
            .rt_process_calls
            .unwrap_or(0)
            .saturating_sub(before.rt_process_calls.unwrap_or(0));
        if callbacks == 0 {
            return Err(format!(
                "audio callback did not run: before={before:?}, after={after:?}"
            ));
        }
        let progress = after.pos.unwrap_or(0.0) - before.pos.unwrap_or(0.0);
        if progress <= 0.0 {
            return Err(format!(
                "source did not advance: before={before:?}, after={after:?}"
            ));
        }
        Ok(progress / started.elapsed().as_secs_f64())
    }

    /// One navigation, as a first-time visitor makes it: the page has to
    /// reach cross-origin isolation through its service worker on its own.
    ///
    /// The first load is unisolated, so `coi-serviceworker.js` reloads once.
    /// Console capture installed after `goto()` dies with that document and
    /// is installed again after bootstrap.
    async fn open_player_page(&self) -> Result<(), String> {
        self.driver
            .goto(self.endpoints.page_url())
            .await
            .map_err(|err| format!("failed to open page: {err}"))?;
        self.install_console_capture().await;
        self.wait_for(
            "player bootstrap",
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |snap| snap.playlist.len() >= 2 && snap.status.contains("Ready"),
        )
        .await?;
        self.install_console_capture().await;
        Ok(())
    }

    async fn prepare_local_tracks(&self) -> Result<TrackIndexes, String> {
        self.open_player_page().await?;
        self.clear_playlist().await?;

        self.add_track(&self.endpoints.mp3_url()).await?;
        self.add_track(&self.endpoints.hls_url()).await?;
        self.add_track(&self.endpoints.drm_url()).await?;

        let mp3 = self.find_track_index(consts::MP3.name()).await?;
        let hls = self.find_track_index("hls/master.m3u8").await?;
        let drm = self.find_track_index("drm/master.m3u8").await?;

        Ok(TrackIndexes { drm, hls, mp3 })
    }

    async fn run_diagnostic_scenario(&self, scenario: DiagnosticScenario) -> Result<(), String> {
        let tracks = self.prepare_local_tracks().await?;
        match scenario {
            DiagnosticScenario::Crossfade => self.scenario_crossfade(tracks).await,
            DiagnosticScenario::SeekHang => self.scenario_seek_hang(tracks).await,
            DiagnosticScenario::PlaylistCrash => self.scenario_playlist_crash(tracks).await,
            DiagnosticScenario::HlsPlayback => self.scenario_hls_playback(tracks).await,
            DiagnosticScenario::DrmPlayback => self.scenario_drm_playback(tracks).await,
        }
    }

    async fn run_hls_log_scenario(&self) -> Result<(), String> {
        let tracks = self.prepare_local_tracks().await?;
        self.select_track_and_wait(tracks.hls, "HLS").await?;

        for _ in 0..40 {
            time::sleep(consts::POLL_INTERVAL).await;
        }

        self.assert_motion(
            "hls log scenario still advancing",
            Duration::from_secs(3),
            200.0,
        )
        .await
    }

    async fn run_playback_rate_scenario(&self) -> Result<(), String> {
        self.open_player_page().await?;
        self.clear_playlist().await?;
        self.add_track(&self.endpoints.mp3_url()).await?;
        let mp3 = self.find_track_index(consts::MP3.name()).await?;
        self.select_track_and_wait(mp3, "rate fixture").await?;

        let normal = self.measure_source_rate().await?;
        self.driver
            .execute("window.__player.setPlayingRate(2);", Vec::<Value>::new())
            .await
            .map_err(|err| format!("set 2x playback rate failed: {err}"))?;
        let fast = self.measure_source_rate().await?;
        if fast <= normal * 1.5 {
            return Err(format!(
                "2x target did not change rendered source progression: normal={normal:.2}, fast={fast:.2}"
            ));
        }

        self.click_button("pause-btn").await?;
        time::sleep(Duration::from_millis(500)).await;
        let paused = self.snapshot().await;
        self.driver
            .execute("window.__player.setPlayingRate(0);", Vec::<Value>::new())
            .await
            .map_err(|err| format!("paused target failed: {err}"))?;
        self.wait_for(
            "owner-published minimum playback speed",
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |current| current.playing_rate == Some(kithara::play::MIN_SPEED),
        )
        .await?;
        self.driver
            .execute(
                "window.__player.setPlayingRate(0.5); \
                 try { window.__player.setPlayingRate(NaN); return false; } \
                 catch (_) { return true; }",
                Vec::<Value>::new(),
            )
            .await
            .map_err(|err| format!("paused target or rejection failed: {err}"))?
            .convert::<bool>()
            .map_err(|err| format!("rejected rate result failed: {err}"))
            .and_then(|rejected| {
                if rejected {
                    Ok(())
                } else {
                    Err("non-numeric playback rate was accepted".into())
                }
            })?;
        self.wait_for(
            "owner-published paused half-speed target",
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |current| current.playing_rate == Some(0.5),
        )
        .await?;
        time::sleep(Duration::from_millis(500)).await;
        let paused_after = self.snapshot().await;
        if paused_after.pos.unwrap_or(0.0) - paused.pos.unwrap_or(0.0) > 100.0 {
            return Err(format!(
                "changing the paused target resumed playback: before={paused:?}, after={paused_after:?}"
            ));
        }
        self.click_button("play-btn").await?;
        let slow = self.measure_source_rate().await?;
        if slow >= normal * 0.75 {
            return Err(format!(
                "paused 0.5x target was not applied on resume: normal={normal:.2}, slow={slow:.2}"
            ));
        }
        self.driver
            .execute("window.__player.setPlayingRate(1);", Vec::<Value>::new())
            .await
            .map_err(|err| format!("restore 1x playback rate failed: {err}"))?;
        let restored = self.measure_source_rate().await?;
        if restored <= slow * 1.5 {
            return Err(format!(
                "1x target did not restore source progression: slow={slow:.2}, restored={restored:.2}"
            ));
        }
        Ok(())
    }

    async fn run_player_scenario(&self, scenario: PlayerScenario) -> Result<(), String> {
        let tracks = self.prepare_local_tracks().await?;
        match scenario {
            PlayerScenario::Mp3 => self.run_track_scenario(tracks.mp3, "MP3").await,
            PlayerScenario::Hls => self.run_track_scenario(tracks.hls, "HLS").await,
            PlayerScenario::Switches => {
                self.select_track_and_wait(tracks.mp3, "MP3").await?;
                self.wait_between_switches("MP3").await?;
                self.select_track_and_wait(tracks.hls, "HLS").await?;
                self.wait_between_switches("HLS").await
            }
        }
    }

    async fn run_track_scenario(&self, index: usize, label: &str) -> Result<(), String> {
        self.select_track_and_wait(index, label).await?;

        self.set_volume_percent(25).await?;
        self.wait_between_switches(label).await?;

        self.seek_ratio(0.30, 7000.0).await?;
        self.assert_motion(
            &format!("{label} motion after 30% seek"),
            Duration::from_secs(3),
            250.0,
        )
        .await?;

        self.seek_ratio(0.60, 9000.0).await?;
        self.assert_motion(
            &format!("{label} motion after 60% seek"),
            Duration::from_secs(3),
            250.0,
        )
        .await?;

        self.seek_ratio(0.95, 15_000.0).await?;
        self.assert_motion(
            &format!("{label} motion after 95% seek"),
            Duration::from_millis(2500),
            150.0,
        )
        .await?;

        self.seek_to_start_and_verify(false).await?;

        self.seek_ratio(0.95, 15_000.0).await?;
        self.seek_to_start_and_verify(true).await?;

        self.seek_ratio(0.95, 15_000.0).await?;
        self.stop_and_replay_verify().await
    }

    /// Run the worker count scenario: check workers are created and cleaned up
    /// as expected during the player lifecycle.
    ///
    /// Uses a baseline approach: WASM infrastructure (`tokio_with_wasm`,
    /// `wasm_safe_thread`) can create its own workers at page load. We measure
    /// the baseline and check that exactly 2 *other* workers appear after
    /// track load (engine command worker + shared audio worker).
    async fn run_worker_count_scenario(&self) -> Result<(), String> {
        self.open_player_page().await?;
        time::sleep(Duration::from_secs(2)).await;

        let (baseline, urls_baseline) = self.count_web_workers().await?;
        println!(
            "[worker_count] baseline after page load: {baseline} workers, \
             urls={urls_baseline:?}"
        );

        self.clear_playlist().await?;
        self.add_track(&self.endpoints.hls_url()).await?;
        let hls_idx = self.find_track_index("hls/master.m3u8").await?;

        self.click_playlist_item(hls_idx).await?;
        self.wait_for(
            "track selected",
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |snap| snap.active_index == Some(hls_idx),
        )
        .await?;
        self.click_button("play-btn").await?;

        self.wait_for(
            "track duration known",
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |snap| snap.dur.unwrap_or(0.0) > 0.0,
        )
        .await?;

        let (count_peak, urls_peak) = self.count_web_workers().await?;
        let delta_peak = count_peak.saturating_sub(baseline);
        println!(
            "[worker_count] after track load: {count_peak} workers (+{delta_peak} \
             from baseline), urls={urls_peak:?}"
        );

        time::sleep(Duration::from_secs(10)).await;

        self.assert_motion(
            "playback after worker settle",
            Duration::from_secs(3),
            250.0,
        )
        .await?;

        let (count_steady, urls_steady) = self.count_web_workers().await?;
        let delta_steady = count_steady.saturating_sub(baseline);
        println!(
            "[worker_count] steady state: {count_steady} workers (+{delta_steady} \
             from baseline), urls={urls_steady:?}"
        );

        if delta_steady > 2 {
            return Err(format!(
                "too many workers at steady state: expected at most baseline+2 \
                 (engine + shared audio), got baseline({baseline})+{delta_steady}={count_steady}: \
                 {urls_steady:?}"
            ));
        }

        if count_peak > count_steady {
            println!(
                "[worker_count] ephemeral cleanup OK: peak={count_peak} → \
                 steady={count_steady} ({} ephemeral workers terminated)",
                count_peak - count_steady
            );
        } else {
            println!(
                "[worker_count] no ephemeral workers observed at peak \
                 (peak={count_peak}, steady={count_steady})"
            );
        }

        Ok(())
    }

    async fn save_screenshot(&self, path: &str) {
        let remaining = remaining_until(self.diagnostic_deadline());
        if remaining.is_zero() {
            return;
        }
        let _ = time::timeout(remaining, self.driver.screenshot(Path::new(path))).await;
    }

    async fn scenario_crossfade(&self, tracks: TrackIndexes) -> Result<(), String> {
        self.select_track_and_wait(tracks.hls, "HLS").await?;
        self.select_track_and_wait(tracks.mp3, "MP3").await?;
        time::sleep(Duration::from_secs(15)).await;
        self.assert_motion("crossfade stable", Duration::from_secs(3), 250.0)
            .await
    }

    async fn scenario_drm_playback(&self, tracks: TrackIndexes) -> Result<(), String> {
        self.select_track_and_wait(tracks.drm, "DRM").await?;
        self.install_console_capture().await;

        let (started, _) = self
            .check_playback_advancing(Duration::from_secs(8), consts::POLL_INTERVAL)
            .await?;
        if !started {
            return Err("drm playback did not start".to_string());
        }

        let plan = [
            (30_000.0, "drm-fwd30"),
            (60_000.0, "drm-fwd60"),
            (10_000.0, "drm-bwd10"),
        ];

        let mut failures = Vec::new();
        for (target, label) in plan {
            let (seek_ok, playback_ok) = self.drm_seek_and_verify(target, label).await?;
            if !(seek_ok && playback_ok) {
                failures.push(format!(
                    "{label}: seek_ok={seek_ok}, playback_ok={playback_ok}"
                ));
            }
        }

        if failures.is_empty() {
            return Ok(());
        }

        Err(format!("drm scenario failures:\n{}", failures.join("\n")))
    }

    async fn scenario_hls_playback(&self, tracks: TrackIndexes) -> Result<(), String> {
        self.select_track_and_wait(tracks.hls, "HLS").await?;

        let (started, _) = self
            .check_playback_advancing(Duration::from_secs(5), consts::POLL_INTERVAL)
            .await?;
        if !started {
            return Err("hls playback did not start".to_string());
        }

        let plan = [
            (30_000.0, "hls-fwd30"),
            (60_000.0, "hls-fwd60"),
            (10_000.0, "hls-bwd10"),
        ];

        let mut failures = Vec::new();
        for (target, label) in plan {
            let (seek_ok, playback_ok) = self.seek_and_verify(target, label).await?;
            if !(seek_ok && playback_ok) {
                failures.push((label, seek_ok, playback_ok));
            }
        }

        if failures.is_empty() {
            return Ok(());
        }

        Err(format!("hls scenario failures: {failures:?}"))
    }

    async fn scenario_playlist_crash(&self, tracks: TrackIndexes) -> Result<(), String> {
        for idx in [tracks.hls, tracks.mp3, tracks.hls] {
            self.click_playlist_item(idx).await?;
            time::sleep(Duration::from_millis(300)).await;
        }

        time::sleep(Duration::from_secs(5)).await;

        let count = self
            .driver
            .execute(
                "return document.querySelector('#playlist') ? document.querySelector('#playlist').children.length : -1;",
                Vec::<Value>::new(),
            )
            .await
            .map_err(|err| format!("playlist count script failed: {err}"))?
            .convert::<i64>()
            .map_err(|err| format!("playlist count conversion failed: {err}"))?;

        if count <= 0 {
            return Err(format!("playlist appears broken, children={count}"));
        }

        Ok(())
    }

    async fn scenario_seek_hang(&self, tracks: TrackIndexes) -> Result<(), String> {
        self.select_track_and_wait(tracks.mp3, "MP3").await?;

        let (started, _) = self
            .check_playback_advancing(Duration::from_secs(3), consts::POLL_INTERVAL)
            .await?;
        if !started {
            return Err("playback did not start for MP3 seek scenario".to_string());
        }

        let plan = [
            (50_000.0, "cycle1-fwd50"),
            (100_000.0, "cycle1-fwd100"),
            (12_000.0, "cycle1-bwd12"),
            (80_000.0, "cycle2-fwd80"),
            (5000.0, "cycle2-bwd5"),
        ];

        let mut failures = Vec::new();
        for (target, label) in plan {
            let (seek_ok, playback_ok) = self.seek_and_verify(target, label).await?;
            if !(seek_ok && playback_ok) {
                failures.push((label, seek_ok, playback_ok));
            }
        }

        if failures.is_empty() {
            return Ok(());
        }

        Err(format!("seek scenario failures: {failures:?}"))
    }

    async fn seek_and_verify(&self, target_ms: f64, label: &str) -> Result<(bool, bool), String> {
        self.driver
            .execute(
                "window.__player && window.__player.seek(arguments[0]);",
                vec![json!(target_ms)],
            )
            .await
            .map_err(|err| format!("seek '{label}' command failed: {err}"))?;

        let low = (target_ms - 5000.0).max(0.0);
        let high = target_ms + 15_000.0;
        let deadline = Instant::now() + Duration::from_secs(10);

        let mut seek_ok = false;
        while Instant::now() < deadline {
            time::sleep(consts::POLL_INTERVAL).await;
            let pos = self.get_position_ms().await?;
            if (low..=high).contains(&pos) {
                seek_ok = true;
                break;
            }
        }

        if !seek_ok {
            return Ok((false, false));
        }

        let (playback_ok, _) = self
            .check_playback_advancing(Duration::from_secs(3), consts::POLL_INTERVAL)
            .await?;
        Ok((true, playback_ok))
    }

    async fn seek_ratio(&self, ratio: f64, tolerance_ms: f64) -> Result<f64, String> {
        let snap = self.snapshot().await;
        let duration_ms = snap.dur.unwrap_or(0.0);
        if duration_ms <= 0.0 {
            return Err(format!("cannot seek: unknown duration; snapshot={snap:?}"));
        }

        let ratio = ratio.clamp(0.0, 1.0);
        let target = duration_ms * ratio;

        self.driver
            .execute(
                r#"
                    const slider = document.getElementById('seek-slider');
                    const target = arguments[0];
                    slider.value = String(target);
                    slider.dispatchEvent(new Event('input', { bubbles: true }));
                    slider.dispatchEvent(new Event('change', { bubbles: true }));
                "#,
                vec![json!(target)],
            )
            .await
            .map_err(|err| format!("seek via slider failed: {err}"))?;

        let reached_via_slider = self
            .wait_for(
                &format!("seek ratio {ratio:.3} via slider"),
                Duration::from_secs(12),
                Duration::from_millis(200),
                |s| (s.pos.unwrap_or(0.0) - target).abs() <= tolerance_ms,
            )
            .await
            .is_ok();
        if !reached_via_slider {
            self.driver
                .execute(
                    "window.__player && window.__player.seek(arguments[0]);",
                    vec![json!(target)],
                )
                .await
                .map_err(|err| format!("seek fallback failed: {err}"))?;

            self.wait_for(
                &format!("seek ratio {ratio:.3} via fallback"),
                Duration::from_secs(30),
                Duration::from_millis(200),
                |s| (s.pos.unwrap_or(0.0) - target).abs() <= tolerance_ms,
            )
            .await?;
        }

        Ok(target)
    }

    async fn seek_to_start_and_verify(&self, require_play_click: bool) -> Result<(), String> {
        self.seek_ratio(0.0, 2000.0).await?;

        if require_play_click {
            self.click_button("play-btn").await?;
        }

        self.wait_for(
            "position near start after seek",
            Duration::from_secs(10),
            consts::CHECK_INTERVAL,
            |snap| snap.pos.unwrap_or(0.0) <= 2500.0,
        )
        .await?;

        self.assert_motion("playback resumes from start", Duration::from_secs(3), 250.0)
            .await
    }

    async fn select_track_and_wait(&self, index: usize, label: &str) -> Result<(), String> {
        self.click_playlist_item(index).await?;

        self.wait_for(
            &format!("track {label} selected"),
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |snap| snap.active_index == Some(index),
        )
        .await?;

        self.click_button("play-btn").await?;

        self.wait_for(
            &format!("track {label} duration known"),
            self.config.wait_timeout,
            consts::CHECK_INTERVAL,
            |snap| snap.dur.unwrap_or(0.0) > 0.0,
        )
        .await?;

        self.assert_motion(
            &format!("{label} playback started"),
            Duration::from_secs(4),
            350.0,
        )
        .await
    }

    async fn set_volume_percent(&self, percent: u8) -> Result<(), String> {
        if percent > 100 {
            return Err(format!("volume percent out of range: {percent}"));
        }

        let value = f64::from(percent) / 100.0;
        self.driver
            .execute(
                r#"
                    const slider = document.getElementById('volume-slider');
                    slider.value = String(arguments[0]);
                    slider.dispatchEvent(new Event('input', { bubbles: true }));
                    slider.dispatchEvent(new Event('change', { bubbles: true }));
                "#,
                vec![json!(value)],
            )
            .await
            .map_err(|err| format!("set volume failed: {err}"))?;

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let current = self
                .driver
                .execute(
                    "return window.__player ? window.__player.volume() : -1;",
                    Vec::<Value>::new(),
                )
                .await
                .map_err(|err| format!("get volume failed: {err}"))?
                .convert::<f64>()
                .map_err(|err| format!("volume conversion failed: {err}"))?;

            if (current - value).abs() <= 0.011 {
                return Ok(());
            }
            time::sleep(consts::CHECK_INTERVAL).await;
        }

        Err(format!("volume did not reach {value} in time"))
    }

    async fn snapshot(&self) -> Snapshot {
        self.try_snapshot().await.unwrap_or_default()
    }

    async fn try_snapshot(&self) -> Result<Snapshot, String> {
        let script = r#"
            const status = document.getElementById('status')?.textContent ?? '';
            const items = [...document.querySelectorAll('#playlist li')];
            const playlist = items.map((el) => el.textContent ?? '');
            const activeIndex = items.findIndex((el) => el.classList.contains('active'));
            const out = {
                status,
                playlist,
                activeIndex: activeIndex >= 0 ? activeIndex : null,
            };
            if (window.__player) {
                out.pos = window.__player.currentTimeMs();
                out.playingRate = window.__player.playingRate();
                out.dur = window.__durationMs ?? 0;
                out.rtProcessCalls = window.__player.rtProcessCalls();
                out.rtUnderruns = window.__player.rtUnderruns();
            }
            return out;
        "#;

        let result = self
            .driver
            .execute(script, Vec::<Value>::new())
            .await
            .map_err(|err| format!("snapshot script failed: {err}"))?;
        result
            .convert::<Snapshot>()
            .map_err(|err| format!("snapshot conversion failed: {err}"))
    }

    async fn stop_and_replay_verify(&self) -> Result<(), String> {
        self.click_button("stop-btn").await?;

        self.wait_for(
            "stop state reflected",
            Duration::from_secs(10),
            consts::CHECK_INTERVAL,
            |snap| snap.status.contains("Stopped") && snap.pos.unwrap_or(0.0) <= 2500.0,
        )
        .await?;

        self.click_button("play-btn").await?;

        self.wait_for(
            "play after stop starts from beginning",
            Duration::from_secs(10),
            consts::CHECK_INTERVAL,
            |snap| snap.pos.unwrap_or(0.0) <= 4000.0,
        )
        .await?;

        self.assert_motion("stop->play restart", Duration::from_secs(3), 250.0)
            .await
    }

    async fn wait_between_switches(&self, label: &str) -> Result<(), String> {
        self.assert_motion(
            &format!("{label} stable before wait"),
            Duration::from_secs(2),
            300.0,
        )
        .await?;

        time::sleep(Duration::from_secs(self.config.switch_wait_seconds)).await;

        self.assert_motion(
            &format!("{label} stable after wait"),
            Duration::from_secs(2),
            300.0,
        )
        .await
    }

    async fn wait_for<F>(
        &self,
        description: &str,
        timeout: Duration,
        interval: Duration,
        mut condition: F,
    ) -> Result<Snapshot, String>
    where
        F: FnMut(&Snapshot) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut last = Snapshot::default();

        while Instant::now() < deadline {
            last = self.snapshot().await;
            if condition(&last) {
                return Ok(last);
            }
            time::sleep(interval).await;
        }

        Err(format!(
            "timeout waiting for {description}; last_snapshot={last:?}"
        ))
    }
}

async fn build_webdriver(
    config: &SeleniumConfig,
    endpoints: &Endpoints,
    bidi: bool,
) -> Result<WebDriver, String> {
    let driver_url = endpoints.webdriver_url();

    let driver = match config.browser {
        BrowserKind::Chrome => {
            let mut caps = DesiredCapabilities::chrome();
            for arg in [
                "--disable-background-networking",
                "--disable-extensions",
                "--no-sandbox",
                "--disable-gpu",
                "--disable-dev-shm-usage",
                "--enable-features=SharedArrayBuffer",
                "--autoplay-policy=no-user-gesture-required",
                "--mute-audio",
            ] {
                caps.add_arg(arg)
                    .map_err(|err| format!("failed to set chrome args: {err}"))?;
            }
            if config.headless {
                caps.add_arg("--headless=new")
                    .map_err(|err| format!("failed to set chrome headless: {err}"))?;
            }
            // The worker census reads BiDi realms, and the driver only serves
            // them when the session asked for a socket at New Session.
            if bidi {
                caps.enable_bidi()
                    .map_err(|err| format!("failed to ask chrome for bidi: {err}"))?;
            }
            WebDriver::new(driver_url, caps)
                .await
                .map_err(|err| format!("failed to create chrome session: {err}"))?
        }
        BrowserKind::Firefox => {
            let mut caps = DesiredCapabilities::firefox();
            if config.headless {
                caps.add_arg("-headless")
                    .map_err(|err| format!("failed to set firefox headless: {err}"))?;
            }

            let mut prefs = FirefoxPreferences::new();
            prefs
                .set("media.autoplay.default", 0)
                .map_err(|err| format!("failed to set firefox autoplay pref: {err}"))?;
            prefs
                .set("dom.workers.requestAnimationFrame", true)
                .map_err(|err| format!("failed to set firefox worker pref: {err}"))?;
            // Playback still runs and advances; only the device output is silent.
            prefs
                .set("media.volume_scale", "0.0")
                .map_err(|err| format!("failed to set firefox volume pref: {err}"))?;
            // Everything the page loads is on 127.0.0.1. A profile that
            // inherits a host proxy sends the browser's own startup traffic
            // through it, and a proxy that wants credentials opens an auth
            // prompt the headless session cannot answer.
            prefs
                .set("network.proxy.type", 0)
                .map_err(|err| format!("failed to set firefox proxy pref: {err}"))?;
            caps.set_preferences(prefs)
                .map_err(|err| format!("failed to set firefox prefs: {err}"))?;
            // geckodriver launches Firefox with a fixed `--remote-debugging-port`
            // for a BiDi session. A test that leaves that browser behind, for
            // example when the wall budget drops it mid-session, keeps the port,
            // and the next session then loses its browser mid-run. Ask for a
            // socket only where the worker census reads realms.
            if bidi {
                caps.enable_bidi()
                    .map_err(|err| format!("failed to ask firefox for bidi: {err}"))?;
            }

            WebDriver::new(driver_url, caps)
                .await
                .map_err(|err| format!("failed to create firefox session: {err}"))?
        }
    };

    driver
        .set_page_load_timeout(Duration::from_secs(60))
        .await
        .map_err(|err| format!("failed to set page load timeout: {err}"))?;
    driver
        .set_script_timeout(Duration::from_secs(30))
        .await
        .map_err(|err| format!("failed to set script timeout: {err}"))?;

    Ok(driver)
}

fn env_bool(name: &str, default: bool) -> bool {
    env::var(name).map_or(default, |raw| {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        }
    })
}

fn env_u16_opt(name: &str) -> Option<u16> {
    env::var(name)
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
}

fn env_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
}

fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .nth(3)
        .expect("test package is under tests/crates")
        .to_path_buf()
}

fn selenium_target_dir() -> PathBuf {
    let target_dir =
        env::var("CARGO_TARGET_DIR").map_or_else(|_| repo_root().join("target"), PathBuf::from);
    if target_dir.is_absolute() {
        target_dir
    } else {
        repo_root().join(target_dir)
    }
}

/// Trunk dist shared by every test in this process.
///
/// The directory is keyed by process id so two test binaries that run at once
/// do not rebuild each other's dist.
fn selenium_dist_dir() -> PathBuf {
    selenium_target_dir()
        .join("selenium-dist")
        .join(std::process::id().to_string())
}

/// Build outputs every test in this process shares.
///
/// The `test_server` binary and the trunk dist do not change between tests.
/// Building them per test took longer than the `Heavy` wall budget allows.
/// A test that budget dropped left its build running behind the next test.
static TEST_SERVER_BIN: OnceLock<Result<PathBuf, String>> = OnceLock::new();
static TRUNK_DIST: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// Run `build` once per process, in a blocking task that owns the cell.
///
/// The blocking task keeps the init alive when the awaiting test is dropped by
/// the wall budget. The next test waits for the same build instead of starting
/// a second one that competes for the cargo lock.
async fn shared_build(
    cell: &'static OnceLock<Result<PathBuf, String>>,
    build: fn() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    if let Some(done) = cell.get() {
        return done.clone();
    }

    tokio::task::spawn_blocking(move || cell.get_or_init(build).clone())
        .await
        .map_err(|err| format!("shared build task failed: {err}"))?
}

fn build_test_server() -> Result<PathBuf, String> {
    if let Some(prebuilt) = env::var_os("KITHARA_SELENIUM_TEST_SERVER") {
        let path = PathBuf::from(prebuilt);
        if path.is_file() {
            return Ok(path);
        }
    }
    let target_dir = selenium_target_dir();
    println!("[selenium] building test server");
    let mut build = Command::new("cargo");
    build
        .current_dir(repo_root())
        .args([
            "build",
            "-p",
            "kithara-integration-tests",
            "--no-default-features",
            "--features",
            "audio",
            "--bin",
            "test_server",
            "--target-dir",
        ])
        .arg(&target_dir);
    let status = build
        .status()
        .map_err(|err| format!("failed to build test server: {err}"))?;
    if !status.success() {
        return Err(format!("test server build failed: {status}"));
    }

    Ok(target_dir
        .join("debug")
        .join(format!("test_server{}", env::consts::EXE_SUFFIX)))
}

fn build_trunk_dist() -> Result<PathBuf, String> {
    if let Some(prebuilt) = env::var_os("KITHARA_SELENIUM_DIST") {
        let path = PathBuf::from(prebuilt);
        if path.is_dir() {
            return Ok(path);
        }
    }
    let dist_dir = selenium_dist_dir();
    fs::create_dir_all(&dist_dir).map_err(|err| {
        format!(
            "failed to create trunk dist directory {}: {err}",
            dist_dir.display()
        )
    })?;
    let toolchain =
        env::var("KITHARA_SELENIUM_TOOLCHAIN").unwrap_or_else(|_| "nightly".to_string());
    let mut build = Command::new("trunk");
    build
        .current_dir(repo_root().join("crates/kithara-ffi"))
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .env_remove("NO_COLOR")
        .arg("build")
        .arg("--dist")
        .arg(&dist_dir);
    // Realtime playback assertions (assert_motion, realtime seek) require
    // an optimised wasm build: our own crates intentionally stay at debug
    // opt-level, so the opt-0 audio pipeline (rubato sinc monomorphised in
    // kithara-audio) cannot sustain realtime in a debug build. Build
    // release by default; opt into debug only for fast non-realtime checks.
    if env::var("KITHARA_SELENIUM_DEBUG").is_err() {
        build.arg("--release");
    }

    println!("[selenium] building wasm with trunk");
    let status = build
        .status()
        .map_err(|err| format!("failed to run trunk build: {err}"))?;
    if !status.success() {
        return Err(format!("trunk build failed: {status}"));
    }

    Ok(dist_dir)
}

async fn http_ok(url: &str) -> bool {
    let client = Client::builder().timeout(Duration::from_secs(2)).build();

    let Ok(client) = client else {
        return false;
    };

    client
        .get(url)
        .send()
        .await
        .is_ok_and(|resp| resp.status().is_success())
}

async fn wait_url_ready(url: &str, timeout: Duration, kind: &str) -> Result<(), String> {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if http_ok(url).await {
            return Ok(());
        }
        time::sleep(consts::CHECK_INTERVAL).await;
    }

    if kind.is_empty() {
        Err(format!("timeout waiting for {url}"))
    } else {
        Err(format!("timeout waiting for {kind} {url}"))
    }
}

async fn wait_test_server_port(receiver: Receiver<u16>, timeout: Duration) -> Result<u16, String> {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        match receiver.try_recv() {
            Ok(port) => return Ok(port),
            Err(TryRecvError::Empty) => time::sleep(consts::CHECK_INTERVAL).await,
            Err(TryRecvError::Disconnected) => {
                return Err(
                    "test server stdout closed before reporting its listening port".to_string(),
                );
            }
        }
    }

    Err("timeout waiting for test server listening port".to_string())
}

/// Create a [`WasmPlayerSelenium`] session with its owning harness.
///
/// Returns both the harness and the `WebDriver` session.
/// The harness keeps the webdriver and test-server processes alive through
/// [`ChildGuard`]. It keeps the page server alive by owning it.
/// The caller must keep the harness alive for the session's lifetime and
/// drop it **after** the session is closed.
#[kithara::fixture]
async fn selenium_setup() -> (SeleniumHarness, WasmPlayerSelenium) {
    start_selenium_session(false).await
}

/// Same as [`selenium_setup`], with a `BiDi` socket for the worker census.
#[kithara::fixture]
async fn selenium_setup_bidi() -> (SeleniumHarness, WasmPlayerSelenium) {
    start_selenium_session(true).await
}

async fn start_selenium_session(bidi: bool) -> (SeleniumHarness, WasmPlayerSelenium) {
    let budget = TestBudget::Heavy
        .wall_timeout(false)
        .saturating_sub(consts::REPORT_MARGIN);
    let deadline = Instant::now() + budget;
    let config = SeleniumConfig::from_env();
    let harness = SeleniumHarness::start(config)
        .await
        .unwrap_or_else(|err| panic!("failed to start selenium harness: {err}"));

    let session = harness
        .new_session(bidi, deadline)
        .await
        .unwrap_or_else(|err| panic!("failed to create webdriver session: {err}"));

    (harness, session)
}

fn remaining_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// Run a selenium scenario with screenshot-on-failure and session cleanup.
///
/// Takes ownership of the session to make sure `close()` is always called.
/// The harness is dropped after cleanup, stopping child processes.
async fn selenium_teardown(session: WasmPlayerSelenium, name: &str, result: Result<(), String>) {
    let result = match result {
        Ok(()) => Ok(()),
        Err(err) => {
            let logs = session.collect_browser_logs().await;
            let path = format!("/tmp/wasm_{name}_failed.png");
            session.save_screenshot(&path).await;
            Err(format!("{err}\nteardown browser logs:\n{logs}"))
        }
    };
    session.close().await;
    if let Err(err) = result {
        panic!("{name} failed: {err}");
    }
}

#[kithara::test(selenium, flash(false), timeout(Heavy))]
async fn selenium_playlist_rows_survive_refresh(
    #[future(awt)] selenium_setup: (SeleniumHarness, WasmPlayerSelenium),
) {
    let (_harness, session) = selenium_setup;
    let result = async {
        session.open_player_page().await?;
        session.clear_playlist().await?;
        session.add_track(&session.endpoints.mp3_url()).await?;
        let row = session
            .driver
            .find(By::Css("#playlist li"))
            .await
            .map_err(|err| format!("playlist row not found: {err}"))?;

        session.add_track(&session.endpoints.hls_url()).await?;
        session
            .driver
            .execute("window.renderPlaylist();", Vec::<Value>::new())
            .await
            .map_err(|err| format!("playlist refresh failed: {err}"))?;
        row.click().await.map_err(|err| {
            format!("playlist refresh invalidated the native click target: {err}")
        })?;
        session
            .wait_for(
                "retained playlist row selected and playing",
                session.config.wait_timeout,
                consts::CHECK_INTERVAL,
                |snap| snap.active_index == Some(0) && snap.status.contains("Playing"),
            )
            .await?;

        session.clear_playlist().await?;
        let rows = session
            .driver
            .find_all(By::Css("#playlist li"))
            .await
            .map_err(|err| format!("cleared playlist query failed: {err}"))?;
        if !rows.is_empty() {
            return Err("cleared playlist retained rows".to_owned());
        }
        Ok(())
    }
    .await;
    selenium_teardown(session, "playlist_rows_survive_refresh", result).await;
}

enum Scenario {
    Player(PlayerScenario),
    PlaybackRate,
    Diagnostic(DiagnosticScenario),
    HlsLog,
    WorkerCount,
}

impl Scenario {
    const fn name(&self) -> &'static str {
        match self {
            Self::Player(_) => "player_scenarios",
            Self::PlaybackRate => "playback_rate",
            Self::Diagnostic(_) => "diagnostic_suite",
            Self::HlsLog => "hls_log_scenario",
            Self::WorkerCount => "worker_count",
        }
    }

    async fn run(self, session: &WasmPlayerSelenium) -> Result<(), String> {
        match self {
            Self::Player(scenario) => session.run_player_scenario(scenario).await,
            Self::PlaybackRate => session.run_playback_rate_scenario().await,
            Self::Diagnostic(scenario) => session.run_diagnostic_scenario(scenario).await,
            Self::HlsLog => session.run_hls_log_scenario().await,
            Self::WorkerCount => session.run_worker_count_scenario().await,
        }
    }
}

async fn run_scenario(setup: (SeleniumHarness, WasmPlayerSelenium), scenario: Scenario) {
    let (_harness, session) = setup;
    let name = scenario.name();
    let result = scenario.run(&session).await;
    selenium_teardown(session, name, result).await;
}

#[kithara::test(selenium, flash(false), timeout(Heavy))]
#[case::mp3(PlayerScenario::Mp3)]
#[case::hls(PlayerScenario::Hls)]
#[case::switches(PlayerScenario::Switches)]
async fn selenium_player_scenarios(
    #[future(awt)] selenium_setup: (SeleniumHarness, WasmPlayerSelenium),
    #[case] scenario: PlayerScenario,
) {
    run_scenario(selenium_setup, Scenario::Player(scenario)).await;
}

#[kithara::test(selenium, flash(false), timeout(Heavy))]
async fn selenium_playback_rate(
    #[future(awt)] selenium_setup: (SeleniumHarness, WasmPlayerSelenium),
) {
    run_scenario(selenium_setup, Scenario::PlaybackRate).await;
}

#[kithara::test(selenium, flash(false), timeout(Heavy))]
#[case::crossfade(DiagnosticScenario::Crossfade)]
#[case::seek_hang(DiagnosticScenario::SeekHang)]
#[case::playlist_crash(DiagnosticScenario::PlaylistCrash)]
#[case::hls_playback(DiagnosticScenario::HlsPlayback)]
#[case::drm_playback(DiagnosticScenario::DrmPlayback)]
async fn selenium_diagnostic_suite(
    #[future(awt)] selenium_setup: (SeleniumHarness, WasmPlayerSelenium),
    #[case] scenario: DiagnosticScenario,
) {
    run_scenario(selenium_setup, Scenario::Diagnostic(scenario)).await;
}

#[kithara::test(selenium, flash(false), timeout(Heavy))]
async fn selenium_hls_log_scenario(
    #[future(awt)] selenium_setup: (SeleniumHarness, WasmPlayerSelenium),
) {
    run_scenario(selenium_setup, Scenario::HlsLog).await;
}

/// Check Web Worker count at each lifecycle stage:
/// - After page load: 0 workers (engine starts lazily)
/// - Steady state after track load: 2 workers (engine + shared audio)
/// - Ephemeral `spawn_blocking` workers (probe/decoder) cleaned up
#[kithara::test(selenium, flash(false), timeout(Heavy))]
async fn selenium_worker_count(
    #[future(awt)] selenium_setup_bidi: (SeleniumHarness, WasmPlayerSelenium),
) {
    run_scenario(selenium_setup_bidi, Scenario::WorkerCount).await;
}

#[derive(Clone, Copy)]
enum FakeStall {
    None,
    Execute,
    Screenshot,
    Delete,
    Diagnostics,
    All,
}

struct FakeDrm {
    advancing: AtomicBool,
    clock: Mutex<(f64, Instant)>,
    stall_on_seek: bool,
}

impl FakeDrm {
    fn new(advancing: bool) -> Self {
        let now = Instant::now();
        Self {
            advancing: AtomicBool::new(advancing),
            clock: Mutex::new((0.0, now)),
            stall_on_seek: false,
        }
    }

    fn failed_seek() -> Self {
        let mut drm = Self::new(true);
        drm.stall_on_seek = true;
        drm
    }

    fn position_ms(&self) -> f64 {
        let (base, since) = *self.clock.lock();
        let elapsed = match (self.advancing.load(Ordering::SeqCst), self.stall_on_seek) {
            (true, _) => since.elapsed(),
            (false, true) => Duration::ZERO,
            (false, false) => since.elapsed().min(Duration::from_secs(4)),
        };
        base + elapsed.as_secs_f64() * 1000.0
    }

    fn seek(&self, target_ms: f64) {
        *self.clock.lock() = (target_ms, Instant::now());
    }

    fn seek_from_script(&self, target_ms: f64) {
        if self.stall_on_seek {
            self.advancing.store(false, Ordering::SeqCst);
        }
        self.seek(target_ms);
    }

    fn snapshot(&self) -> Value {
        json!({
            "status": "Ready Playing",
            "playlist": ["drm/master.m3u8"],
            "activeIndex": 0,
            "pos": self.position_ms(),
            "dur": 180_000.0,
        })
    }
}

struct FakeWebDriver {
    closed: AtomicBool,
    drm: Option<FakeDrm>,
    requests: Mutex<Vec<String>>,
    scripts: Mutex<Vec<String>>,
    stall: FakeStall,
}

fn fake_driver(stall: FakeStall, drm: Option<FakeDrm>) -> Arc<FakeWebDriver> {
    Arc::new(FakeWebDriver {
        closed: AtomicBool::new(false),
        drm,
        requests: Mutex::new(Vec::new()),
        scripts: Mutex::new(Vec::new()),
        stall,
    })
}

fn fake_element(id: &str) -> Value {
    json!({ "element-6066-11e4-a52e-4f735466cecf": id })
}

fn fake_execute_payload(body: &Bytes) -> (String, Value) {
    let payload = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    let script = payload
        .get("script")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    (script, payload)
}

fn is_diagnostic_script(script: &str) -> bool {
    script.contains("crossOriginIsolated")
        || script.contains("requestAnimationFrame")
        || script.contains("#event-log")
        || (script.contains("__consoleLogs") && script.contains("slice(-80)"))
}

fn is_snapshot_script(script: &str) -> bool {
    script.contains("getElementById('status')")
}

fn is_position_poll_script(script: &str) -> bool {
    script.contains("currentTimeMs") && !is_snapshot_script(script)
}

fn position_polling_started(fake: &FakeWebDriver) -> bool {
    fake.scripts
        .lock()
        .iter()
        .any(|script| is_position_poll_script(script))
}

fn failure_snapshot_count(fake: &FakeWebDriver) -> usize {
    let scripts = fake.scripts.lock();
    let Some(poll_at) = scripts
        .iter()
        .position(|script| is_position_poll_script(script))
    else {
        return 0;
    };
    scripts[poll_at + 1..]
        .iter()
        .filter(|script| is_snapshot_script(script))
        .count()
}

fn fake_script_value(driver: &FakeWebDriver, script: &str, payload: &Value) -> Value {
    if script.contains("__consoleLogs") && script.contains("slice(-80)") {
        return json!("live-console-capture");
    }
    if script.contains("crossOriginIsolated") {
        return json!("crossOriginIsolated=true");
    }
    if script.contains("#event-log") {
        return json!("ui-event-live");
    }
    if script.contains("requestAnimationFrame") {
        return json!("visibility=visible frames=3 over=250ms");
    }
    let Some(drm) = driver.drm.as_ref() else {
        return json!("visibility=visible frames=3 over=250ms");
    };
    if is_snapshot_script(script) {
        return drm.snapshot();
    }
    if script.contains("currentTimeMs") {
        return json!(drm.position_ms());
    }
    if script.contains(".seek(") {
        let target = payload
            .get("args")
            .and_then(Value::as_array)
            .and_then(|args| args.first())
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        drm.seek_from_script(target);
    }
    Value::Null
}

async fn fake_webdriver(
    State(driver): State<Arc<FakeWebDriver>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> impl IntoResponse {
    let path = uri.path();
    driver.requests.lock().push(format!("{method} {path}"));
    let execute = method == Method::POST
        && (path.ends_with("/execute/sync") || path.ends_with("/execute/async"));
    let (script, payload) = if execute {
        fake_execute_payload(&body)
    } else {
        (String::new(), Value::Null)
    };
    if execute {
        driver.scripts.lock().push(script.clone());
    }

    if fake_stalls(&driver, &method, path, &script) {
        std::future::pending::<()>().await;
    }

    if driver.closed.load(Ordering::SeqCst) && path != "/session" {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "value": {
                    "error": "invalid session id",
                    "message": "invalid session id",
                    "stacktrace": ""
                }
            })),
        )
            .into_response();
    }

    if method == Method::POST && path == "/session" {
        return Json(json!({
            "value": {
                "sessionId": "fake-session",
                "capabilities": { "browserName": "firefox" }
            }
        }))
        .into_response();
    }

    if method == Method::DELETE && path == "/session/fake-session" {
        driver.closed.store(true, Ordering::SeqCst);
        return Json(json!({ "value": null })).into_response();
    }

    if method == Method::GET && path.ends_with("/screenshot") {
        return Json(json!({
            "value": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        }))
        .into_response();
    }

    if method == Method::POST && path.ends_with("/elements") {
        return Json(json!({ "value": [fake_element("item-0")] })).into_response();
    }
    if method == Method::POST && path.ends_with("/element") {
        return Json(json!({ "value": fake_element("fake-btn") })).into_response();
    }
    if method == Method::POST && path.ends_with("/click") {
        if let Some(drm) = &driver.drm {
            drm.seek(0.0);
        }
        return Json(json!({ "value": null })).into_response();
    }

    if execute {
        return Json(json!({ "value": fake_script_value(&driver, &script, &payload) }))
            .into_response();
    }

    Json(json!({ "value": null })).into_response()
}

fn fake_stalls(driver: &FakeWebDriver, method: &Method, path: &str, script: &str) -> bool {
    let execute = path.ends_with("/execute/sync") || path.ends_with("/execute/async");
    match driver.stall {
        FakeStall::None => false,
        FakeStall::Execute => execute,
        FakeStall::Screenshot => path.ends_with("/screenshot"),
        FakeStall::Delete => *method == Method::DELETE && path.starts_with("/session/"),
        FakeStall::Diagnostics => {
            execute
                && (is_diagnostic_script(script)
                    || (driver.drm.is_some()
                        && is_snapshot_script(script)
                        && position_polling_started(driver)))
        }
        FakeStall::All => {
            execute
                || path.ends_with("/screenshot")
                || (*method == Method::DELETE && path.starts_with("/session/"))
        }
    }
}

async fn fake_selenium_session(
    fake: Arc<FakeWebDriver>,
    deadline: Instant,
) -> (TestHttpServer, WasmPlayerSelenium) {
    let server = TestHttpServer::new(Router::new().fallback(fake_webdriver).with_state(fake)).await;
    let driver = WebDriver::new(server.base_url().as_str(), DesiredCapabilities::firefox())
        .await
        .expect("fake WebDriver accepts a session");
    let session = WasmPlayerSelenium {
        config: SeleniumConfig::from_env(),
        deadline,
        driver,
        endpoints: Endpoints {
            test_server_port: 0,
            page_url: "http://127.0.0.1/".to_string(),
            webdriver_url: server.base_url().to_string(),
        },
    };
    (server, session)
}

fn teardown_panic_message(failure: tokio::task::JoinError) -> String {
    assert!(failure.is_panic(), "teardown panics on scenario failure");
    let payload = failure.into_panic();
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|message| (*message).to_string())
        })
        .expect("teardown panic carries a message")
}

/// Prove teardown reads logs and a screenshot while the session is alive.
#[kithara::test(selenium, flash(false), timeout(Long))]
async fn selenium_teardown_collects_before_delete() {
    let fake = fake_driver(FakeStall::None, None);
    let deadline = Instant::now() + TestBudget::Long.wall_timeout(false);
    let (_server, session) = fake_selenium_session(Arc::clone(&fake), deadline).await;

    let failure = tokio::task::spawn(async move {
        selenium_teardown(
            session,
            "fake_webdriver_teardown",
            Err("contract failure".to_string()),
        )
        .await;
    })
    .await
    .expect_err("failed teardown panics");
    let message = teardown_panic_message(failure);
    assert!(
        message.contains("contract failure"),
        "panic keeps the scenario error: {message}"
    );
    assert!(
        message.contains("live-console-capture"),
        "panic keeps logs collected while the session lived: {message}"
    );

    let requests = fake.requests.lock().clone();
    let delete_at = requests
        .iter()
        .position(|request| request.starts_with("DELETE "))
        .expect("teardown deletes the session");
    let before_delete = &requests[..delete_at];
    assert!(
        before_delete
            .iter()
            .any(|request| request.contains("/execute/sync")),
        "execute/sync runs before DELETE: {requests:?}"
    );
    assert!(
        before_delete
            .iter()
            .any(|request| request.contains("/execute/async")),
        "execute/async runs before DELETE: {requests:?}"
    );
    assert!(
        before_delete
            .iter()
            .any(|request| request.contains("/screenshot")),
        "screenshot runs before DELETE: {requests:?}"
    );
    assert!(
        requests[delete_at + 1..]
            .iter()
            .all(|request| !request.contains("/execute/") && !request.contains("/screenshot")),
        "no log or screenshot command follows DELETE: {requests:?}"
    );

    let _ = fs::remove_file("/tmp/wasm_fake_webdriver_teardown_failed.png");
}

/// A stalled driver keeps the scenario failure and still tries DELETE.
#[kithara::test(selenium, flash(false), timeout(Long))]
#[case::execute(FakeStall::Execute, "execute")]
#[case::screenshot(FakeStall::Screenshot, "screenshot")]
#[case::delete(FakeStall::Delete, "delete")]
async fn selenium_teardown_bounds_stalled_webdriver(#[case] stall: FakeStall, #[case] stage: &str) {
    let fake = fake_driver(stall, None);
    let budget = Duration::from_secs(8);
    let origin = Instant::now();
    let deadline = origin + budget;
    let (_server, session) = fake_selenium_session(Arc::clone(&fake), deadline).await;
    let name = format!("fake_webdriver_stall_{stage}");

    let failure = tokio::task::spawn(async move {
        selenium_teardown(session, &name, Err("contract failure".to_string())).await;
    })
    .await
    .expect_err("failed teardown panics");
    let elapsed = origin.elapsed();
    let message = teardown_panic_message(failure);
    assert!(
        elapsed < budget + Duration::from_secs(1),
        "stalled {stage} teardown stayed inside the session deadline: {elapsed:?}"
    );
    assert!(
        message.contains("contract failure"),
        "panic keeps the scenario error: {message}"
    );

    let requests = fake.requests.lock().clone();
    match stall {
        FakeStall::Execute => assert!(
            requests.iter().any(|request| {
                request.contains("/execute/sync") || request.contains("/execute/async")
            }),
            "teardown tries execute before giving up: {requests:?}"
        ),
        FakeStall::Screenshot => assert!(
            requests
                .iter()
                .any(|request| request.contains("/screenshot")),
            "teardown tries screenshot before giving up: {requests:?}"
        ),
        FakeStall::Delete | FakeStall::None | FakeStall::All | FakeStall::Diagnostics => {}
    }
    assert!(
        requests
            .iter()
            .any(|request| request.starts_with("DELETE ")),
        "teardown tries DELETE after a stalled {stage}: {requests:?}"
    );

    let _ = fs::remove_file(format!("/tmp/wasm_fake_webdriver_stall_{stage}_failed.png"));
}

/// Prove an expired deadline keeps the scenario failure and does not wait.
#[kithara::test(selenium, flash(false), timeout(Long))]
async fn selenium_teardown_expired_deadline_keeps_failure() {
    let fake = fake_driver(FakeStall::All, None);
    let deadline = Instant::now();
    let (_server, session) = fake_selenium_session(Arc::clone(&fake), deadline).await;
    let started = Instant::now();

    let failure = tokio::task::spawn(async move {
        selenium_teardown(
            session,
            "fake_webdriver_expired",
            Err("contract failure".to_string()),
        )
        .await;
    })
    .await
    .expect_err("failed teardown panics");
    let elapsed = started.elapsed();
    let message = teardown_panic_message(failure);
    assert!(
        elapsed < Duration::from_secs(1),
        "expired teardown did not extend the deadline: {elapsed:?}"
    );
    assert!(
        message.contains("contract failure"),
        "panic keeps the scenario error: {message}"
    );

    let _ = fs::remove_file("/tmp/wasm_fake_webdriver_expired_failed.png");
}

fn drm_tracks() -> TrackIndexes {
    TrackIndexes {
        drm: 0,
        hls: 1,
        mp3: 2,
    }
}

fn diagnostic_script_count(fake: &FakeWebDriver) -> usize {
    fake.scripts
        .lock()
        .iter()
        .filter(|script| is_diagnostic_script(script))
        .count()
}

/// A successful DRM scenario does not collect browser logs.
#[kithara::test(selenium, flash(false), timeout(Heavy))]
async fn selenium_drm_success_skips_diagnostic_collection() {
    let fake = fake_driver(FakeStall::Diagnostics, Some(FakeDrm::new(true)));
    let budget = Duration::from_secs(60);
    let origin = Instant::now();
    let deadline = origin + budget;
    let (_server, session) = fake_selenium_session(Arc::clone(&fake), deadline).await;

    let result = session.scenario_drm_playback(drm_tracks()).await;
    assert!(result.is_ok(), "fake DRM playback succeeds: {result:?}");
    selenium_teardown(session, "fake_drm_success", result).await;
    let elapsed = origin.elapsed();
    assert!(
        elapsed < budget + Duration::from_secs(1),
        "successful DRM stayed inside the session deadline: {elapsed:?}"
    );
    assert_eq!(
        diagnostic_script_count(&fake),
        0,
        "successful DRM does not collect diagnostics: {:?}",
        fake.scripts.lock().clone()
    );
    let requests = fake.requests.lock().clone();
    assert!(
        requests
            .iter()
            .any(|request| request.starts_with("DELETE ")),
        "successful DRM teardown deletes the session: {requests:?}"
    );
}

/// A failed DRM scenario does not await a failure-only snapshot.
#[kithara::test(selenium, flash(false), timeout(Heavy))]
#[case::playback(false, "drm playback did not start", 30, 20)]
#[case::seek(true, "drm scenario failures", 60, 50)]
async fn selenium_drm_failure_bounds_stalled_diagnostics(
    #[case] failed_seek: bool,
    #[case] expected_failure: &str,
    #[case] budget_secs: u64,
    #[case] scenario_budget_secs: u64,
) {
    let drm = if failed_seek {
        FakeDrm::failed_seek()
    } else {
        FakeDrm::new(false)
    };
    let fake = fake_driver(FakeStall::Diagnostics, Some(drm));
    let budget = Duration::from_secs(budget_secs);
    let origin = Instant::now();
    let deadline = origin + budget;
    let (_server, session) = fake_selenium_session(Arc::clone(&fake), deadline).await;
    let scenario_elapsed = Arc::new(Mutex::new(Duration::ZERO));
    let recorded = Arc::clone(&scenario_elapsed);

    let failure = tokio::task::spawn(async move {
        let started = Instant::now();
        let result = session.scenario_drm_playback(drm_tracks()).await;
        *recorded.lock() = started.elapsed();
        selenium_teardown(session, "fake_drm_failure", result).await;
    })
    .await
    .expect_err("failed DRM teardown panics");
    let elapsed = origin.elapsed();
    let scenario_elapsed = *scenario_elapsed.lock();
    let message = teardown_panic_message(failure);
    assert!(
        scenario_elapsed < Duration::from_secs(scenario_budget_secs),
        "DRM failure reached teardown without diagnostic collection: {scenario_elapsed:?}"
    );
    assert!(
        elapsed < budget + Duration::from_secs(1),
        "stalled DRM teardown stayed inside the session deadline: {elapsed:?}"
    );
    assert!(
        message.contains(expected_failure),
        "panic keeps the DRM scenario error: {message}"
    );
    assert!(
        message.contains("teardown browser logs"),
        "teardown owns the diagnostic report: {message}"
    );
    assert!(
        position_polling_started(&fake),
        "position polling must arm the snapshot stall"
    );
    assert!(
        fake.scripts
            .lock()
            .iter()
            .any(|script| is_snapshot_script(script)),
        "selection must still use functional snapshots"
    );
    assert_eq!(
        failure_snapshot_count(&fake),
        0,
        "failure-only snapshots must not block teardown"
    );
    assert_eq!(
        diagnostic_script_count(&fake),
        1,
        "failed DRM collects diagnostics once: {:?}",
        fake.scripts.lock().clone()
    );

    let requests = fake.requests.lock().clone();
    assert!(
        requests
            .iter()
            .any(|request| request.starts_with("DELETE ")),
        "failed DRM teardown tries DELETE after stalled diagnostics: {requests:?}"
    );

    let _ = fs::remove_file("/tmp/wasm_fake_drm_failure_failed.png");
}
