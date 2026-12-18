use std::env;

use axum::{Router, middleware, routing::get};
use kithara::{
    download::{Downloader, DownloaderConfig},
    net::{HttpClient, HttpTransport, NetOptions},
    platform::{CancelToken, sync::Arc},
};
use kithara_test_fixtures::{Mp3Shape, SignalAsset, assets::by_name};
use kithara_test_utils::{TestHttpServer, cancel_token};
use tower_http::cors::CorsLayer;
use url::Url;

use crate::{
    routes::{assets, behavior, control, signal, store, stream},
    test_server::{CreateHlsError, CreatedHls, HlsFixtureBuilder},
    test_server_state::{
        Content, Delivery, FixtureBehavior, Gate, InitGate, NetworkMode, SegmentGate,
        TestServerState,
    },
};

/// Facade over the process-global shared test server.
pub struct TestServerHelper {
    state: Arc<TestServerState>,
    base_url: Url,
}

impl TestServerHelper {
    /// Borrow the process-global server's state and base URL.
    pub async fn new() -> Self {
        let shared = crate::test_server::shared();
        Self {
            state: Arc::clone(&shared.state),
            base_url: shared.base_url.clone(),
        }
    }

    /// Build a URL for a static test asset.
    #[must_use]
    pub fn asset(&self, name: &str) -> Url {
        let trimmed = name.trim_start_matches('/');
        self.url(&format!("/assets/{trimmed}"))
    }

    /// Base URL of this server.
    #[must_use]
    pub const fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Register an HLS fixture from a builder, storing media blobs in the server.
    ///
    /// # Errors
    ///
    /// Returns [`CreateHlsError`] if inserting the resolved spec fails.
    pub async fn create_hls(
        &self,
        builder: HlsFixtureBuilder,
    ) -> Result<CreatedHls, CreateHlsError> {
        let fixture = Arc::new(builder.clone());
        let spec =
            builder.into_spec_with_blob_registrar(|bytes| self.state.register_hls_blob(bytes));
        let token = self.state.insert_hls_spec(spec)?;
        Ok(CreatedHls::new(self.base_url().clone(), token, fixture))
    }

    pub(crate) const fn for_server(state: Arc<TestServerState>, base_url: Url) -> Self {
        Self { state, base_url }
    }

    /// Serve this fixture's routes in memory through the normal HTTP client policies.
    #[must_use]
    pub fn modeled_client(&self, options: NetOptions, cancel: CancelToken) -> HttpClient {
        HttpClient::new_with_transport(options, self.modeled_transport(Router::new()), cancel)
    }

    /// Download fixture media through the modeled router with the default HTTP policy.
    #[must_use]
    pub fn modeled_downloader(&self) -> Downloader {
        Downloader::new(
            DownloaderConfig::for_client(
                self.modeled_client(NetOptions::default(), cancel_token()),
            )
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
        )
    }

    /// Serve fixture media and additional application routes on the modeled transport.
    #[must_use]
    pub fn modeled_transport(&self, routes: Router) -> impl HttpTransport + use<> {
        super::modeled::Transport::new(
            router(Arc::clone(&self.state)).merge(routes),
            self.base_url.origin(),
        )
    }

    /// Register a fixture behavior and return a handle exposing its URL and
    /// in-process request count.
    #[must_use]
    pub fn register_behavior(&self, behavior: FixtureBehavior) -> BehaviorHandle {
        let token = self.state.insert_behavior(behavior);
        BehaviorHandle {
            token,
            state: Arc::clone(&self.state),
            base_url: self.base_url.clone(),
        }
    }

    /// Register a withhold gate for the init (`EXT-X-MAP`) segment of one
    /// variant of the fixture behind `hls_token`, returning a handle that
    /// releases it and reports how many init GETs it has parked. The matching
    /// init GET response is withheld until [`InitGateHandle::release`].
    ///
    /// The off-RT blocking preparation read (`PlayWorker::load`, inside
    /// `Resource::new`) reads the init body, so a held init gate parks that read
    /// and keeps the owning track's loader in `TrackStatus::Loading` — a
    /// release-driven lever (no timers, no wall-clock segment delays) for "this
    /// track is still constructing" scenarios.
    #[must_use]
    pub fn register_init_gate(&self, hls_token: &str, variant: usize) -> InitGateHandle {
        let gate = self.state.register_init_gate(hls_token, variant);
        InitGateHandle { gate }
    }

    /// Withhold one media-playlist response until release or handle drop.
    #[must_use]
    pub fn register_media_playlist_gate(
        &self,
        hls_token: &str,
        variant: usize,
    ) -> MediaPlaylistGateHandle {
        MediaPlaylistGateHandle {
            gate: self.state.register_media_playlist_gate(hls_token, variant),
        }
    }

    /// Register a withhold gate for one media segment of the fixture behind
    /// `hls_token`, returning a handle that releases it and reports how many
    /// segment GETs it has parked. The matching GET response is withheld until
    /// [`SegmentGateHandle::release`] — a deterministic, release-driven seam
    /// (no timers) for "this segment has not arrived yet" scenarios.
    #[must_use]
    pub fn register_segment_gate(
        &self,
        hls_token: &str,
        variant: usize,
        segment: usize,
    ) -> SegmentGateHandle {
        let gate = self
            .state
            .register_segment_gate(hls_token, variant, segment);
        SegmentGateHandle { gate }
    }

    /// Serve the process-global server's routes in memory through the normal
    /// HTTP client policies, for callers that hold no helper.
    #[must_use]
    pub fn shared_client(options: NetOptions, cancel: CancelToken) -> HttpClient {
        let shared = crate::test_server::shared();
        Self::for_server(Arc::clone(&shared.state), shared.base_url.clone())
            .modeled_client(options, cancel)
    }

    /// URL of one build-time generated signal body.
    #[must_use]
    pub fn signal(&self, asset: SignalAsset) -> Url {
        self.url(&asset.path())
    }

    /// URL of one build-time generated signal body, served in `shape`.
    ///
    /// The generator always writes a Xing/Info frame; real CBR content often
    /// has none, which leaves its byte length as the only record of duration.
    /// The stored body is the tagged shape, so any other shape is reshaped
    /// here and served through a registered behavior over the same
    /// range-capable route.
    #[must_use]
    pub fn signal_in(&self, asset: SignalAsset, shape: Mp3Shape) -> Url {
        if shape == Mp3Shape::Tagged {
            return self.signal(asset);
        }
        let generated = by_name(asset.name()).expect("asset name comes from the generator");
        let handle = self.register_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(shape.apply(generated.bytes())),
                content_type: Some(generated.entry().content_type),
            },
            delivery: Delivery::Range,
        });
        handle.child_url(&format!("{}.{}", asset.name(), asset.ext()))
    }

    /// Size-probes (`HEAD` + single-byte ranged `GET`) the server has served
    /// for one `(hls token, variant, segment)`. Always live (no gate needed),
    /// so a test can observe the up-front size-estimation storm at
    /// `PlayWorker::load` versus the lazy per-segment resolve.
    #[must_use]
    pub fn size_probe_count(&self, hls_token: &str, variant: usize, segment: usize) -> u64 {
        self.state.size_probe_count(hls_token, variant, segment)
    }

    /// Build a URL for one generated body exposed via a path with no file
    /// extension — `/streamhq?name=...`. Mirrors the production
    /// `cdn-edge.zvq.me/track/streamhq?id=*` shape so tests can pin that
    /// the decoder doesn't rely on extension-based mime sniffing.
    #[must_use]
    pub fn streamhq(&self, asset: SignalAsset) -> Url {
        self.url(&format!("/streamhq?name={}.{}", asset.name(), asset.ext()))
    }

    /// Size-probes served across every segment of every variant of `hls`.
    #[must_use]
    pub fn total_size_probe_count(&self, hls: &CreatedHls) -> u64 {
        (0..hls.spec().variant_count)
            .map(|variant| self.variant_size_probe_count(hls, variant))
            .sum()
    }

    /// Build an arbitrary URL on this server.
    #[must_use]
    pub fn url(&self, path: &str) -> Url {
        self.base_url.join(path).expect("join server URL path")
    }

    /// Size-probes served across every segment of one variant of `hls`.
    #[must_use]
    pub fn variant_size_probe_count(&self, hls: &CreatedHls, variant: usize) -> u64 {
        (0..hls.spec().segments_per_variant)
            .map(|segment| self.size_probe_count(hls.token(), variant, segment))
            .sum()
    }
}

/// A test server private to one test: its own port, its own [`TestServerState`].
///
/// Reachability is server-wide — the guard in front of every data route reads
/// one flag — so a test that takes the network down must not share a server with
/// anything else. On the process-global server ([`TestServerHelper::new`]) that
/// outage answers every parallel sibling's request with `503`, and the siblings
/// fail on preconditions that have nothing to do with what they assert.
///
/// Owning the switch here rather than on [`TestServerHelper`] is what keeps that
/// from coming back: the shared helper has no way to take a server offline.
///
/// Dropping this shuts its server down.
pub struct PrivateTestServer {
    state: Arc<TestServerState>,
    server: TestHttpServer,
}

impl PrivateTestServer {
    /// A helper bound to this private server instead of the shared one.
    #[must_use]
    pub fn helper(&self) -> TestServerHelper {
        TestServerHelper::for_server(Arc::clone(&self.state), self.server.base_url().clone())
    }

    /// Lower or raise this server's reachability switch.
    ///
    /// In-process counterpart of `POST /control/network`.
    pub fn set_network_mode(&self, mode: NetworkMode) {
        self.state.set_network_mode(mode);
    }

    /// Start a server private to this test on its own loopback port.
    pub async fn start() -> Self {
        let state = TestServerState::new();
        let server = TestHttpServer::new(router(Arc::clone(&state))).await;
        Self { state, server }
    }
}

/// Handle to a registered init-segment withhold gate on the shared server.
#[derive(Clone)]
pub struct InitGateHandle {
    gate: Arc<InitGate>,
}

impl InitGateHandle {
    delegate::delegate! {
        to self.gate {
            /// Release the withheld init segment so its parked GET (body) response
            /// completes, letting `Hls::create` (and the owning track's loader) proceed.
            pub fn release(&self);
            /// Number of init GET (body) requests this gate has parked, observed
            /// in-process.
            #[must_use]
            pub fn requested(&self) -> u64;
        }
    }
}

/// A media-playlist response gate that releases on drop.
pub struct MediaPlaylistGateHandle {
    gate: Arc<Gate>,
}

impl MediaPlaylistGateHandle {
    delegate::delegate! {
        to self.gate {
            /// Release the withheld media-playlist response.
            pub fn release(&self);
            /// Number of matching GET handlers that reached the gate.
            #[must_use]
            pub fn requested(&self) -> u64;
        }
    }
}

impl Drop for MediaPlaylistGateHandle {
    fn drop(&mut self) {
        self.gate.release();
    }
}

/// Handle to a registered segment withhold gate on the shared server.
#[derive(Clone)]
pub struct SegmentGateHandle {
    gate: Arc<SegmentGate>,
}

impl SegmentGateHandle {
    delegate::delegate! {
        to self.gate {
            /// Release the withheld segment so its parked GET (body) response completes.
            pub fn release(&self);
            /// Number of segment GET (body) requests this gate has parked, observed
            /// in-process.
            #[must_use]
            pub fn requested(&self) -> u64;
            /// Withhold the segment's size: subsequent HEAD (size) requests report
            /// `Content-Length: 0`, so the up-front size-estimation pass learns a zero
            /// size for it. Models "seek before this segment's size is known".
            /// Independent of the body [`Self::release`] withhold.
            pub fn withhold_head(&self);
            /// Reveal the true size on subsequent HEAD (size) requests.
            pub fn release_head(&self);
            /// Number of HEAD (size) requests this gate has observed in-process.
            #[must_use]
            pub fn head_requested(&self) -> u64;
        }
    }
}

/// Handle to a registered fixture behavior on the shared server.
#[derive(Clone)]
pub struct BehaviorHandle {
    state: Arc<TestServerState>,
    base_url: Url,
    token: String,
}

impl BehaviorHandle {
    /// URL on the same fixture with an arbitrary trailing path (e.g. to give the
    /// decoder a file-extension hint via the last path segment).
    #[must_use]
    pub fn child_url(&self, rest: &str) -> Url {
        self.base_url
            .join(&format!(
                "/behavior/{}/{}",
                self.token,
                rest.trim_start_matches('/')
            ))
            .expect("join behavior child url")
    }

    /// Number of requests this behavior has served, observed in-process.
    #[must_use]
    pub fn request_count(&self) -> u64 {
        self.state.behavior_hits(&self.token).unwrap_or(0)
    }

    /// URL that dispatches to this behavior.
    #[must_use]
    pub fn url(&self) -> Url {
        self.base_url
            .join(&format!("/behavior/{}", self.token))
            .expect("join behavior url")
    }

    /// Wait until at least one response body is withheld at this behavior's gate.
    pub async fn wait_until_body_pending(&self) {
        self.state
            .behavior_body_gate(&self.token)
            .expect("the behavior uses gated delivery")
            .wait_until_pending()
            .await;
    }

    /// Wait until at least one response body has reached this behavior's gate.
    pub async fn wait_until_body_reached(&self) {
        self.state
            .behavior_body_gate(&self.token)
            .expect("the behavior uses gated delivery")
            .wait_until_reached()
            .await;
    }

    delegate::delegate! {
        to self.state
            .behavior_body_gate(&self.token)
            .expect("the behavior uses gated delivery") {
            /// Number of response bodies currently withheld after their prefixes.
            #[must_use]
            #[call(pending)]
            pub fn body_pending(&self) -> usize;
            /// Total number of response bodies that have reached this gate.
            #[must_use]
            #[call(reached)]
            pub fn body_reached(&self) -> u64;
            /// Whether this gate has been released.
            #[must_use]
            #[call(is_released)]
            pub fn body_released(&self) -> bool;
            /// Finish gated bodies; an offline server truncates responses already in flight.
            #[call(release)]
            pub fn release_body(&self);
        }
    }
}

async fn health() -> &'static str {
    "ok"
}

/// First stdout line of the standalone server, followed by the base URL it
/// bound. The harness that spawns the process reads the address from here, so
/// the wording is a contract with `xtask`: `TEST_SERVER_PORT=0` asks the OS for
/// a port, and this line is the only place the answer is published.
const STARTUP_RECORD: &str = "test server listening on";

/// Start the server as a standalone process (used by the `test_server` binary).
pub async fn run_test_server() {
    let port: u16 = env::var("TEST_SERVER_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3444);
    let state = TestServerState::new();
    let routes = router(state);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let routes = routes.merge(crate::pcm_oracle::router());
    let mut server = TestHttpServer::bind(&format!("127.0.0.1:{port}"), routes).await;
    println!("{STARTUP_RECORD} {}", server.base_url());
    server.completion().await;
}

pub(crate) fn router(state: Arc<TestServerState>) -> Router {
    Router::<Arc<TestServerState>>::new()
        .route("/health", get(health))
        .merge(assets::router())
        .merge(behavior::router())
        .merge(signal::router())
        .merge(store::router())
        .merge(stream::router())
        .merge(crate::routes::token::router())
        .merge(control::router())
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            control::network_guard,
        ))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use kithara::platform::time::{Duration, Instant};

    use super::{Content, Delivery, FixtureBehavior, HlsFixtureBuilder, TestServerHelper};
    use crate::{fixture_protocol::DelayRule, kithara};

    #[kithara::test(tokio)]
    async fn two_helpers_share_one_base_url() {
        let a = TestServerHelper::new().await;
        let b = TestServerHelper::new().await;
        assert_eq!(
            a.base_url(),
            b.base_url(),
            "all helpers reuse the shared server"
        );
    }

    #[kithara::test(tokio)]
    async fn behavior_handle_reports_in_process_count() {
        let helper = TestServerHelper::new().await;
        let handle = helper.register_behavior(FixtureBehavior {
            content: Content::Status(404),
            delivery: Delivery::Normal,
        });
        assert_eq!(handle.request_count(), 0);
        let _ = reqwest::get(handle.url()).await.unwrap();
        assert_eq!(handle.request_count(), 1);
    }

    #[kithara::test(tokio, flash(false), timeout(Long))]
    async fn repeated_segment_gets_each_observe_configured_delay() {
        check_repeated_segment_delay().await;
    }

    #[kithara::test(tokio, flash(true))]
    async fn repeated_segment_gets_each_observe_virtual_delay() {
        check_repeated_segment_delay().await;
    }

    #[kithara::flash(true)]
    async fn check_repeated_segment_delay() {
        const DELAY_MS: u64 = 250;
        let helper = TestServerHelper::new().await;
        let created = helper
            .create_hls(
                HlsFixtureBuilder::new()
                    .variant_count(2)
                    .segments_per_variant(2)
                    .push_delay_rule(DelayRule {
                        variant: Some(1),
                        segment_eq: Some(1),
                        delay_ms: DELAY_MS,
                        ..DelayRule::default()
                    }),
            )
            .await
            .unwrap();
        let delay = Duration::from_millis(DELAY_MS);
        let client = reqwest::Client::new();
        for request in 0..2 {
            let started = Instant::now();
            let response = client.get(created.segment_url(1, 1)).send().await.unwrap();
            assert!(response.status().is_success());
            assert!(!response.bytes().await.unwrap().is_empty());
            assert!(
                started.elapsed() >= delay,
                "GET {request} bypassed the configured response delay"
            );
        }
    }
}
