use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    task::Waker,
};

use dashmap::DashMap;
use kithara_config::Config;
use kithara_derive::Patch;
use kithara_events::EventBus;
use kithara_platform::{
    CancelGroup, CancelScope, CancelToken,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use kithara_test_utils::kithara;

use super::peer::PeerEntry;
use crate::{
    AbrEvent, AbrMode,
    abr::Abr,
    consts,
    estimator::{Estimator, ThroughputEstimator},
    handle::AbrHandle,
};

/// Opaque peer identifier assigned by the ABR controller on `register`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, kithara::IntoProbeArg)]
#[probe_arg(encode_only)]
pub struct AbrPeerId(NonZeroU64);

impl AbrPeerId {
    /// Construct from a non-zero identifier.
    #[must_use]
    pub const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }
}

/// ABR controller settings.
#[derive(Clone, Debug, Config, Patch)]
#[config(default, builder(state_mod(vis = "pub")), fields(value))]
#[non_exhaustive]
pub struct AbrSettings {
    /// Minimum interval between `AbrEvent::BandwidthEstimate` emits.
    #[config(builder(default = consts::BANDWIDTH_EMIT_MIN_INTERVAL), patch(humantime))]
    pub(crate) bandwidth_emit_min_interval: Duration,
    /// Minimum absolute delta between `BufferAhead` emits.
    #[config(builder(default = consts::BUFFER_EMIT_MIN_DELTA), patch(humantime))]
    pub(crate) buffer_emit_min_delta: Duration,
    /// Minimum interval between `AbrEvent::BufferAhead` emits.
    #[config(builder(default = consts::BUFFER_EMIT_MIN_INTERVAL), patch(humantime))]
    pub(crate) buffer_emit_min_interval: Duration,
    /// Minimum buffer-ahead required before an up-switch is allowed.
    #[config(builder(default = consts::MIN_BUFFER_FOR_UP_SWITCH), patch(humantime))]
    pub(crate) min_buffer_for_up_switch: Duration,
    /// Minimum interval between variant switches.
    #[config(builder(default = consts::MIN_SWITCH_INTERVAL), patch(humantime))]
    pub(crate) min_switch_interval: Duration,
    /// Minimum interval between `AbrEvent::ThroughputSample` emits. Every
    /// sample still reaches the estimator; this bounds only how often the
    /// raw per-fetch rate is published to the bus.
    #[config(builder(default = consts::THROUGHPUT_SAMPLE_MIN_INTERVAL), patch(humantime))]
    pub(crate) throughput_sample_min_interval: Duration,
    /// Buffer-ahead at or below this threshold forces an urgent down-switch.
    #[config(builder(default = consts::URGENT_DOWNSWITCH_BUFFER), patch(humantime))]
    pub(crate) urgent_downswitch_buffer: Duration,
    /// Optional parent cancellation token for the controller scope.
    ///
    /// `Some` derives a child scope from the supplied parent; `None` gives the
    /// controller a standalone scope.
    #[config(skip = "composed into the controller scope", patch(skip))]
    pub cancel: Option<CancelToken>,
    /// Seed throughput estimate (bps) applied at controller construction.
    #[config(skip = "seeded into the estimator", builder(required, default = Some(consts::INITIAL_THROUGHPUT_BPS)))]
    pub(crate) initial_throughput_bps: Option<u64>,
    /// Global data-saver cap.
    pub(crate) max_bandwidth_bps: Option<u64>,
    /// Minimum relative delta (0.0-1.0) between `BandwidthEstimate` emits.
    #[config(builder(default = consts::BANDWIDTH_EMIT_MIN_DELTA_RATIO))]
    pub(crate) bandwidth_emit_min_delta_ratio: f64,
    /// Hysteresis ratio for down-switch.
    #[config(builder(default = consts::DOWN_HYSTERESIS_RATIO))]
    pub(crate) down_hysteresis_ratio: f64,
    /// Safety factor applied to the throughput estimate before comparing.
    #[config(builder(default = consts::THROUGHPUT_SAFETY_FACTOR))]
    pub(crate) throughput_safety_factor: f64,
    /// Hysteresis ratio for up-switch.
    #[config(builder(default = consts::UP_HYSTERESIS_RATIO))]
    pub(crate) up_hysteresis_ratio: f64,
}

/// Shared per-player ABR controller.
///
/// Holds the bandwidth estimator (one per controller) and a map of
/// registered peers. Constructed through [`AbrController::new`]; peers are
/// attached with [`AbrController::register`].
#[derive(kithara_config::ConfigOwner)]
#[config_owner(settings)]
pub struct AbrController {
    pub(super) settings: AbrSettings,
    pub(super) estimator: Arc<dyn Estimator>,
    pub(super) peers: DashMap<AbrPeerId, Arc<PeerEntry>>,
    pub(super) tick_waker: Mutex<Option<Waker>>,
    next_peer_id: AtomicU64,
    scope: CancelScope,
}

impl AbrController {
    /// Create a new controller with the default [`ThroughputEstimator`].
    #[must_use]
    pub fn new(settings: AbrSettings) -> Arc<Self> {
        Self::with_estimator(settings, Arc::new(ThroughputEstimator::new()))
    }

    pub(super) fn allocate_peer_id(&self) -> AbrPeerId {
        let raw = self
            .next_peer_id
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        AbrPeerId::new(
            NonZeroU64::new(raw)
                .unwrap_or_else(|| NonZeroU64::new(1).expect("BUG: 1 is statically non-zero")),
        )
    }

    pub(crate) fn on_locked(&self, peer_id: AbrPeerId) {
        if let Some(entry) = self.peer_entry(peer_id)
            && let Some(bus) = entry.bus()
        {
            bus.publish(AbrEvent::Locked);
        }
    }

    pub(crate) fn on_max_bandwidth_cap_changed(
        self: &Arc<Self>,
        peer_id: AbrPeerId,
        cap: Option<u64>,
    ) {
        if let Some(entry) = self.peer_entry(peer_id)
            && let Some(bus) = entry.bus()
        {
            bus.publish(AbrEvent::MaxBandwidthCapChanged { cap });
        }
        self.tick(peer_id);
    }

    #[kithara::probe(peer_id, mode)]
    pub(crate) fn on_mode_changed(self: &Arc<Self>, peer_id: AbrPeerId, mode: AbrMode) {
        if let Some(entry) = self.peer_entry(peer_id)
            && let Some(bus) = entry.bus()
        {
            bus.publish(AbrEvent::ModeChanged { mode });
        }
        self.tick(peer_id);
        if let Some(entry) = self.peer_entry(peer_id)
            && let Some(peer) = entry.peer_weak.upgrade()
        {
            peer.wake();
        }
    }

    pub(crate) fn on_unlocked(self: &Arc<Self>, peer_id: AbrPeerId) {
        if let Some(entry) = self.peer_entry(peer_id)
            && let Some(bus) = entry.bus()
        {
            bus.publish(AbrEvent::Unlocked);
        }
        self.tick(peer_id);
    }

    pub(crate) fn peer_entry(&self, id: AbrPeerId) -> Option<Arc<PeerEntry>> {
        self.peers
            .get(&id)
            .map(|entry| Arc::clone(entry.value()))
            .filter(|entry| !entry.cancel.is_cancelled())
    }

    /// Register a peer below the controller scope.
    ///
    /// The controller observes both its own per-registration child and the
    /// protocol token returned by [`Abr::cancel`]. Dropping the returned handle
    /// cancels only the registration child.
    pub fn register(self: &Arc<Self>, peer: &Arc<dyn Abr>) -> AbrHandle {
        let id = self.allocate_peer_id();
        let state = peer.state();
        let peer_weak = Arc::downgrade(peer);
        let registration_cancel = self.scope.token().child();
        let cancel = CancelGroup::new(vec![registration_cancel.clone(), peer.cancel()]);
        let bus: Arc<RwLock<Option<EventBus>>> = Arc::new(RwLock::default());
        let entry = Arc::new(
            PeerEntry::new(peer_weak, Arc::clone(&bus), cancel, registration_cancel)
                .with_state(state.clone()),
        );
        self.peers.insert(id, entry);
        AbrHandle::new(Arc::clone(self), id, state, bus)
    }

    fn seed_estimator(settings: &AbrSettings, estimator: &Arc<dyn Estimator>) {
        if let Some(bps) = settings.initial_throughput_bps {
            estimator.seed_initial_bps(bps);
        }
    }

    /// Called from [`AbrHandle::drop`].
    pub(crate) fn unregister(&self, id: AbrPeerId) {
        if let Some((_, entry)) = self.peers.remove(&id) {
            entry.registration_cancel.cancel();
        }
    }

    /// Create a new controller with a custom estimator. Used in tests to inject
    /// a mock.
    #[must_use]
    pub fn with_estimator(settings: AbrSettings, estimator: Arc<dyn Estimator>) -> Arc<Self> {
        Self::seed_estimator(&settings, &estimator);
        let scope = CancelScope::new(settings.cancel.clone());
        Arc::new(Self {
            settings,
            scope,
            estimator,
            tick_waker: Mutex::default(),
            next_peer_id: AtomicU64::new(0),
            peers: DashMap::new(),
        })
    }
}

impl Drop for AbrController {
    fn drop(&mut self) {
        self.scope.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use kithara_platform::time::Duration;
    use kithara_test_utils::{kithara, probe::IntoProbeArg};

    use super::{AbrPeerId, AbrSettings, AbrSettingsPatch};

    #[kithara::test]
    fn peer_id_probe_argument_preserves_the_non_zero_value() {
        assert_eq!(AbrPeerId::new(NonZeroU64::MIN).into_probe_arg(), 1);
        assert_eq!(
            AbrPeerId::new(NonZeroU64::new(u64::MAX).expect("u64::MAX is non-zero"))
                .into_probe_arg(),
            u64::MAX
        );
    }

    #[kithara::test(native)]
    fn a_patch_writes_only_the_hysteresis_it_names() {
        let patch: AbrSettingsPatch =
            serde_yaml_ng::from_str("up_hysteresis_ratio: 1.8\n").expect("the document types");
        // Seeded away from the built default of 0.8, so the assertion below can
        // tell "left alone" from "reset to the default".
        let mut settings = AbrSettings::builder().down_hysteresis_ratio(0.55).build();

        settings.apply(patch);

        assert!((settings.up_hysteresis_ratio - 1.8).abs() < f64::EPSILON);
        assert!(
            (settings.down_hysteresis_ratio - 0.55).abs() < f64::EPSILON,
            "a silent field must keep its value"
        );
    }

    #[kithara::test(native)]
    fn an_already_optional_knob_takes_a_bare_number_from_the_document() {
        let patch: AbrSettingsPatch =
            serde_yaml_ng::from_str("max_bandwidth_bps: 5000000\n").expect("the document types");
        // Seeded away from the built default of `Some(2_000_000)`, so the
        // assertion below can tell "left alone" from "reset to the default".
        let mut settings = AbrSettings::builder()
            .initial_throughput_bps(Some(750_000))
            .build();

        settings.apply(patch);

        assert_eq!(
            settings.max_bandwidth_bps,
            Some(5_000_000),
            "an `Option<u64>` field carries `skip_wrap`, so the document names the number bare"
        );
        assert_eq!(
            settings.initial_throughput_bps,
            Some(750_000),
            "a silent field must keep its value"
        );
    }

    #[kithara::test(native)]
    fn a_patch_reads_a_duration_knob_from_humantime_text() {
        let patch: AbrSettingsPatch =
            serde_yaml_ng::from_str("min_switch_interval: 45s\n").expect("the document types");
        let mut settings = AbrSettings::builder().build();

        settings.apply(patch);

        assert_eq!(settings.min_switch_interval, Duration::from_secs(45));
    }
}
