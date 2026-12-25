use std::{
    collections::HashMap,
    panic::Location,
    sync::{
        RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use kithara::platform::{
    flash,
    sync::Arc,
    time::{Duration, sleep},
    tokio::sync::watch,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    hls_spec::{HlsSpecError, ResolvedHlsSpec, parse_hls_spec_with, resolve_hls_spec_with},
    hls_stream::{GeneratedHls, GeneratedHlsCache, load_hls},
    hls_url::HlsSpec,
};

#[derive(Clone)]
pub enum Content {
    HtmlError(&'static str),
    Status(u16),
    StaticBytes {
        bytes: Arc<Vec<u8>>,
        content_type: Option<&'static str>,
    },
}

#[derive(Clone)]
pub enum Delivery {
    Normal,
    Range,
    EarlyClose {
        after_bytes: usize,
    },
    /// Sends `200 OK` headers and `after_bytes`, then stalls indefinitely.
    StallAfter {
        after_bytes: usize,
    },
    Throttle {
        chunk: usize,
        delay_ms: u64,
    },
    /// Deliver a prefix, then withhold the remaining body until the test releases it.
    Gated {
        after_bytes: usize,
    },
}

/// How data routes respond during a server-wide outage.
/// Distinct error classes drive different client recovery paths.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    Online,
    /// Reachable server returning `503` on every data route.
    Unavailable,
    /// Truncates responses short of `Content-Length` to trigger transport errors.
    /// The listener stays bound; this models the error class, not kernel refusal.
    TransportFailure,
}

#[derive(Clone)]
pub struct FixtureBehavior {
    pub content: Content,
    pub delivery: Delivery,
}

struct BehaviorEntry {
    behavior: FixtureBehavior,
    hits: AtomicU64,
    start_hits: AtomicU64,
    body_gate: Option<Arc<Gate>>,
}

pub(crate) struct Gate {
    released: watch::Sender<bool>,
    arrived: watch::Sender<()>,
    requested: AtomicU64,
    reached: AtomicU64,
}

impl Gate {
    fn new() -> Self {
        let (released, _rx) = watch::channel(false);
        let (arrived, _rx) = watch::channel(());
        Self {
            released,
            arrived,
            requested: AtomicU64::new(0),
            reached: AtomicU64::new(0),
        }
    }

    pub(crate) fn mark_requested(&self) {
        self.requested.fetch_add(1, Ordering::Relaxed);
    }

    delegate::delegate! {
        to self.released {
            #[call(receiver_count)]
            pub(crate) fn pending(&self) -> usize;
            #[expr(*$)]
            #[call(borrow)]
            pub(crate) fn is_released(&self) -> bool;
        }
    }

    pub(crate) fn reached(&self) -> u64 {
        self.reached.load(Ordering::Acquire)
    }

    pub(crate) fn release(&self) {
        self.released.send_replace(true);
    }

    pub(crate) fn requested(&self) -> u64 {
        self.requested.load(Ordering::Relaxed)
    }

    pub(crate) async fn wait_until_pending(&self) {
        let mut rx = self.arrived.subscribe();
        let _ = rx.wait_for(|()| self.pending() > 0).await;
    }

    pub(crate) async fn wait_until_reached(&self) {
        let mut rx = self.arrived.subscribe();
        let _ = rx.wait_for(|()| self.reached() > 0).await;
    }

    pub(crate) async fn wait_until_released(&self) {
        let mut rx = self.released.subscribe();
        self.reached.fetch_add(1, Ordering::AcqRel);
        self.arrived.send_replace(());
        let _ = rx.wait_for(|released| *released).await;
    }
}

/// Withhold gate for one `(hls token, variant, segment)` in `TestServerState`.
///
/// - `released`: parks segment GETs until released.
/// - `head_withheld`: makes `HEAD` report `Content-Length: 0`.
#[derive(derive_more::Deref)]
pub(crate) struct SegmentGate {
    #[deref]
    body: Gate,
    head_withheld: AtomicBool,
    head_requested: AtomicU64,
}

impl SegmentGate {
    fn new() -> Self {
        Self {
            body: Gate::new(),
            head_withheld: AtomicBool::new(false),
            head_requested: AtomicU64::new(0),
        }
    }

    pub(crate) fn head_is_withheld(&self) -> bool {
        self.head_withheld.load(Ordering::Relaxed)
    }

    pub(crate) fn head_requested(&self) -> u64 {
        self.head_requested.load(Ordering::Relaxed)
    }

    pub(crate) fn mark_head_requested(&self) {
        self.head_requested.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn release_head(&self) {
        self.head_withheld.store(false, Ordering::Relaxed);
    }

    /// Reports `Content-Length: 0` on `HEAD` until [`Self::release_head`].
    pub(crate) fn withhold_head(&self) {
        self.head_withheld.store(true, Ordering::Relaxed);
    }
}

fn segment_gate_key(hls_token: &str, variant: usize, segment: usize) -> String {
    format!("{hls_token}|v{variant}|s{segment}")
}

fn size_probe_key(hls_token: &str, variant: usize, segment: usize) -> String {
    format!("{hls_token}|v{variant}|s{segment}|probe")
}

/// Withhold gate for one `(hls token, variant)` init (`EXT-X-MAP`) segment.
/// Parks the init GET on `released`, keeping the track loader in `Loading`.
pub(crate) type InitGate = Gate;

fn init_gate_key(hls_token: &str, variant: usize) -> String {
    format!("{hls_token}|v{variant}|init")
}

struct RegisteredHls {
    fixture: Arc<GeneratedHls>,
    flash: bool,
}

#[kithara::flash(true)]
async fn response_delay(duration: Duration) {
    sleep(duration).await;
}

type GateMap<T> = RwLock<HashMap<String, Arc<T>>>;

fn register_gate<T>(map: &GateMap<T>, key: String, gate: T) -> Arc<T> {
    let gate = Arc::new(gate);
    map.write()
        .expect("gate map poisoned")
        .insert(key, Arc::clone(&gate));
    gate
}

fn get_gate<T>(map: &GateMap<T>, key: &str) -> Option<Arc<T>> {
    map.read()
        .expect("gate map poisoned")
        .get(key)
        .map(Arc::clone)
}

pub(crate) struct TestServerState {
    hls_cache: GeneratedHlsCache,
    hls_blobs: RwLock<HashMap<String, Arc<Vec<u8>>>>,
    tokens: RwLock<HashMap<String, RegisteredHls>>,
    behaviors: RwLock<HashMap<String, Arc<BehaviorEntry>>>,
    segment_gates: GateMap<SegmentGate>,
    init_gates: GateMap<InitGate>,
    media_playlist_gates: GateMap<Gate>,
    /// Count of `HEAD` and `Range: bytes=0-0` probes per `(hls token, variant, segment)`.
    size_probes: RwLock<HashMap<String, AtomicU64>>,
    /// Server-wide outage switch; only `PrivateTestServer` can leave `NetworkMode::Online`.
    network_mode: RwLock<NetworkMode>,
}

impl TestServerState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            tokens: RwLock::new(HashMap::new()),
            hls_cache: RwLock::new(HashMap::new()),
            hls_blobs: RwLock::new(HashMap::new()),
            behaviors: RwLock::new(HashMap::new()),
            segment_gates: GateMap::default(),
            init_gates: GateMap::default(),
            media_playlist_gates: GateMap::default(),
            size_probes: RwLock::new(HashMap::new()),
            network_mode: RwLock::new(NetworkMode::Online),
        })
    }

    pub(crate) fn behavior_body_gate(&self, token: &str) -> Option<Arc<Gate>> {
        self.behaviors
            .read()
            .expect("behaviors poisoned")
            .get(token)?
            .body_gate
            .clone()
    }

    pub(crate) fn behavior_hits(&self, token: &str) -> Option<u64> {
        let map = self.behaviors.read().expect("behaviors poisoned");
        map.get(token).map(|e| e.hits.load(Ordering::Relaxed))
    }

    pub(crate) fn behavior_start_hits(&self, token: &str) -> Option<u64> {
        let map = self.behaviors.read().expect("behaviors poisoned");
        map.get(token).map(|e| e.start_hits.load(Ordering::Relaxed))
    }

    pub(crate) fn bump_behavior(&self, token: &str, range_start: Option<u64>) -> u64 {
        let map = self.behaviors.read().expect("behaviors poisoned");
        match map.get(token) {
            Some(e) => {
                if range_start.unwrap_or(0) == 0 {
                    e.start_hits.fetch_add(1, Ordering::Relaxed);
                }
                e.hits.fetch_add(1, Ordering::Relaxed) + 1
            }
            None => 0,
        }
    }

    pub(crate) async fn delay_response(&self, hls_token: &str, duration: Duration) {
        let ambient = self
            .tokens
            .read()
            .expect("token store poisoned")
            .get(hls_token)
            .is_some_and(|hls| hls.flash);
        flash::with_ambient(ambient, async {
            flash::participate(response_delay(duration), Location::caller()).await;
        })
        .await;
    }

    pub(crate) fn get_behavior(&self, token: &str) -> Option<FixtureBehavior> {
        let map = self.behaviors.read().expect("behaviors poisoned");
        map.get(token).map(|e| e.behavior.clone())
    }

    pub(crate) fn get_hls(&self, token: &str) -> Option<Arc<GeneratedHls>> {
        let store = self.tokens.read().expect("token store poisoned");
        store.get(token).map(|hls| Arc::clone(&hls.fixture))
    }

    pub(crate) fn init_gate(&self, hls_token: &str, variant: usize) -> Option<Arc<InitGate>> {
        get_gate(&self.init_gates, &init_gate_key(hls_token, variant))
    }

    pub(crate) fn insert_behavior(&self, behavior: FixtureBehavior) -> String {
        let token = Uuid::new_v4().to_string();
        let mut map = self.behaviors.write().expect("behaviors poisoned");
        let body_gate =
            matches!(behavior.delivery, Delivery::Gated { .. }).then(|| Arc::new(Gate::new()));
        map.insert(
            token.clone(),
            Arc::new(BehaviorEntry {
                behavior,
                body_gate,
                hits: AtomicU64::new(0),
                start_hits: AtomicU64::new(0),
            }),
        );
        token
    }

    pub(crate) fn insert_hls_spec(&self, spec: HlsSpec) -> Result<String, HlsSpecError> {
        let resolved = self.resolve_hls_spec(spec)?;
        let hls = self.load_hls(resolved)?;
        let token = Uuid::new_v4().to_string();
        self.tokens.write().expect("token store poisoned").insert(
            token.clone(),
            RegisteredHls {
                fixture: hls,
                flash: flash::ambient_snapshot(),
            },
        );
        Ok(token)
    }

    pub(crate) fn load_hls(
        &self,
        spec: ResolvedHlsSpec,
    ) -> Result<Arc<GeneratedHls>, HlsSpecError> {
        load_hls(&self.hls_cache, spec)
    }

    pub(crate) fn mark_size_probe(&self, hls_token: &str, variant: usize, segment: usize) {
        let key = size_probe_key(hls_token, variant, segment);
        {
            let map = self.size_probes.read().expect("size probes poisoned");
            if let Some(counter) = map.get(&key) {
                counter.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        let mut map = self.size_probes.write().expect("size probes poisoned");
        map.entry(key)
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn media_playlist_gate(&self, hls_token: &str, variant: usize) -> Option<Arc<Gate>> {
        get_gate(
            &self.media_playlist_gates,
            &format!("{hls_token}|v{variant}"),
        )
    }

    pub(crate) fn network_mode(&self) -> NetworkMode {
        *self.network_mode.read().expect("network mode poisoned")
    }

    pub(crate) fn parse_hls_spec(&self, encoded: &str) -> Result<ResolvedHlsSpec, HlsSpecError> {
        parse_hls_spec_with(encoded, |key| self.resolve_hls_blob(key))
    }

    pub(crate) fn register_hls_blob(&self, bytes: &[u8]) -> String {
        let key = crate::hls_blob_store::blob_key(bytes);
        let mut blobs = self.hls_blobs.write().expect("hls blob store poisoned");
        blobs
            .entry(key.clone())
            .or_insert_with(|| Arc::new(bytes.to_vec()));
        key
    }

    /// Registers an init-segment gate; parks the init GET until [`InitGate::release`].
    pub(crate) fn register_init_gate(&self, hls_token: &str, variant: usize) -> Arc<InitGate> {
        register_gate(
            &self.init_gates,
            init_gate_key(hls_token, variant),
            InitGate::new(),
        )
    }

    pub(crate) fn register_media_playlist_gate(
        &self,
        hls_token: &str,
        variant: usize,
    ) -> Arc<Gate> {
        register_gate(
            &self.media_playlist_gates,
            format!("{hls_token}|v{variant}"),
            Gate::new(),
        )
    }

    /// Registers a segment gate; parks the segment GET until [`SegmentGate::release`].
    pub(crate) fn register_segment_gate(
        &self,
        hls_token: &str,
        variant: usize,
        segment: usize,
    ) -> Arc<SegmentGate> {
        let key = segment_gate_key(hls_token, variant, segment);
        register_gate(&self.segment_gates, key, SegmentGate::new())
    }

    fn resolve_hls_blob(&self, key: &str) -> Result<Arc<Vec<u8>>, HlsSpecError> {
        let blobs = self.hls_blobs.read().expect("hls blob store poisoned");
        blobs
            .get(key)
            .cloned()
            .ok_or_else(|| HlsSpecError::MissingBlob(key.to_owned()))
    }

    pub(crate) fn resolve_hls_spec(&self, spec: HlsSpec) -> Result<ResolvedHlsSpec, HlsSpecError> {
        resolve_hls_spec_with(spec, |key| self.resolve_hls_blob(key))
    }

    pub(crate) fn segment_gate(
        &self,
        hls_token: &str,
        variant: usize,
        segment: usize,
    ) -> Option<Arc<SegmentGate>> {
        let key = segment_gate_key(hls_token, variant, segment);
        get_gate(&self.segment_gates, &key)
    }

    pub(crate) fn set_network_mode(&self, mode: NetworkMode) {
        *self.network_mode.write().expect("network mode poisoned") = mode;
    }

    pub(crate) fn size_probe_count(&self, hls_token: &str, variant: usize, segment: usize) -> u64 {
        let map = self.size_probes.read().expect("size probes poisoned");
        map.get(&size_probe_key(hls_token, variant, segment))
            .map_or(0, |counter| counter.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[kithara::test(tokio, feature = "flash")]
    async fn dropping_response_delay_removes_its_timer() {
        let state = TestServerState::new();
        let token = state.insert_hls_spec(HlsSpec::default()).unwrap();
        let _real_io = flash::real_io();
        let mut delay = Box::pin(state.delay_response(&token, Duration::from_secs(30)));
        assert!(futures::poll!(delay.as_mut()).is_pending());
        let pending_delay = || {
            flash::hang_dump("response delay cancellation")
                .lines()
                .any(|line| line.contains("timed id=") && line.contains("test_server_state.rs"))
        };
        kithara_test_utils::wait_until(
            Duration::from_secs(1),
            "response delay armed",
            pending_delay,
        )
        .await
        .unwrap();
        drop(delay);
        let mut after = String::new();
        kithara_test_utils::wait_until(Duration::from_secs(1), "complete engine snapshot", || {
            after = flash::hang_dump("after response cancellation");
            !after.contains("engine core lock held")
        })
        .await
        .unwrap();
        assert!(
            !after
                .lines()
                .any(|line| line.contains("timed id=") && line.contains("test_server_state.rs")),
            "dropping a response must remove its pending delay: {after}",
        );
    }

    #[kithara::test(native)]
    fn behavior_register_returns_token_and_counts_start_at_zero() {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::HtmlError("<html>captive</html>"),
            delivery: Delivery::Normal,
        });
        assert_eq!(state.behavior_hits(&token), Some(0));
        assert_eq!(state.behavior_start_hits(&token), Some(0));
        assert!(state.get_behavior(&token).is_some());
        assert_eq!(state.behavior_hits("nonexistent"), None);
    }

    #[kithara::test(native)]
    fn behavior_bump_increments_count() {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::Status(503),
            delivery: Delivery::Normal,
        });
        state.bump_behavior(&token, None);
        state.bump_behavior(&token, Some(0));
        state.bump_behavior(&token, Some(17));
        assert_eq!(state.behavior_hits(&token), Some(3));
        assert_eq!(state.behavior_start_hits(&token), Some(2));
    }
}
