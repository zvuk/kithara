use std::collections::BTreeMap;

use kithara::{
    abr::AbrMode,
    analysis::MusicalKey,
    effects::GainDb,
    events::TrackId,
    host::{DeckId, FxRackSnapshot, HostSettings, OutputDeviceInfo, OutputDeviceSnapshot},
    platform::sync::Arc,
    play::{
        EngineLoadSnapshot, FilterKnob, OfflineDownloadStatus, OfflinePinEntry, Position,
        RouteKnob, SignalPathSnapshot, SourceProtocol, SyncObservation, SyncStatus, TrackSettings,
        TrackSnapshot,
    },
    queue::{TrackEntry, TrackStatus},
    signal::SessionFrame,
};
use num_traits::cast::AsPrimitive;

#[cfg(not(target_arch = "wasm32"))]
pub(super) use self::media::DeckMediaSeq;
use crate::{
    analysis::{TrackArtifacts, TrackFacts},
    broadcast::{BroadcastBindMode, Broadcaster, qr},
    deck::{EqMode, TempoPercent},
    mix::{MixState, MixStrip},
    pools::AppQueueSnapshot,
    recording::RecordingPhase,
    signal::{SignalOutputContext, SignalPathView, project_deck_signal_path},
    state::{AbrVariant, UiState},
};

/// Read-only view of one durable offline pin and the manager's status for it.
#[derive(Clone, Debug)]
pub struct OfflinePinView {
    pub entry: OfflinePinEntry,
    pub status: OfflineDownloadStatus,
}

#[derive(Clone)]
pub struct EngineSnapshot {
    pub(crate) broadcast: BroadcastPhase,
    pub(crate) recording: RecordingPhase,
    pub(crate) output_device: OutputDeviceSnapshot,
    pub(crate) output_devices: Vec<OutputDeviceInfo>,
    pub(crate) eq_mode: EqMode,
    pub(crate) mix: MixState,
    pub(crate) host_settings: HostSettings,
    pub(crate) output_rate: u32,
    pub(crate) fx: FxRackSnapshot,
    /// The deepest limiter reduction of the last tick, in positive decibels.
    pub(crate) limiter_reduction: f32,
    pub(crate) decks: Vec<DeckSnapshot>,
    pub(crate) track_facts: Arc<BTreeMap<String, TrackFacts>>,
    /// Durable offline entries and their projected status.
    pub offline: Vec<OfflinePinView>,
    pub(crate) applied_seq: u64,
    /// Applied commands whose host edit has no final outcome yet.
    pub(crate) unsettled: Vec<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) remote_seq: u64,
}

impl EngineSnapshot {
    pub(crate) fn deck(&self, id: DeckId) -> Option<&DeckSnapshot> {
        self.decks.iter().find(|deck| deck.id == id)
    }

    pub(crate) fn lettered(&self, letter: &str) -> Option<&DeckSnapshot> {
        self.decks.iter().find(|deck| deck.letter == letter)
    }

    pub(crate) fn unpublished() -> Self {
        Self {
            broadcast: BroadcastPhase::default(),
            recording: RecordingPhase::default(),
            output_device: OutputDeviceSnapshot::default(),
            output_devices: Vec::new(),
            eq_mode: EqMode::default(),
            mix: MixState::default(),
            host_settings: HostSettings::default(),
            output_rate: 0,
            fx: FxRackSnapshot::default(),
            limiter_reduction: 0.0,
            decks: Vec::new(),
            track_facts: Arc::new(BTreeMap::new()),
            offline: Vec::new(),
            applied_seq: 0,
            unsettled: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            remote_seq: 0,
        }
    }
}

/// Published live-broadcast phase, bind mode, telemetry, and join QR.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BroadcastPhase {
    pub url: String,
    pub is_on_air: bool,
    pub bind_mode: BroadcastBindMode,
    pub segments: u64,
    pub dropped_samples: u64,
    pub active_listeners: u32,
    pub served_requests: u64,
    pub last_error: Option<String>,
    pub qr_ascii: String,
}

impl BroadcastPhase {
    pub(crate) fn new(broadcast: &Broadcaster) -> Self {
        let url = broadcast.url().unwrap_or_default().to_owned();
        let is_on_air = broadcast.is_on_air();
        let telemetry = broadcast.telemetry();
        let qr_ascii = if is_on_air && !url.is_empty() {
            qr::encode(&url).to_string()
        } else {
            String::new()
        };
        Self {
            url,
            is_on_air,
            bind_mode: broadcast.bind_mode(),
            segments: telemetry.segments,
            dropped_samples: telemetry.dropped_samples,
            active_listeners: telemetry.active_listeners,
            served_requests: telemetry.served_requests,
            last_error: telemetry.last_error,
            qr_ascii,
        }
    }
}

#[derive(Clone)]
pub(crate) struct DeckSnapshot {
    pub(crate) analysis: AnalysisView,
    pub(crate) zero_positions: [f32; 4],
    pub(crate) routes: [Option<RouteKnob>; 4],
    pub(crate) filter: FilterKnob,
    pub(crate) eq_bands: Vec<GainDb>,
    pub(crate) stream: StreamView,
    pub(crate) track_name: String,
    pub(crate) tracks: Vec<TrackEntry>,
    pub(crate) id: DeckId,
    pub(crate) letter: &'static str,
    pub(crate) strip: MixStrip,
    pub(crate) engine_load: EngineLoadSnapshot,
    pub(crate) current_track_index: Option<usize>,
    pub(crate) tempo: TempoPercent,
    pub(crate) speed: f32,
    pub(crate) published: Option<Arc<AppQueueSnapshot>>,
    pub(crate) sync_echo: Option<bool>,
    pub(crate) settings: TrackSettings,
    pub(crate) warp_controls_available: bool,
    pub(crate) playing: bool,
    pub(crate) duration: f64,
    pub(crate) position: f64,
    pub(crate) catalogue: Option<kithara_app_library::Playable>,
    pub(crate) signal_path: Option<SignalPathSnapshot>,
    pub(crate) signal_path_view: SignalPathView,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) media: DeckMediaSeq,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod media {
    #[derive(Clone, Copy, Default)]
    pub(crate) struct DeckMediaSeq {
        pub(crate) queue_rev: u64,
        pub(crate) seek_seq: u64,
        pub(crate) stopped: bool,
    }
}

#[derive(Clone)]
pub(crate) struct StreamView {
    pub(crate) current: Option<usize>,
    pub(crate) selected: Option<usize>,
    pub(crate) variants: Vec<AbrVariant>,
    pub(crate) is_auto: bool,
    pub(crate) current_label: Option<String>,
    pub(crate) auto_available: bool,
    pub(crate) awaiting_ladder: bool,
    pub(crate) busy: bool,
    pub(crate) failed: bool,
}

#[derive(Clone)]
pub(crate) struct AnalysisView {
    pub(crate) beats: Arc<[f32]>,
    pub(crate) downbeats: Arc<[f32]>,
    pub(crate) unready: Arc<[[f32; 2]]>,
    pub(crate) artifacts: Option<TrackArtifacts>,
    pub(crate) bpm: Option<f32>,
    pub(crate) key: Option<MusicalKey>,
}

#[bon::bon]
impl DeckSnapshot {
    #[builder]
    pub(crate) fn new(
        id: DeckId,
        letter: &'static str,
        strip: MixStrip,
        eq_bands: Vec<GainDb>,
        tempo: TempoPercent,
        published: Option<Arc<AppQueueSnapshot>>,
        settings: TrackSettings,
        #[builder(default)] warp_controls_available: bool,
        signal_output: Option<&SignalOutputContext>,
        state: &UiState,
        catalogue: Option<&kithara_app_library::Playable>,
    ) -> Self {
        let signal_path = signal_output.and_then(|out| {
            project_deck_signal_path((state, catalogue, out), (settings, warp_controls_available))
        });
        let signal_path_view = SignalPathView::from(signal_path.as_ref());
        Self {
            id,
            letter,
            strip,
            eq_bands,
            signal_path_view,
            signal_path,
            tempo,
            published,
            settings,
            warp_controls_available,
            zero_positions: [0.0; 4],
            routes: [None; 4],
            filter: FilterKnob::DEFAULT,
            analysis: AnalysisView::new(state),
            stream: StreamView::new(state, catalogue),
            track_name: state.track_name.clone(),
            tracks: state.tracks.clone(),
            engine_load: state.engine_load,
            speed: state.speed,
            sync_echo: None,
            current_track_index: state.current_track_index,
            duration: state.duration,
            position: state.position,
            playing: state.playing,
            catalogue: catalogue.cloned(),
            #[cfg(not(target_arch = "wasm32"))]
            media: DeckMediaSeq::default(),
        }
    }

    pub(crate) fn consumed(&self) -> Option<&TrackSnapshot> {
        self.track().filter(|track| {
            track.consumed_epoch.is_some()
                && track
                    .mark
                    .is_some_and(|mark| mark.lane.segment == track.segment)
        })
    }

    pub(crate) fn published_duration(&self) -> Option<f64> {
        self.track()
            .and_then(|track| track.duration)
            .map(|duration| duration.as_secs_f64())
            .filter(|duration| duration.is_finite() && *duration > 0.0)
    }

    pub(crate) fn sync_actual(&self) -> bool {
        self.consumed()
            .and_then(|track| track.sync)
            .is_some_and(|sync| {
                matches!(sync.status, SyncStatus::On | SyncStatus::Correcting { .. })
            })
    }

    pub(crate) fn sync_locks_tempo(&self) -> bool {
        match self.sync().map(|sync| sync.status) {
            Some(
                SyncStatus::WaitingForGrid { .. }
                | SyncStatus::Preparing
                | SyncStatus::Scheduled { .. }
                | SyncStatus::Correcting { .. }
                | SyncStatus::On,
            ) => true,
            Some(SyncStatus::Off | SyncStatus::Unsyncable) => false,
            None => self.sync_requested(),
        }
    }

    pub(crate) fn sync_requested(&self) -> bool {
        if let Some(echo) = self.sync_echo {
            return echo;
        }
        if let Some(sync) = self.sync() {
            return sync.requested;
        }
        self.published
            .as_deref()
            .and_then(|snap| snap.sync_default)
            .unwrap_or(false)
    }

    delegate::delegate! {
        to self {
            #[expr($.map(|track| track.speed))]
            #[call(consumed)]
            pub(crate) fn actual_speed(&self) -> Option<f32>;
            #[expr($.and_then(|track| track.sync))]
            #[call(track)]
            pub(crate) fn sync(&self) -> Option<SyncObservation>;
        }
        to self.published {
            #[expr($.and_then(|snap| snap.confirmed_position).map(|pos| pos.as_secs_f64().max(0.0)))]
            #[call(as_deref)]
            pub(crate) fn actual_position(&self) -> Option<f64>;
            #[expr($.and_then(|snap| snap.requested_position))]
            #[call(as_deref)]
            pub(crate) fn requested_position(&self) -> Option<Position>;
            #[expr($.and_then(|snap| snap.session_frame))]
            #[call(as_deref)]
            pub(crate) fn session_frame(&self) -> Option<SessionFrame>;
            #[expr($.and_then(AppQueueSnapshot::superseded_transition))]
            #[call(as_deref)]
            pub(crate) fn superseded_transition(&self) -> Option<(TrackId, TrackId)>;
            #[expr($.and_then(|snap| snap.track.as_ref()))]
            #[call(as_deref)]
            pub(crate) fn track(&self) -> Option<&TrackSnapshot>;
        }
    }
}

impl StreamView {
    fn new(state: &UiState, catalogue: Option<&kithara_app_library::Playable>) -> Self {
        let selected = match state.abr_mode {
            Some(AbrMode::Manual(variant)) => Some(variant.get()),
            Some(AbrMode::Auto(_)) | None => None,
        };
        let current = state
            .current_track_index
            .and_then(|index| state.tracks.get(index));
        let mut stream = Self {
            current: state.current_variant,
            selected,
            variants: state.abr_variants.clone(),
            is_auto: selected.is_none(),
            current_label: None,
            auto_available: !state.abr_variants.is_empty(),
            awaiting_ladder: false,
            busy: current.is_some_and(|track| track.source_changing),
            failed: current.is_some_and(|track| track.source_failed),
        };
        if let Some(catalogue) = catalogue
            && let Some((index, choice)) =
                catalogue.choices.iter().enumerate().find(|(_, choice)| {
                    current.and_then(|track| track.url.as_deref()) == Some(choice.source.as_str())
                })
        {
            stream.current_label = if choice.adaptive {
                state
                    .abr_variants
                    .iter()
                    .find(|variant| Some(variant.index) == state.current_variant)
                    .map(|variant| variant.label.clone())
            } else {
                Some(choice.label.clone())
            };
            stream.current = (!choice.adaptive).then_some(index);
            stream.selected = stream.current;
            stream.is_auto = choice.adaptive;
            stream.auto_available = catalogue.choices.iter().any(|choice| choice.adaptive);
            stream.variants = catalogue
                .choices
                .iter()
                .enumerate()
                .filter(|(_, choice)| !choice.adaptive)
                .map(|(index, choice)| AbrVariant {
                    index,
                    label: choice.label.clone(),
                    detail: String::new(),
                })
                .collect();
        }
        stream.awaiting_ladder = is_awaiting_ladder(
            &stream.variants,
            current.map(|track| (&track.status, track.protocol)),
        );
        stream
    }
}

fn is_awaiting_ladder(
    variants: &[AbrVariant],
    current: Option<(&TrackStatus, Option<SourceProtocol>)>,
) -> bool {
    variants.is_empty()
        && current.is_some_and(|(status, protocol)| {
            matches!(status, TrackStatus::Loading | TrackStatus::Slow)
                && protocol == Some(SourceProtocol::Hls)
        })
}

impl AnalysisView {
    fn new(state: &UiState) -> Self {
        Self {
            artifacts: state.analysis.clone(),
            bpm: state
                .analysis
                .as_ref()
                .and_then(TrackArtifacts::grid)
                .map(|grid| grid.as_raw().bpm.as_()),
            key: state.analysis.as_ref().and_then(TrackArtifacts::key),
            beats: Arc::clone(&state.beat_marks),
            downbeats: Arc::clone(&state.downbeat_marks),
            unready: Arc::clone(&state.unready_ranges),
        }
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::{play::SourceProtocol, queue::TrackStatus};
    use kithara_test_utils::kithara;

    use super::{AbrVariant, is_awaiting_ladder};

    fn ladder() -> Vec<AbrVariant> {
        vec![AbrVariant {
            index: 0,
            label: "128k".to_owned(),
            detail: "128 kbps".to_owned(),
        }]
    }

    #[kithara::test]
    #[case::unresolved_loading(TrackStatus::Loading, None, false, false)]
    #[case::unresolved_slow(TrackStatus::Slow, None, false, false)]
    #[case::progressive_loading(TrackStatus::Loading, Some(SourceProtocol::File), false, false)]
    #[case::progressive_slow(TrackStatus::Slow, Some(SourceProtocol::File), false, false)]
    #[case::classified_hls_loading(TrackStatus::Loading, Some(SourceProtocol::Hls), false, true)]
    #[case::classified_hls_slow(TrackStatus::Slow, Some(SourceProtocol::Hls), false, true)]
    #[case::populated_ladder_loading(TrackStatus::Loading, Some(SourceProtocol::Hls), true, false)]
    #[case::populated_ladder_loaded(TrackStatus::Loaded, Some(SourceProtocol::Hls), true, false)]
    fn awaiting_ladder_tracks_resolved_protocol_and_ladder_state(
        #[case] status: TrackStatus,
        #[case] protocol: Option<SourceProtocol>,
        #[case] has_variants: bool,
        #[case] expected: bool,
    ) {
        let variants = if has_variants { ladder() } else { Vec::new() };
        assert_eq!(
            is_awaiting_ladder(&variants, Some((&status, protocol))),
            expected
        );
    }
}
