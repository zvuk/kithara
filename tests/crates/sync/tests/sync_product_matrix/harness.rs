#[cfg(not(target_os = "android"))]
use kithara::warp::WarpControls;
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{
        AudioDecoderConfig, DecoderBackend as EventDecoderBackend, DecoderChangeCause, DecoderEvent,
    },
    command::{Seq, When},
    decode::DecoderBackend,
    events::TrackId,
    link::SyncStatus,
    play::{DeckMixSettingsChange, Settled, TrackSettings, TrackSnapshot},
    render::bridge::{Slot, SlotSnapshot},
    signal::SegmentId,
    warp::{BeatGrid, WarpConfig},
};
use kithara_integration_tests::offline::{
    host::FxSlot,
    linked::{LinkCapture, LinkReceiptOrigin, LinkSpeed},
};
use num_traits::ToPrimitive;

use super::{cases::*, imports::*, providers::*};

const CLEANUP_BUDGET_SECS: u64 = 5;
const CLEANUP_BUDGET: Duration = Duration::from_secs(CLEANUP_BUDGET_SECS);

/// A wall deadline advances even while a native join holds a Flash slot.
#[kithara::flash(false)]
async fn wait_until_wall(deadline: time::WallInstant) {
    time::sleep(deadline.saturating_duration_since(time::WallInstant::now())).await;
}

/// Bounds the wait, without cancelling the detached native join.
///
/// A persistent stall can retain Flash credit after timeout. A caller that cannot
/// release the stall must fail the test immediately; nextest process exit contains
/// that thread. Continuing Flash work in that process after timeout is unsupported.
async fn join_playback_worker<E: std::fmt::Debug + Send + 'static>(
    budget: Duration,
    shutdown: impl FnOnce() -> Result<(), E> + Send + 'static,
) -> Result<(), time::TimeoutError> {
    use std::pin::pin;

    use futures::future::{Either, select};

    let _real_io = kithara::platform::flash::real_io();
    let wall_deadline = time::WallInstant::now() + budget;
    let closing = pin!(async move {
        let owner = kithara_test_utils::off_thread::OffThread::spawn("sync-worker-close", shutdown)
            .await
            .expect("linked playback scheduler and TLS teardown");
        owner.close().await;
    });
    let deadline = pin!(wait_until_wall(wall_deadline));
    match select(closing, deadline).await {
        Either::Left(((), _)) => Ok(()),
        Either::Right(((), _)) => Err(time::TimeoutError),
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SyncRequest {
    On,
    Off,
    Align,
}

enum CaptureMode {
    SourceBoundaries,
    Playing,
    Fixed,
    Paced,
}

fn capture_packet_remaining(slot: &SlotSnapshot) -> u64 {
    assert_eq!(slot.state, kithara::render::bridge::SlotState::Playing);
    let mark = slot.mark.expect("capture has a consumed lane mark");
    let info = slot.source.expect("capture has consumed source metadata");
    assert_eq!(mark.lane.segment, info.segment);
    let span = info.source_span.expect("capture has an exact source span");
    mark.lane
        .frame
        .checked_sub(info.lane_frame)
        .and_then(|offset| span.output_frames().checked_sub(offset))
        .expect("capture mark lies within its consumed source span")
        .max(1)
}

enum SeekProgress {
    Ready,
    Preparing,
    Render,
}

struct SeekRequest {
    item: TrackId,
    seeks: usize,
    placements: usize,
    before: Option<SegmentId>,
}

impl SeekRequest {
    fn progress(
        &self,
        track: &TrackSnapshot,
        slot: &SlotSnapshot,
        observation: &LinkObservation,
        declick: i64,
    ) -> SeekProgress {
        let sounding = slot.mark.zip(slot.source).and_then(|(mark, source)| {
            (slot.state == kithara::render::bridge::SlotState::Playing
                && track.mark == Some(mark)
                && source.segment == mark.lane.segment
                && matches!(track.status, kithara::play::TrackStatus::Playing { .. }))
            .then_some(mark)
        });
        if let Some(placement) = observation.placements[self.placements..]
            .iter()
            .find(|placement| placement.item == self.item)
        {
            let ready = !track.pending_lane
                && observation
                    .placement_applied
                    .contains(&(self.item, placement.seq, true))
                && sounding.is_some_and(|mark| {
                    placement
                        .before
                        .mark
                        .is_some_and(|before| before.lane.segment == mark.lane.segment)
                        && i64::from(mark.session) >= i64::from(placement.at) + declick
                });
            return if ready {
                SeekProgress::Ready
            } else {
                SeekProgress::Render
            };
        }
        let Some(&(_, origin, seq)) = observation.seeks[self.seeks..]
            .iter()
            .find(|(owner, _, _)| *owner == self.item)
        else {
            return SeekProgress::Render;
        };
        let applied = match origin {
            LinkReceiptOrigin::Lane => observation.seek_applied.contains(&(self.item, seq, true)),
            LinkReceiptOrigin::Deck => observation.placement_receipts.iter().any(|(owner, origin, receipt)| {
                *owner == self.item && *origin == LinkReceiptOrigin::Deck
                    && matches!(receipt, Settled::Applied { seq: answered, .. } if *answered == seq)
            }),
        };
        let playing = matches!(track.status, kithara::play::TrackStatus::Playing { .. });
        if track.pending_lane && !playing && (origin == LinkReceiptOrigin::Lane || applied) {
            SeekProgress::Preparing
        } else if !track.pending_lane
            && applied
            && (!playing || sounding.is_some_and(|mark| Some(mark.lane.segment) != self.before))
        {
            SeekProgress::Ready
        } else {
            SeekProgress::Render
        }
    }
}

pub(crate) struct ProductHarness {
    pub(crate) decks: Vec<LinkedQueueHandle<TestPools>>,
    pub(crate) failures: Vec<String>,
    block_frames: usize,
    pub(crate) host: OfflineHostHarness<TestPools, LinkedOwner<TestPools>>,
    master: TapProbe,
    pub(super) output_frames: u64,
    provider: Provider,
    grids: Vec<Arc<BeatGridModel>>,
    worker: PlayWorker<TestPools>,
    trajectory: TempoTrajectory,
    operation_grid: Option<kithara::warp::BeatGridSnapshot>,
    capture_marks: Vec<(SessionFrame, TrackId, SlotSnapshot)>,
    host_grids: Vec<(SessionFrame, kithara::warp::BeatGridSnapshot)>,
    pub(super) decoded: Vec<Arc<Mutex<super::control::DecodedRecorder>>>,
    source_uris: Vec<String>,
    cues: Vec<f64>,
    decoder_backends: Vec<EventDecoderBackend>,
    decoder_rates: Vec<Option<(u32, u32)>>,
    track: Option<TrackSettings>,
    #[cfg(not(target_os = "android"))]
    tap: Option<MetronomeTap>,
    #[cfg(not(target_os = "android"))]
    master_tap: Option<kithara_integration_tests::audio_artifact::AudioArtifactTap>,
    /// Declared last so observers and artifact taps drop before recording ends.
    _trace: usdt_trace::Scope,
}

#[cfg(not(target_os = "android"))]
struct MetronomeTap {
    tap: kithara_integration_tests::audio_artifact::AudioArtifactTap,
    delta_peak: f32,
}

#[cfg(not(target_os = "android"))]
impl Drop for MetronomeTap {
    fn drop(&mut self) {
        self.tap
            .evidence_typed("metronome_output_delta_peak", &self.delta_peak);
    }
}

#[cfg(not(target_os = "android"))]
fn verify_speed_references(observation: &LinkObservation) {
    for (index, entry) in observation.timeline.iter().enumerate() {
        if entry["event"].as_str() != Some("command") {
            continue;
        }
        for operation in ["SetSpeed", "Align"] {
            let Some(input) = entry["details"][operation].get("speed") else {
                continue;
            };
            let admission = &observation.timeline[index + 1];
            assert_eq!(admission["event"].as_str(), Some("admission"));
            let result = admission["details"].as_str().expect("command admission");
            if let Some(input) = input["input"].as_u64() {
                let speed = observation
                    .speeds
                    .get(usize::try_from(input).expect("speed input index"))
                    .expect("admitted command retains its exact curve");
                assert_eq!(entry["item"].as_u64(), Some(u64::from(speed.item)));
                assert_eq!(result, format!("Ok(Some({:?}))", speed.seq));
            } else {
                assert!(
                    input.is_string(),
                    "unadmitted command retains its full curve"
                );
                assert!(
                    !result.starts_with("Ok(Some("),
                    "admitted command must reference its retained input"
                );
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
mod speed_curve_evidence {
    pub(super) fn curve_evidence_key(curve: &kithara::sync::SpeedCurve) -> Vec<u64> {
        use kithara::sync::SpeedCurve;
        let approach = |value: kithara::signal::ExponentialApproach| {
            [
                value.initial().to_bits(),
                value.target().to_bits(),
                value.time_constant().to_bits(),
            ]
        };
        match curve {
            SpeedCurve::Constant(speed) => vec![0, u64::from(speed.to_bits())],
            SpeedCurve::Approach(value) => {
                let mut key = Vec::with_capacity(4);
                key.push(1);
                key.extend(approach(*value));
                key
            }
            SpeedCurve::ApproachSteps(parts) => {
                let mut key = Vec::with_capacity(1 + parts.len() * 4);
                key.push(2);
                for (frame, value) in parts.iter() {
                    key.push(*frame);
                    key.extend(approach(*value));
                }
                key
            }
            SpeedCurve::Ramp { to, frames } => vec![3, u64::from(to.to_bits()), frames.get()],
            SpeedCurve::Steps(parts) => {
                let mut key = Vec::with_capacity(1 + parts.len() * 2);
                key.push(4);
                for (frame, value) in parts.iter() {
                    key.extend([*frame, u64::from(value.to_bits())]);
                }
                key
            }
        }
    }

    pub(super) fn curve_evidence(
        curves: &mut std::collections::HashMap<Vec<u64>, usize>,
        curve: &kithara::sync::SpeedCurve,
    ) -> serde_json::Value {
        let key = curve_evidence_key(curve);
        let next = curves.len();
        match curves.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                serde_json::json!({"curve": entry.get()})
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(next);
                serde_json::json!({"curve": next, "definition": format!("{curve:?}")})
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
use speed_curve_evidence::{curve_evidence, curve_evidence_key};

#[cfg(not(target_os = "android"))]
#[kithara::test]
fn curve_evidence_references_preserve_every_exact_definition() {
    use std::{collections::HashMap, num::NonZeroU64};

    use kithara::{signal::ExponentialApproach, sync::SpeedCurve};

    let approach = ExponentialApproach::new(1.0, 1.5, 240.0).expect("finite approach");
    let signed_zero = ExponentialApproach::new(1.0, 1.5, -0.0).expect("signed zero approach");
    let curves = [
        SpeedCurve::Constant(0.0),
        SpeedCurve::Constant(-0.0),
        SpeedCurve::Constant(1.0),
        SpeedCurve::Approach(approach),
        SpeedCurve::Approach(signed_zero),
        SpeedCurve::ApproachSteps(vec![(0, approach), (96, signed_zero)].into()),
        SpeedCurve::ApproachSteps(vec![(0, approach), (97, signed_zero)].into()),
        SpeedCurve::Ramp {
            to: 1.0,
            frames: NonZeroU64::new(96).expect("nonzero frames"),
        },
        SpeedCurve::Ramp {
            to: 1.0,
            frames: NonZeroU64::new(97).expect("nonzero frames"),
        },
        SpeedCurve::Steps(vec![(0, 1.0), (96, 1.5)].into()),
        SpeedCurve::Steps(vec![(0, 1.0), (96, 1.25)].into()),
    ];
    let mut keys = HashMap::new();
    let mut definitions = HashMap::new();
    for (index, curve) in curves.iter().cycle().take(curves.len() * 3).enumerate() {
        let evidence = curve_evidence(&mut keys, curve);
        let id = evidence["curve"].as_u64().expect("curve reference");
        if let Some(definition) = evidence.get("definition") {
            assert!(index < curves.len(), "each definition is emitted once");
            assert!(
                definitions
                    .insert(
                        id,
                        definition
                            .as_str()
                            .expect("full Debug definition")
                            .to_owned()
                    )
                    .is_none()
            );
        }
        assert_eq!(definitions[&id], format!("{curve:?}"));
    }
    assert_eq!(
        keys.len(),
        curves.len(),
        "every distinct bit pattern stays distinct"
    );
    assert_eq!(definitions.len(), curves.len());
}

pub(super) fn native_start_at(
    observation: &LinkObservation,
    item: TrackId,
    seq: Seq,
    slot: Slot,
) -> Option<i64> {
    observation.timeline.iter().rev().find_map(|entry| {
        if entry["event"].as_str() != Some("deck receipt")
            || entry["item"].as_u64() != Some(u64::from(item))
        {
            return None;
        }
        let details = &entry["details"];
        if details["seq"].as_u64() != Some(seq.get())
            || !details["parts"]
                .as_array()?
                .iter()
                .any(|part| part["Start"]["slot"].as_u64() == Some(u64::from(slot.get())))
        {
            return None;
        }
        details["applied_frame"].as_i64()
    })
}

#[derive(Clone, Copy, Debug)]
struct SpeedProjection {
    at: When<i64>,
    applied: Option<i64>,
    landing: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
enum CaptureWindow {
    AllPending,
    Frames(usize),
}

impl CaptureWindow {
    fn end_at(self, session: Option<SessionFrame>) -> Option<Option<i64>> {
        match self {
            Self::AllPending => Some(None),
            Self::Frames(frames) => {
                let frames = i64::try_from(frames).ok()?;
                Some(Some(i64::from(session?).checked_add(frames)?))
            }
        }
    }
}

fn project_speeds(observation: &LinkObservation, item: TrackId) -> Vec<SpeedProjection> {
    observation
        .speeds
        .iter()
        .filter(|speed| speed.item == item)
        .filter_map(|speed| {
            let receipt = observation
                .placement_receipts
                .iter()
                .find(|(owner, origin, receipt)| {
                    *owner == item
                        && *origin == LinkReceiptOrigin::Lane
                        && matches!(
                            receipt,
                            Settled::Applied { seq, .. } | Settled::Rejected { seq, .. }
                                if *seq == speed.seq
                        )
                });
            let applied = match receipt {
                Some((_, _, Settled::Applied { at, .. })) => Some(i64::from(*at)),
                Some((_, _, Settled::Rejected { .. })) => return None,
                _ => None,
            };
            let at = match speed.at {
                When::Next => When::Next,
                When::At(frame) => When::At(i64::from(frame)),
                When::Deferred => When::Deferred,
            };
            Some(SpeedProjection {
                at,
                applied,
                landing: speed.landing.map(|(_, at)| i64::from(at)),
            })
        })
        .collect()
}

fn stable_capture_at(
    speeds: &[SpeedProjection],
    start: i64,
    declick: i64,
    window_end: Option<i64>,
) -> Option<i64> {
    let stable = start.checked_add(declick)?;
    let has_pending = speeds.iter().any(|speed| {
        speed.applied.is_none()
            && match (speed.at, window_end) {
                (When::At(at), Some(end)) => at <= end,
                _ => true,
            }
    });
    if has_pending {
        return None;
    }
    speeds
        .iter()
        .filter_map(|speed| speed.applied.map(|applied| (speed, applied)))
        .try_fold(stable, |ready_at, (speed, applied)| {
            let completed = match speed.landing {
                Some(landing) => {
                    let fade = landing.checked_sub(applied).filter(|frames| *frames >= 0)?;
                    landing.checked_add(fade)?
                }
                None => applied,
            };
            Some(ready_at.max(completed))
        })
}

fn segment_custody(
    observation: &LinkObservation,
    item: TrackId,
    slot: Slot,
    segment: SegmentId,
) -> Option<(i64, serde_json::Value)> {
    let &(_, load) = observation.loads.iter().find(|(owner, _)| *owner == item)?;
    let (_, prepared) = observation
        .source_clocks
        .iter()
        .find(|(owner, _)| *owner == item)?;
    if segment == prepared.segment {
        return observation
            .placement_receipts
            .iter()
            .find_map(|(owner, origin, receipt)| {
                if *owner != item || *origin != LinkReceiptOrigin::Deck {
                    return None;
                }
                match receipt {
                    Settled::Applied { seq, at } if *seq == load => Some((
                        i64::from(*at),
                        serde_json::json!({
                            "operation": "Load", "load_seq": load.get(),
                            "applied_frame": i64::from(*at), "segment": segment.get(),
                            "slot": slot.get(),
                        }),
                    )),
                    _ => None,
                }
            });
    }
    observation.timeline.iter().rev().find_map(|entry| {
        if entry["event"].as_str() != Some("deck receipt")
            || entry["item"].as_u64() != Some(u64::from(item))
        {
            return None;
        }
        let details = &entry["details"];
        let applied_at = details["applied_frame"].as_i64()?;
        details["parts"]
            .as_array()?
            .iter()
            .any(|part| {
                part["Adopt"]["slot"].as_u64() == Some(u64::from(slot.get()))
                    && part["Adopt"]["segment"].as_u64() == Some(segment.get())
            })
            .then(|| (applied_at, details.clone()))
    })
}

#[derive(Default)]
struct DeckSetup {
    track: Option<TrackSettings>,
    fx: Vec<FxSlot>,
    initial_variants: Vec<usize>,
}

pub(super) fn assert_sync_binding(status: SyncStatus) {
    assert!(
        matches!(status, SyncStatus::On | SyncStatus::Correcting { .. }),
        "a playing synchronized track must expose its steady binding or finite correction: {status:?}"
    );
}

fn linked_mixer() -> kithara::play::DeckMixerConfig {
    kithara::play::DeckMixerConfig::builder()
        .eq_bands(0)
        .mix(
            kithara::play::DeckMixSettings::builder()
                .crossfader(
                    kithara::play::CrossfaderGain::checked(super::control::CONTROL_GAIN)
                        .expect("the control gain is a crossfader gain"),
                )
                .build(),
        )
        .build()
}

fn linked_queue(
    case: SyncCase,
    worker: &PlayWorker<TestPools>,
    trajectory: &TempoTrajectory,
    observation: &Arc<Mutex<LinkObservation>>,
    block_frames: usize,
    track: Option<TrackSettings>,
) -> kithara_integration_tests::offline::linked::LinkedQueue<TestPools> {
    Queue::new(
        QueueConfig::with_factory(LinkedFactory::new(
            LinkedConfig::builder()
                .inner(ObservedFactory::new(observation.clone()))
                .settings(LinkConfig::default())
                .trajectory(trajectory.clone())
                .build(),
        ))
        .mixer(linked_mixer())
        .track(track.unwrap_or_default())
        .should_autoplay(false)
        .prep(
            ResourcePrep::builder()
                .worker(worker.clone())
                .block_on_underrun(true)
                .warp(warp_config(block_frames))
                .maybe_response_budget_frames(case.response_budget)
                .build(),
        )
        .store(memory_asset_store())
        .build(),
    )
}

fn warp_config(block_frames: usize) -> WarpConfig {
    WarpConfig::builder()
        .render_quantum_frames(
            NonZeroUsize::new(block_frames.min(128)).expect("fixture render quantum"),
        )
        .build()
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Audible {
    Deck(usize),
    Mix,
}

impl Audible {
    const fn hears(self, deck: usize) -> bool {
        match self {
            Self::Deck(solo) => solo == deck,
            Self::Mix => true,
        }
    }

    #[cfg(not(target_os = "android"))]
    fn label(self) -> String {
        match self {
            Self::Deck(deck) => format!("deck-{deck}"),
            Self::Mix => "mix".to_owned(),
        }
    }
}

#[cfg(not(target_os = "android"))]
pub(super) mod artifact {
    use kithara_integration_tests::audio_artifact::{AudioArtifactTap, artifact_label};

    use super::{Audible, CHANNELS, Provider, SyncCase};

    pub(crate) fn open_tap(
        case: SyncCase,
        provider: Provider,
        audible: Audible,
        stream: &str,
    ) -> Option<AudioArtifactTap> {
        let mut tap = AudioArtifactTap::from_env(
            &format!(
                "{}-{}-{}-{stream}",
                artifact_label(),
                case.id,
                audible.label()
            ),
            case.sample_rate,
            CHANNELS,
        )
        .unwrap_or_else(|error| panic!("{}: open the listening artifact: {error}", case.id));
        if let Some(tap) = &mut tap {
            tap.evidence(
                "provider",
                serde_json::Value::String(format!("{provider:?}")),
            );
        }
        tap
    }
}

impl ProductHarness {
    pub(crate) async fn new(
        case: SyncCase,
        prepared: &PreparedSources,
        start: Start,
        audible: Audible,
    ) -> Self {
        Self::build(
            case,
            prepared,
            start,
            audible,
            BLOCK_FRAMES,
            None,
            DeckSetup::default(),
        )
        .await
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(crate) async fn add_seated_deck(&mut self, case: SyncCase) -> usize {
        let index = self.decks.len();
        hang_tick!(format!(
            "{}: inserting capacity contender deck {index}",
            case.id
        ));
        let observation = Arc::new(Mutex::new(LinkObservation {
            mixer: self
                .track
                .map(|_| kithara::render::bridge::DeckSnapshot::default()),
            capture: Some(LinkCapture::default()),
            ..LinkObservation::default()
        }));
        let queue = linked_queue(
            case,
            &self.worker,
            &self.trajectory,
            &observation,
            self.block_frames,
            self.track,
        );
        let deck = self
            .host
            .insert_linked(queue, observation)
            .await
            .unwrap_or_else(|error| panic!("{}: insert capacity contender: {error}", case.id));
        hang_reset!();
        self.decks.push(deck);
        index
    }

    pub(crate) fn assert_decoder_backend(&self, expected: EventDecoderBackend) {
        assert_eq!(self.decoder_backends.len(), self.decks.len());
        assert!(
            self.decoder_backends
                .iter()
                .all(|backend| *backend == expected),
            "requested decoder must own every source: {:?}",
            self.decoder_backends
        );
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn build(
        case: SyncCase,
        prepared: &PreparedSources,
        start: Start,
        audible: Audible,
        block_frames: usize,
        decoder: Option<DecoderBackend>,
        setup: DeckSetup,
    ) -> Self {
        let DeckSetup {
            track,
            fx,
            initial_variants,
        } = setup;
        assert!(
            initial_variants.is_empty() || initial_variants.len() == case.decks,
            "initial_variants must be empty or match deck count"
        );
        let provider = prepared.provider();
        let sources: Vec<_> = prepared
            .paths
            .iter()
            .cycle()
            .take(case.decks)
            .cloned()
            .collect();
        let source_uris = sources.clone();
        let pools = pools();
        let worker = PlayWorker::new(
            PlayWorkerConfig::builder(pools.clone())
                .maybe_capacity(case.capacity)
                .build(),
        );
        let sample_rate = NonZeroU32::new(case.sample_rate).expect("fixture sample rate");
        let render_block_frames = NonZeroU32::new(
            u32::try_from(block_frames).expect("offline render block count fits u32"),
        )
        .expect("offline render block count is non-zero");
        let settings = HostSettings::builder()
            .sample_rate(sample_rate)
            .tempo(Tempo::new(START_BPM).expect("initial tempo"))
            .metronome(
                MetronomeConfig::builder()
                    .level(METRONOME_DUCK)
                    .duck(METRONOME_DUCK)
                    .build(),
            )
            .build();
        let trajectory = settings.trajectory();
        let session = HostConfig::offline(pools)
            .fx_rack(fx)
            .max_block_frames(render_block_frames)
            .settings(settings)
            .build();
        let trace = usdt_trace::scope();
        let host = OfflineHostHarness::layered(session, None, |core| {
            LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
        })
        .await
        .unwrap_or_else(|error| panic!("{}: create offline Host: {error}", case.id));
        host.with(|host| host.metronome().set_enabled(true))
            .await
            .unwrap_or_else(|error| panic!("{}: metronome: {error}", case.id));
        hang_tick!(format!(
            "{}: publishing the offline clock and stream shape",
            case.id
        ));
        let _ = host.render(block_frames).await;
        hang_reset!();
        let output_frames = host.position();
        let master = host
            .attach_tap(
                Tap::Master,
                case.six_beat_frames()
                    .max(case.sample_rate as usize * MASTER_TAP_SECONDS)
                    * usize::from(CHANNELS),
            )
            .await
            .unwrap_or_else(|error| panic!("{}: master tap: {error}", case.id));
        let mut decks = Vec::with_capacity(sources.len());
        let mut ids = Vec::with_capacity(sources.len());
        let mut decoder_receivers = Vec::new();
        let mut decoded = Vec::with_capacity(sources.len());
        for (index, source) in sources.into_iter().enumerate() {
            hang_tick!(format!("{}: creating deck {index}", case.id));
            let observation = Arc::new(Mutex::new(LinkObservation {
                mixer: track.map(|_| kithara::render::bridge::DeckSnapshot::default()),
                capture: Some(LinkCapture::default()),
                ..LinkObservation::default()
            }));
            let queue = linked_queue(
                case,
                &worker,
                &trajectory,
                &observation,
                block_frames,
                track,
            );
            let deck = host
                .insert_linked(queue, observation)
                .await
                .unwrap_or_else(|error| panic!("{}: insert deck {index}: {error}", case.id));
            let store = if initial_variants.is_empty() {
                memory_asset_store()
            } else {
                AssetStore::builder(kithara_integration_tests::bufpool_ext::pools())
                    .backend(StorageBackend::Memory)
                    .cache_capacity(NonZeroUsize::new(128).expect("alignment cache is nonzero"))
                    .build()
            };
            let config = ResourceConfig::for_src(
                ResourceSrc::parse(&source)
                    .unwrap_or_else(|error| panic!("{}: parse source {source}: {error}", case.id)),
            )
            .downloader(
                prepared
                    .deck_b_downloader
                    .as_ref()
                    .filter(|_| index == 1)
                    .cloned()
                    .unwrap_or_else(|| prepared.server.modeled_downloader()),
            )
            .store(store)
            .initial_abr_mode(AbrMode::manual(
                initial_variants.get(index).copied().unwrap_or(0),
            ))
            .discriminator(format!("{}-{provider:?}-{index}", case.id));
            let events = deck.bus().scoped();
            decoder_receivers.push(events.subscribe::<DecoderEvent>());
            let config = config.events(events);
            let config = if let Some(backend) = decoder {
                config
                    .decoder(AudioDecoderConfig::builder().backend(backend).build())
                    .build()
            } else {
                config.build()
            };
            let control = deck.control().clone();
            let muted = !audible.hears(index);
            let (reference, observer) = super::control::DecodedRecorder::open();
            let id = host
                .run(move || {
                    control
                        .mix(When::Next, DeckMixSettingsChange::Muted(muted))
                        .expect("deck mute");
                    let item = control.append(TrackSource::Config(Box::new(config)))?;
                    control.attach_observer(item, observer);
                    Ok::<_, kithara::queue::QueueError>(item)
                })
                .await
                .unwrap_or_else(|error| panic!("{}: append deck {index}: {error}", case.id));
            decks.push(deck);
            ids.push(id);
            decoded.push(reference);
            hang_reset!();
        }
        let mut harness = Self {
            decks,
            failures: Vec::new(),
            block_frames,
            host,
            master,
            output_frames,
            provider,
            grids: prepared.grids().to_vec(),
            worker,
            trajectory,
            operation_grid: None,
            capture_marks: Vec::new(),
            host_grids: Vec::new(),
            decoded,
            source_uris,
            decoder_backends: Vec::new(),
            decoder_rates: Vec::new(),
            track,
            cues: (0..case.decks)
                .map(|deck| prepared.start_seconds(deck, start))
                .collect(),
            #[cfg(not(target_os = "android"))]
            tap: artifact::open_tap(case, provider, audible, "output").map(|tap| MetronomeTap {
                tap,
                delta_peak: 0.0,
            }),
            #[cfg(not(target_os = "android"))]
            master_tap: artifact::open_tap(case, provider, audible, "master"),
            _trace: trace,
        };
        let _ = harness.render(case, block_frames).await;
        hang_reset!();
        harness.wait_loaded(case, &ids).await;
        for (deck, mut receiver) in decoder_receivers.into_iter().enumerate() {
            let event = receiver
                .try_recv()
                .expect("the loaded source publishes its initial decoder")
                .event;
            if decoder.is_some() {
                eprintln!("DECODER_RECEIPT deck={deck} requested={decoder:?} event={event:?}");
            }
            let DecoderEvent::DecoderChanged {
                backend,
                cause: DecoderChangeCause::Initial,
                ..
            } = event
            else {
                panic!(
                    "the first source decoder event must identify the initial generation: {event:?}"
                );
            };
            harness.decoder_backends.push(backend);
            let rates =
                std::iter::from_fn(|| receiver.try_recv().ok()).find_map(|event| {
                    match event.event {
                        DecoderEvent::ResamplerConfigured {
                            input_rate,
                            output_rate,
                            ..
                        } => Some((input_rate, output_rate)),
                        _ => None,
                    }
                });
            harness.decoder_rates.push(rates);
        }
        if !case.defer_grid {
            harness.deliver_grids(case).await;
        }
        harness.set_tempo(case, case.start_bpm(), true).await;
        harness.warm_up_transport(case).await;
        if !case.paused {
            harness.start_staggered(case).await;
        }
        harness
    }

    pub(super) async fn capture(&mut self, case: SyncCase) -> Vec<f32> {
        let capture_frames = case.six_beat_frames();
        self.wait_playing(case, "capture_ready", CaptureWindow::Frames(capture_frames))
            .await;
        self.capture_blocks(case, capture_frames, capture_frames, CaptureMode::Playing)
            .await
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn capture_blocks(
        &mut self,
        case: SyncCase,
        capture_frames: usize,
        block_frames: usize,
        mode: CaptureMode,
    ) -> Vec<f32> {
        assert!(block_frames > 0, "capture block contains frames");
        self.tick_all(case).await;
        let paced = matches!(mode, CaptureMode::Paced);
        let requires_playing = matches!(mode, CaptureMode::Playing | CaptureMode::SourceBoundaries);
        let capture_kind = if paced { "paced" } else { "product" };
        let observed_frame = SessionFrame::new(
            i64::try_from(self.output_frames).expect("actual capture frame fits session axis"),
        );
        self.capture_marks.clear();
        for deck in &self.decks {
            let item = deck.current().expect("capture has its selected item").id;
            let (snapshot, slot) = deck
                .read_snapshot()
                .await
                .into_iter()
                .find(|(snapshot, _)| snapshot.track.item == item)
                .expect("capture has its selected source snapshot");
            if requires_playing || slot.state == kithara::render::bridge::SlotState::Playing {
                capture_packet_remaining(&slot);
                assert_eq!(
                    snapshot.track.mark, slot.mark,
                    "capture starts from one fresh Player and consumed mark"
                );
            }
            self.capture_marks.push((observed_frame, item, slot));
        }
        #[cfg(not(target_os = "android"))]
        self.mark("capture start");
        let mut pcm = Vec::with_capacity(capture_frames * usize::from(CHANNELS));
        while pcm.len() < capture_frames * usize::from(CHANNELS) {
            let remaining_frames =
                (capture_frames * usize::from(CHANNELS) - pcm.len()) / usize::from(CHANNELS);
            hang_tick!(format!(
                "{}: capturing at frame {} with {remaining_frames} frames remaining",
                case.id, self.output_frames
            ));
            let mut frames = remaining_frames.min(block_frames);
            if matches!(mode, CaptureMode::SourceBoundaries) {
                let packet_remaining = self
                    .decks
                    .iter()
                    .map(|deck| {
                        let item = deck
                            .current()
                            .unwrap_or_else(|| {
                                let (consumed, speeds) = deck.observe(|observation| {
                                    let speeds: Vec<_> = observation
                                        .speeds
                                        .iter()
                                        .map(|speed| {
                                            (
                                                u64::from(speed.item),
                                                speed.seq.get(),
                                                format!("{:?}", speed.at),
                                                speed.landing.map(|(_, at)| i64::from(at)),
                                            )
                                        })
                                        .collect();
                                    (observation.consumed.clone(), speeds)
                                });
                                panic!(
                                    "{}: capture lost its selected Playing item; deck={}, output_frame={}, captured_frames={}, expected_frames={}, consumed={:?}, speeds(item,seq,at,landing)={:?}",
                                    case.id,
                                    u64::from(deck.id()),
                                    self.output_frames,
                                    pcm.len() / usize::from(CHANNELS),
                                    capture_frames,
                                    consumed,
                                    speeds,
                                )
                            })
                            .id;
                        deck.observe(|observation| {
                            let (_, slot) = observation
                                .consumed
                                .iter()
                                .find(|(owner, _)| *owner == item)
                                .expect("capture has the selected consumed source");
                            capture_packet_remaining(slot)
                        })
                    })
                    .min()
                    .expect("product capture has at least one deck");
                frames = frames.min(
                    usize::try_from(packet_remaining).expect("capture packet length fits usize"),
                );
            }
            let started = paced.then(Instant::now);
            let block = self.render(case, frames).await;
            assert_eq!(
                block.len(),
                frames * usize::from(CHANNELS),
                "{}: {capture_kind} capture must retain every requested PCM frame",
                case.id,
            );
            pcm.extend(block);
            hang_reset!();
            if let Some(started) = started {
                let frames: f64 = frames.as_();
                let period = Duration::from_secs_f64(frames / f64::from(case.sample_rate));
                time::sleep(period.saturating_sub(started.elapsed())).await;
            }
        }
        self.tick_all(case).await;
        let capture_start = self.capture_marks[0].0;
        let capture_end = SessionFrame::new(
            i64::try_from(self.output_frames).expect("capture end fits the session axis"),
        );
        for deck in &self.decks {
            let item = deck
                .current()
                .expect("capture retains its selected Playing item")
                .id;
            let (snapshot, slot) = deck
                .read_snapshot()
                .await
                .into_iter()
                .find(|(snapshot, _)| snapshot.track.item == item)
                .expect("capture retains its selected source snapshot");
            if requires_playing || slot.state == kithara::render::bridge::SlotState::Playing {
                capture_packet_remaining(&slot);
                assert_eq!(
                    snapshot.track.mark, slot.mark,
                    "capture ends with one fresh Player and consumed mark"
                );
            }
            let marks = deck.observe(|observation| {
                observation
                    .capture
                    .as_ref()
                    .expect("native DeckPass capture")
                    .consumed
                    .iter()
                    .filter_map(|(at, owner, _, slot)| {
                        (*owner == item && *at > capture_start && *at <= capture_end)
                            .then_some((*at, *owner, *slot))
                    })
                    .collect::<Vec<_>>()
            });
            assert_eq!(
                marks.last().map(|(at, _, _)| *at),
                Some(capture_end),
                "capture retains its final native consumed frame"
            );
            for (_, _, slot) in &marks {
                if requires_playing || slot.state == kithara::render::bridge::SlotState::Playing {
                    capture_packet_remaining(slot);
                }
            }
            self.capture_marks.extend(marks);
        }
        self.capture_marks.sort_by_key(|(at, ..)| *at);
        kithara::platform::tokio::task::yield_now().await;
        #[cfg(not(target_os = "android"))]
        {
            self.mark("capture end");
            if let Some(tap) = &mut self.master_tap {
                let (beats, downbeats) = kithara_integration_tests::cochlea::marked_rhythm_markers(
                    &pcm,
                    CHANNELS,
                    case.sample_rate,
                );
                tap.evidence_typed(
                    "capture_markers",
                    &observation_evidence::CaptureMarkers { beats, downbeats },
                );
                let observations_json =
                    observation_evidence::serialize(&self.decks, &self.capture_marks);
                tap.evidence_raw_json("observations", observations_json);
            }
        }
        pcm
    }

    pub(crate) async fn capture_frames(
        &mut self,
        case: SyncCase,
        capture_frames: usize,
        block_frames: usize,
    ) -> Vec<f32> {
        self.capture_blocks(case, capture_frames, block_frames, CaptureMode::Fixed)
            .await
    }

    pub(crate) async fn capture_paced(
        &mut self,
        case: SyncCase,
        capture_frames: usize,
    ) -> Vec<f32> {
        self.capture_blocks(case, capture_frames, self.block_frames, CaptureMode::Paced)
            .await
    }

    pub(crate) async fn capture_source_frames(
        &mut self,
        case: SyncCase,
        capture_frames: usize,
        block_frames: usize,
    ) -> Vec<f32> {
        self.capture_blocks(
            case,
            capture_frames,
            block_frames,
            CaptureMode::SourceBoundaries,
        )
        .await
    }

    pub(super) fn declick_frames(sample_rate: NonZeroU32) -> usize {
        linked_mixer().declick_frames(sample_rate).get()
    }

    pub(super) fn captured_source_geometry(
        &mut self,
        case: SyncCase,
        frames: usize,
    ) -> Result<Vec<std::collections::BTreeMap<i64, super::consumed::Interval>>, String> {
        let (events, overflowed) = usdt_trace::recorded();
        #[cfg(not(target_os = "android"))]
        if let Some(tap) = &mut self.master_tap {
            tap.retain_native("source-native", &events, overflowed)
                .map_err(|error| error.to_string())?;
        }
        if overflowed {
            return Err("source correspondence requires complete native observations".to_owned());
        }
        let end = i64::try_from(self.output_frames).map_err(|error| error.to_string())?;
        let start = end
            .checked_sub(i64::try_from(frames).map_err(|error| error.to_string())?)
            .ok_or_else(|| "capture source window underflows".to_owned())?;
        #[cfg(not(target_os = "android"))]
        if let Some(tap) = &mut self.master_tap {
            tap.evidence(
            "native_capture_origin",
            serde_json::json!({
                "first_frame": start,
                "end_frame": end,
                "frames": frames,
                "coordinate_translation": "output_frame_minus_capture_origin; source mapping unchanged",
            }),
        );
        }
        eprintln!("NATIVE_CAPTURE_ORIGIN first_frame={start} end_frame={end} frames={frames}");
        self.source_geometry_from_events(case, frames, &events)
    }

    pub(super) fn source_geometry_from_events(
        &self,
        case: SyncCase,
        frames: usize,
        events: &[usdt_trace::ProbeEvent],
    ) -> Result<Vec<std::collections::BTreeMap<i64, super::consumed::Interval>>, String> {
        let end = i64::try_from(self.output_frames).map_err(|error| error.to_string())?;
        let start = end
            .checked_sub(i64::try_from(frames).map_err(|error| error.to_string())?)
            .ok_or_else(|| "capture source window underflows".to_owned())?;
        self.source_geometry_from_range(case, start, end, events)
    }

    pub(super) fn source_geometry_from_range(
        &self,
        case: SyncCase,
        start: i64,
        end: i64,
        events: &[usdt_trace::ProbeEvent],
    ) -> Result<Vec<std::collections::BTreeMap<i64, super::consumed::Interval>>, String> {
        self.decks
            .iter()
            .map(|deck| {
                let item = deck
                    .current()
                    .ok_or_else(|| "capture lost its requested item".to_owned())?
                    .id;
                super::consumed::Capture::from_events(u64::from(item), case.sample_rate, events)?
                    .trajectory(start..end)?
                    .into_iter()
                    .map(|(frame, interval)| {
                        frame
                            .checked_sub(start)
                            .map(|relative| (relative, interval))
                            .ok_or_else(|| "capture-relative output frame overflows".to_owned())
                    })
                    .collect()
            })
            .collect()
    }

    fn check_command_consumption(
        &self,
        speed: &LinkSpeed,
        first: Option<&SlotSnapshot>,
        issued: SessionFrame,
        expected: SessionFrame,
        failures: &mut Vec<String>,
    ) {
        let Some(info) = first.and_then(|slot| slot.source) else {
            failures.push("command capture lost its pre-command source identity".to_owned());
            return;
        };
        let Some((end, _, _)) = self.capture_marks.last() else {
            failures.push("command capture lost its final consumed frame".to_owned());
            return;
        };
        let result =
            super::consumed::Capture::for_track(u64::from(speed.item), info.spec.sample_rate.get())
                .and_then(|capture| {
                    capture.command_boundary(
                        i64::from(issued)..i64::from(*end),
                        info.render_revision,
                        speed.seq.get(),
                        i64::from(expected),
                    )
                });
        if let Err(error) = result {
            failures.push(error);
        }
    }

    fn check_command_law(
        &self,
        speed: &LinkSpeed,
        issued: SessionFrame,
        expected: SessionFrame,
        selected_jump: Option<(Duration, SessionFrame)>,
        failures: &mut Vec<String>,
    ) {
        let marks: Vec<_> = self
            .capture_marks
            .iter()
            .filter_map(|(frame, item, slot)| (*item == speed.item).then_some((*frame, *slot)))
            .collect();
        let mut recording = self.decoded[0].lock();
        let decoded = recording.view();
        match super::binding::commanded_span_failures(
            speed,
            issued,
            expected,
            &marks,
            selected_jump,
            decoded,
        ) {
            Ok(errors) if errors.is_empty() => {
                let late = super::binding::commanded_span_failures(
                    speed,
                    issued,
                    expected + kithara::signal::FrameCount::new(1),
                    &marks,
                    selected_jump.map(|(media, landing)| {
                        (media, landing + kithara::signal::FrameCount::new(1))
                    }),
                    decoded,
                );
                if !matches!(late, Ok(ref errors) if !errors.is_empty()) {
                    failures.push(format!(
                        "command source-law late-frame negative did not reject the PCM: {late:?}"
                    ));
                }
                let shifted = marks
                    .iter()
                    .map(|&(frame, mut slot)| {
                        if let Some(mut info) = slot.source
                            && info.render_revision == speed.seq.get()
                        {
                            info.source_span = Some(
                                info.source_span
                                    .and_then(|span| {
                                        span.scaled_from(
                                            (0, std::num::NonZeroU128::MIN),
                                            (1, std::num::NonZeroU128::MIN),
                                            (1, std::num::NonZeroU128::MIN),
                                        )
                                    })
                                    .ok_or_else(|| {
                                        "command source-law negative has no shifted span".to_owned()
                                    })?,
                            );
                            slot.source = Some(info);
                        }
                        Ok((frame, slot))
                    })
                    .collect::<Result<Vec<_>, String>>()
                    .and_then(|shifted| {
                        super::binding::commanded_span_failures(
                            speed,
                            issued,
                            expected,
                            &shifted,
                            selected_jump,
                            decoded,
                        )
                    });
                drop(recording);
                if !matches!(shifted, Ok(ref errors) if !errors.is_empty()) {
                    failures.push(format!(
                        "command source-law offset negative did not reject the PCM: {shifted:?}"
                    ));
                }
            }
            Ok(errors) => failures.extend(errors),
            Err(error) => failures.push(error),
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = CLEANUP_BUDGET, ctx = String)]
    pub(crate) async fn close(self) {
        let Self {
            host,
            decks,
            worker,
            master,
            decoded,
            #[cfg(not(target_os = "android"))]
            mut master_tap,
            #[cfg(not(target_os = "android"))]
            tap,
            _trace: trace,
            ..
        } = self;
        let cleanup_before = usdt_trace::count("harness_cleanup_joined");
        drop(decks);
        hang_tick!("linked playback: closing Host".to_owned());
        host.close().await;
        hang_tick!("linked playback: joining worker and TLS teardown".to_owned());
        join_playback_worker(__hang_detector.remaining(), move || {
            worker.shutdown_and_join()
        })
        .await
        .expect("linked playback worker teardown completes within its liveness budget");
        hang_reset!();
        kithara_test_utils::tracing::info!(
            target: "kithara_sync_probe",
            probe = "harness_cleanup_joined",
            owned_worker_joined = 1u64
        );
        let (events, overflowed) = usdt_trace::recorded();
        assert!(!overflowed, "cleanup observations must remain complete");
        assert_eq!(
            usdt_trace::count("harness_cleanup_joined"),
            cleanup_before + 1,
            "this owned cleanup must be observed before the scope ends"
        );
        assert!(
            events
                .iter()
                .any(|event| event.target == "kithara_sync_probe"
                    && event.probe == "harness_cleanup_joined"
                    && event.field("owned_worker_joined") == Some(1)),
            "the observation scope must remain armed through owned cleanup"
        );
        #[cfg(not(target_os = "android"))]
        if let Some(master_tap) = &mut master_tap {
            master_tap
                .retain_native("cleanup-native", &events, overflowed)
                .expect("retain actual cleanup tape");
        }
        drop((master, decoded));
        #[cfg(not(target_os = "android"))]
        drop((tap, master_tap));
        drop(trace);
    }

    pub(crate) async fn command_boundary_failures(
        &self,
        issued: SessionFrame,
        expected: SessionFrame,
        first_speed: usize,
        jump: Option<SessionFrame>,
    ) -> Vec<String> {
        use ::kithara::play::Settled;
        use kithara::command::When;

        let host_grid = self.host.session_grid().await;
        let source_rate = self.host.spec().await.sample_rate;
        let model = self.provider_grid(0);
        let deck = &self.decks[0];
        let mut failures = Vec::new();
        deck.observe(|observation| {
            let speeds = &observation.speeds[first_speed..];
            let [speed] = speeds else {
                failures.push(format!(
                    "one command produced {} lane speed operations",
                    speeds.len()
                ));
                return;
            };
            if speed.at != When::At(expected) {
                failures.push(format!(
                    "lane speed admitted at {:?}, expected {expected:?}",
                    speed.at
                ));
            }
            if speed.landing.map(|(_, frame)| frame) != jump {
                failures.push(format!(
                    "lane jump landing differs: {:?}, expected {jump:?}",
                    speed.landing
                ));
            }
            let applied = observation.settled.iter().any(|(item, receipt)| {
                *item == speed.item
                    && matches!(receipt, Settled::Applied { seq, at }
                    if *seq == speed.seq && *at == expected)
            });
            if !applied {
                failures.push(format!(
                    "lane command {:?} has no exact Applied at {expected:?}",
                    speed.seq
                ));
            }
            let first = self.capture_marks.first().and_then(|(frame, item, slot)| {
                (*frame == issued && *item == speed.item).then_some(*slot)
            });
            if first != speed.consumed {
                failures
                    .push("command capture lost its actual pre-command consumed slot".to_owned());
            }
            let mut selected_jump = None;
            if let Some(landing) = jump {
                let anchor = (|| {
                    let before =
                        first.ok_or_else(|| "jump has no actual consumed source".to_owned())?;
                    let mark = before
                        .mark
                        .ok_or_else(|| "jump has no source mark".to_owned())?;
                    let media_origin = before
                        .source
                        .and_then(|info| info.media_origin)
                        .ok_or_else(|| "jump has no immutable media origin".to_owned())?;
                    let elapsed = Duration::from_secs_f64(
                        (i64::from(landing) - i64::from(issued))
                            .to_f64()
                            .ok_or_else(|| "jump duration is not representable".to_owned())?
                            / f64::from(source_rate.get()),
                    );
                    let projected = mark
                        .position
                        .checked_sub(media_origin)
                        .and_then(|position| position.checked_add(elapsed))
                        .ok_or_else(|| "jump projection overflows the source axis".to_owned())?;
                    let anchor = super::binding::select_nearest(
                        &model,
                        source_rate,
                        &host_grid,
                        projected,
                        landing,
                        4,
                    )?;
                    let (actual, at) = speed
                        .landing
                        .ok_or_else(|| "SYNC command has no actual jump target".to_owned())?;
                    let mut errors =
                        anchor.command_failures(&model, source_rate, &host_grid, actual, at)?;
                    let consumed = observation
                        .consumed
                        .iter()
                        .find_map(|(item, slot)| (*item == speed.item).then_some(*slot))
                        .ok_or_else(|| "jump has no final consumed PCM".to_owned())?;
                    errors.extend(anchor.consumption_failures(
                        &model,
                        source_rate,
                        &host_grid,
                        consumed,
                        mark.lane.segment,
                    )?);
                    Ok::<_, String>((errors, (anchor.media, landing)))
                })();
                match anchor {
                    Ok((errors, target)) => {
                        failures.extend(errors);
                        selected_jump = Some(target);
                    }
                    Err(error) => failures.push(error),
                }
            }
            self.check_command_law(speed, issued, expected, selected_jump, &mut failures);
            self.check_command_consumption(speed, first.as_ref(), issued, expected, &mut failures);
        });
        failures
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn deliver_grids(&self, case: SyncCase) {
        for (index, deck) in self.decks.iter().enumerate() {
            hang_tick!(format!("deliver_grids: deck {index}"));
            let item = deck.current().expect("selected item").id;
            let model = self.provider_grid(index);
            let target = deck.id();
            self.host
                .send(LinkedHostCommand::Grid {
                    deck: target,
                    answer: GridAnswer {
                        item,
                        model: Ok((*model).clone()),
                    },
                })
                .await
                .unwrap_or_else(|error| panic!("{}: deliver grid {index}: {error}", case.id));
            hang_reset!();
        }
    }

    pub(crate) async fn grid_anchor_failures(
        &mut self,
        case: SyncCase,
        required_placements: Option<usize>,
    ) -> Vec<String> {
        use ::kithara::play::Settled;
        use kithara_integration_tests::offline::linked::LinkReceiptOrigin;

        let host_grid = self.host.session_grid().await;
        let Some(selection_grid) = self.operation_grid.as_ref() else {
            return vec!["no published Host grid was captured before the operations".to_owned()];
        };
        let mut failures = Vec::new();
        let mut evidence = Vec::new();
        let stagger_seconds = 3.0 / 8.0 * 60.0 / case.start_bpm();
        for (index, deck) in self.decks.iter().enumerate() {
            let item = deck.current().expect("selected anchor track").id;
            let model = self.provider_grid(index);
            let stagger: f64 = index.as_();
            let requested = Duration::from_secs_f64(self.cues[index] + stagger * stagger_seconds);
            let result = deck.observe(|observation| {
                let evaluation_rate = observation.consumed_rate
                    .ok_or_else(|| "no consumed grid evaluation axis".to_owned())?;
                let consumed = observation.consumed.iter()
                    .find_map(|(owner, slot)| (*owner == item).then_some(*slot))
                    .ok_or_else(|| "no actual consumed anchor slot".to_owned())?;
                let placements = observation.placements.iter()
                    .filter(|placement| placement.item == item).collect::<Vec<_>>();
                let required_placements = super::binding::relocation_count(
                    observation, item, &model, case, required_placements,
                )?;
                if required_placements.is_some_and(|required| placements.len() != required) {
                    return Err(format!(
                        "expected {:?} admitted relocations, found {}",
                        required_placements, placements.len()
                    ));
                }
                let mut bindings = Vec::new();
                for (ordinal, placement) in placements.iter().enumerate() {
                    let required = super::binding::relocation_request(
                        case.order, ordinal + 1 == placements.len(), requested,
                        placement.planned.as_ref()
                            .map(|projected| projected.0)
                            .map_err(|error| format!("pre-emission source projection failed: {error}")),
                    )?;
                    let lead = placement.delivery.get()
                        .checked_add(placement.before.ring_depth.get())
                        .and_then(|lead| lead.checked_add(placement.before.engine_latency.get()))
                        .and_then(|lead| lead.checked_add(placement.before.declick.get()))
                        .ok_or_else(|| "placement lead does not fit the Host frame axis".to_owned())?;
                    let expected_at = placement.now + kithara::signal::FrameCount::new(lead);
                    let anchor = super::binding::select_nearest(
                        &model, evaluation_rate, selection_grid, required, expected_at, 4,
                    )?;
                    let errors = anchor.command_failures(
                        &model, evaluation_rate, selection_grid, placement.to, placement.at,
                    )?;
                    if !errors.is_empty() {
                        return Err(format!("placement {:?}: {}", placement.seq, errors.join("; ")));
                    }
                    let admitted_at = anchor.frame - placement.before.declick;
                    let applied = observation.placement_receipts.iter()
                        .filter(|(owner, origin, settled)| {
                            *owner == item && *origin == LinkReceiptOrigin::Lane
                                && matches!(settled, Settled::Applied { seq, at }
                                    if *seq == placement.seq && *at == admitted_at)
                        }).count();
                    if placement.aligned && applied != 1 {
                        return Err(format!("relocation {:?} has {applied} owned Lane Applied receipts at {:?}", placement.seq, admitted_at));
                    }
                    if !placement.aligned {
                        let applied = observation.placement_applied.iter()
                            .find_map(|(owner, seq, applied)| (*owner == item && *seq == placement.seq).then_some(*applied));
                        if applied != Some(true) {
                            return Err(format!("Jump {:?} has no owned Applied outcome: {:?}", placement.seq, applied));
                        }
                    }
                    let segment = placement.consumed.mark
                        .ok_or_else(|| "admitted relocation has no prior consumed segment".to_owned())?.lane.segment;
                    if ordinal + 1 == placements.len() {
                        let status = observation.tracks.iter().find(|track| track.track.item == item)
                            .ok_or_else(|| "selected relocation has no published Linked snapshot".to_owned())?.sync;
                        let errors = if matches!(status, kithara::link::SyncStatus::Correcting { .. }) {
                            anchor.corrected_consumption_failures(&model, &host_grid, consumed, segment, observation, item)?
                        } else {
                            anchor.consumption_failures(&model, evaluation_rate, &host_grid, consumed, segment)?
                        };
                        if !errors.is_empty() {
                            return Err(errors.join("; "));
                        }
                    }
                    bindings.push(serde_json::json!({
                        "item": u64::from(item), "seq": placement.seq.get(),
                        "requested_media_ns": required.as_nanos().to_string(),
                        "selected_media_ns": anchor.media.as_nanos().to_string(),
                        "source_beat": anchor.source_beat, "host_beat": anchor.host_beat,
                        "target_frame": i64::from(anchor.frame),
                        "scheduled_lane_frame": i64::from(admitted_at), "segment": segment.get(),
                        "lane_applied_frame": placement.aligned.then_some(i64::from(admitted_at)),
                        "aligned": placement.aligned,
                        "owned_applied": observation.placement_applied.iter().find_map(|(owner, seq, applied)|
                            (*owner == item && *seq == placement.seq).then_some(*applied)),
                        "evaluation_rate": evaluation_rate.get(),
                        "selection_grid": format!("{:?}", selection_grid.stamp()),
                        "consumption_grid": format!("{:?}", host_grid.stamp()),
                        "decoder_rates": self.decoder_rates[index],
                        "consumed_mark": format!("{:?}", consumed.mark),
                        "media_origin_ns": consumed.source.and_then(|info| info.media_origin).map(|origin| origin.as_nanos().to_string()),
                    }));
                }
                Ok(bindings)
            });
            match result {
                Ok(binding) => evidence.push(binding),
                Err(error) => failures.push(format!("deck {index}: {error}")),
            }
        }
        #[cfg(not(target_os = "android"))]
        if let Some(tap) = &mut self.master_tap {
            tap.evidence(
                if required_placements.is_some() {
                    "grid_anchors_required_placements"
                } else {
                    "grid_anchors"
                },
                serde_json::json!(evidence),
            );
        }
        failures
    }

    pub(crate) async fn grid_binding_failures(&mut self, case: SyncCase) -> Vec<String> {
        use ::kithara::play::TrackStatus as OwnerTrackStatus;
        let host_grid = self.host.session_grid().await;
        let mut failures = Vec::new();
        let mut evidence = Vec::new();
        for (index, deck) in self.decks.iter().enumerate() {
            let item = deck.current().expect("selected binding track").id;
            let (snapshot, slot) = deck
                .read_snapshot()
                .await
                .into_iter()
                .find(|(snapshot, _)| snapshot.track.item == item)
                .expect("real Player snapshot and consumed slot from one DeckPass");
            assert!(matches!(
                snapshot.track.status,
                OwnerTrackStatus::Playing { .. }
            ));
            assert_sync_binding(snapshot.sync);
            let evaluation_rate = deck
                .observe(|observation| observation.consumed_rate)
                .expect("real DeckPass grid evaluation axis");
            assert_eq!(
                snapshot.track.mark, slot.mark,
                "the Player snapshot reads that consumed PCM mark"
            );
            assert_eq!(
                evaluation_rate.get(),
                case.sample_rate,
                "the consumed DeckPass declares the grid evaluation axis"
            );
            let model = self.provider_grid(index);
            let (capture_frame, initial) = self
                .capture_marks
                .iter()
                .find_map(|(frame, owner, slot)| (*owner == item).then_some((*frame, *slot)))
                .expect("unchanged capture's actual initial consumed mark");
            let Some(capture_start) = self.capture_marks.iter().find_map(|(_, owner, slot)| {
                (*owner == item && slot.state == kithara::render::bridge::SlotState::Playing)
                    .then_some(*slot)
            }) else {
                failures.push(format!(
                    "deck {index}: original capture has no actual consumed Playing slot"
                ));
                continue;
            };
            if initial.state != kithara::render::bridge::SlotState::Playing {
                let first = capture_start
                    .mark
                    .expect("actual Playing capture has a consumed mark");
                let started = deck.observe(|observation| {
                    observation.starts.iter().any(|(owner, seq)| {
                        *owner == item
                            && observation.placement_receipts.iter().any(
                                |(owner, origin, receipt)| {
                                    *owner == item
                                        && *origin == LinkReceiptOrigin::Deck
                                        && matches!(receipt, Settled::Applied { seq: answered, at }
                            if answered == seq && *at >= capture_frame && *at <= first.session)
                                },
                            )
                    })
                });
                if !started
                    || initial
                        .source
                        .map(|info| (info.segment, info.source_revision, info.media_origin))
                        != capture_start
                            .source
                            .map(|info| (info.segment, info.source_revision, info.media_origin))
                    || initial
                        .mark
                        .is_some_and(|mark| mark.lane.segment != first.lane.segment)
                {
                    failures.push(format!("deck {index}: initially stopped capture lacks real owned Start Applied custody or stable source origin/Segment"));
                    continue;
                }
            }
            let mut declared = super::binding::DeclaredSource::new(Arc::clone(&model));
            let law = deck.observe(|observation| -> Result<_, String> {
                let mut history_failures = Vec::new();
                super::binding::published_host_history(
                    observation,
                    &self.host_grids,
                    evaluation_rate,
                    &mut history_failures,
                )?;
                let (speed, mut law_failures, evidence, reference) = super::binding::executed_law(
                    &mut declared,
                    &host_grid,
                    observation,
                    &snapshot,
                    capture_start,
                    slot,
                )?;
                law_failures.extend(history_failures);
                Ok((speed, law_failures, evidence, reference))
            });
            let (actual_speed, reference) = match law {
                Ok((speed, law_failures, law_evidence, reference)) => {
                    failures.extend(
                        law_failures
                            .into_iter()
                            .map(|failure| format!("deck {index}: {failure}")),
                    );
                    evidence.push(law_evidence);
                    (speed, reference)
                }
                Err(error) => {
                    failures.push(format!("deck {index}: {error}"));
                    continue;
                }
            };
            if matches!(snapshot.sync, kithara::link::SyncStatus::Correcting { .. }) {
                continue;
            }
            let binding = super::binding::check(
                &model,
                evaluation_rate,
                &host_grid,
                slot,
                actual_speed.as_(),
                4,
                reference,
            );
            match binding {
                Ok(binding) => {
                    failures.extend(
                        binding
                            .failures()
                            .into_iter()
                            .map(|failure| format!("deck {index}: {failure}")),
                    );
                    evidence.push(binding.evidence());
                }
                Err(error) => failures.push(format!("deck {index}: {error}")),
            }
        }
        #[cfg(not(target_os = "android"))]
        if let Some(tap) = &mut self.master_tap {
            tap.evidence("grid_bindings", serde_json::json!(evidence));
        }
        failures
    }

    #[cfg(not(target_os = "android"))]
    pub(super) fn keylock_reference(
        &mut self,
        case: SyncCase,
        deck: usize,
        retained_frames: usize,
        controls: WarpControls,
    ) -> Result<super::control::KeylockReference, String> {
        let selected = &self.decks[deck];
        let item = selected.current().expect("key-lock capture item").id;
        if selected
            .track_source(item)
            .as_ref()
            .and_then(TrackSource::uri)
            != Some(self.source_uris[deck].as_str())
        {
            return Err(format!(
                "deck {deck}: selected source differs from the requested provider URI"
            ));
        }
        let mark = self
            .capture_marks
            .iter()
            .rev()
            .find_map(|(_, owner, slot)| (*owner == item).then_some(slot.mark).flatten())
            .ok_or_else(|| "key-lock capture has no consumed mark".to_owned())?;
        let capture = super::consumed::Capture::for_track(u64::from(item), case.sample_rate)?;
        let end = i64::try_from(self.output_frames).map_err(|error| error.to_string())?;
        let frames = i64::try_from(retained_frames).map_err(|error| error.to_string())?;
        let decoded = self.decoded[deck].lock().view().clone();
        let asset = self
            .provider
            .control_reference(deck)
            .ok_or_else(|| "key-lock source has no independent native fixture".to_owned())?;
        let source =
            kithara_test_fixtures::reference::audio(&asset).map_err(|error| error.to_string())?;
        let config = warp_config(self.block_frames).starting_at(1.0, controls);
        selected.observe(|observation| {
            super::control::KeylockReference::new(
                observation,
                item,
                mark,
                &capture,
                end - frames..end,
                (decoded, source),
                &config,
            )
        })
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) fn mark(&mut self, label: &str) {
        if let Some(tap) = &mut self.tap {
            tap.tap.mark(label);
        }
        if let Some(tap) = &mut self.master_tap {
            tap.mark(label);
        }
    }

    pub(crate) async fn new_for_block(
        case: SyncCase,
        prepared: &PreparedSources,
        start: Start,
        audible: Audible,
        block_frames: usize,
    ) -> Self {
        Self::build(
            case,
            prepared,
            start,
            audible,
            block_frames,
            None,
            DeckSetup::default(),
        )
        .await
    }

    pub(crate) async fn new_with_decoder(
        case: SyncCase,
        prepared: &PreparedSources,
        start: Start,
        audible: Audible,
        decoder: DecoderBackend,
    ) -> Self {
        Self::build(
            case,
            prepared,
            start,
            audible,
            BLOCK_FRAMES,
            Some(decoder),
            DeckSetup::default(),
        )
        .await
    }

    pub(super) async fn new_with_track(
        case: SyncCase,
        prepared: &PreparedSources,
        start: Start,
        audible: Audible,
        track: TrackSettings,
        fx: Vec<FxSlot>,
    ) -> Self {
        Self::build(
            case,
            prepared,
            start,
            audible,
            BLOCK_FRAMES,
            None,
            DeckSetup {
                track: Some(track),
                fx,
                ..DeckSetup::default()
            },
        )
        .await
    }

    pub(super) async fn new_with_variant_capture(
        case: SyncCase,
        prepared: &PreparedSources,
        decoder: DecoderBackend,
        variants: [usize; 2],
        fx: Vec<FxSlot>,
    ) -> Self {
        Self::build(
            case,
            prepared,
            Start::Seconds(0.0),
            Audible::Mix,
            BLOCK_FRAMES,
            Some(decoder),
            DeckSetup {
                track: Some(TrackSettings::default()),
                fx,
                initial_variants: variants.to_vec(),
            },
        )
        .await
    }

    pub(crate) async fn physical_failures(
        &mut self,
        case: SyncCase,
        deck: usize,
        pcm: &[f32],
        wrong_source: &kithara_integration_tests::pcm_oracle::Audio,
        jump: Option<(SessionFrame, SessionFrame)>,
    ) -> Vec<String> {
        self.physical_reference(case, deck, pcm, wrong_source, jump)
            .await
            .err()
            .into_iter()
            .collect()
    }

    pub(crate) async fn physical_mix_failures(
        &mut self,
        case: SyncCase,
        pcm: &[f32],
        wrong_sources: &[kithara_integration_tests::pcm_oracle::Audio],
    ) -> Vec<String> {
        let mut inputs = Vec::with_capacity(self.decks.len());
        let mut items = Vec::with_capacity(self.decks.len());
        let mut ledger_points = 0usize;
        for (deck, selected) in self.decks.iter().enumerate() {
            let item = selected
                .current()
                .expect("selected physical mix capture item")
                .id;
            if selected
                .track_source(item)
                .as_ref()
                .and_then(TrackSource::uri)
                != Some(self.source_uris[deck].as_str())
            {
                return vec![format!(
                    "deck {deck}: selected source differs from the requested provider URI"
                )];
            }
            let grid = self.provider_grid(deck);
            let marks: Vec<_> = self
                .capture_marks
                .iter()
                .filter_map(|(frame, owner, slot)| (*owner == item).then_some((*frame, *slot)))
                .collect();
            ledger_points += marks.len();
            let decoded = self.decoded[deck].lock().view().clone();
            let consumed =
                match super::consumed::Capture::for_track(u64::from(item), case.sample_rate) {
                    Ok(consumed) => consumed,
                    Err(error) => return vec![format!("deck {deck}: {error}")],
                };
            let wrong = &wrong_sources[deck];
            let wrong_source = kithara_integration_tests::pcm_oracle::Audio {
                samples: wrong.samples.clone(),
                channels: wrong.channels,
                sample_rate: wrong.sample_rate,
            };
            items.push(u64::from(item));
            inputs.push(super::control::MixDeckInput {
                deck,
                decoded,
                marks,
                consumed,
                grid,
                wrong_source,
            });
        }
        #[cfg(not(target_os = "android"))]
        let frames = pcm.len() / usize::from(CHANNELS);
        let pcm = pcm.to_vec();
        let sample_rate = case.sample_rate;
        let result = kithara::platform::tokio::task::spawn_blocking(move || {
            super::control::check_physical_mix(&pcm, sample_rate, &inputs)
        })
        .await
        .expect("physical mix PCM reference analysis must join");
        #[cfg(not(target_os = "android"))]
        if let Some(tap) = &mut self.master_tap {
            tap.evidence(
            "physical_capture",
            serde_json::json!({
                "boundary": "postdecoder/SRC PCM through actual Warp SourceSpan to Master (Audible::Mix)",
                "sources": self.source_uris,
                "items": items,
                "mix_gain": super::control::CONTROL_GAIN,
                "frames": frames,
                "ledger_points": ledger_points,
                "failures": result.as_ref().err().into_iter().collect::<Vec<_>>(),
            }),
        );
        }
        result.err().into_iter().collect()
    }

    pub(crate) async fn physical_reference(
        &mut self,
        case: SyncCase,
        deck: usize,
        pcm: &[f32],
        wrong_source: &kithara_integration_tests::pcm_oracle::Audio,
        jump: Option<(SessionFrame, SessionFrame)>,
    ) -> Result<Vec<f32>, String> {
        let selected = &self.decks[deck];
        let item = selected
            .current()
            .expect("selected physical capture item")
            .id;
        if selected
            .track_source(item)
            .as_ref()
            .and_then(TrackSource::uri)
            != Some(self.source_uris[deck].as_str())
        {
            return Err(format!(
                "deck {deck}: selected source differs from the requested provider URI"
            ));
        }
        let grid = self.provider_grid(deck);
        let marks: Vec<_> = self
            .capture_marks
            .iter()
            .filter_map(|(frame, owner, slot)| (*owner == item).then_some((*frame, *slot)))
            .collect();
        let recorder = Arc::clone(&self.decoded[deck]);
        #[cfg(not(target_os = "android"))]
        let frames = pcm.len() / usize::from(CHANNELS);
        #[cfg(not(target_os = "android"))]
        let ledger_points = marks.len();
        let pcm = pcm.to_vec();
        let wrong_source = kithara_integration_tests::pcm_oracle::Audio {
            samples: wrong_source.samples.clone(),
            channels: wrong_source.channels,
            sample_rate: wrong_source.sample_rate,
        };
        let consumed = super::consumed::Capture::for_track(u64::from(item), case.sample_rate);
        let reference = kithara::platform::tokio::task::spawn_blocking(move || {
            let decoded = recorder.lock().view().clone();
            decoded.check_physical(&pcm, &marks, &consumed?, &grid, &wrong_source, jump)
        })
        .await
        .expect("physical PCM reference analysis must join");
        #[cfg(not(target_os = "android"))]
        if let Some(tap) = &mut self.master_tap {
            tap.evidence(
                "physical_capture",
                serde_json::json!({
                    "boundary": "postdecoder/SRC PCM through actual Warp SourceSpan to Master",
                    "source": self.source_uris[deck], "item": u64::from(item),
                    "mix_gain": super::control::CONTROL_GAIN,
                    "frames": frames, "ledger_points": ledger_points,
                    "failures": reference.as_ref().err().into_iter().collect::<Vec<_>>(),
                }),
            );
        }
        reference
    }

    pub(crate) async fn play_all(&self) {
        let controls: Vec<_> = self
            .decks
            .iter()
            .map(|deck| deck.control().clone())
            .collect();
        self.host
            .run(move || {
                for control in &controls {
                    control.play();
                }
            })
            .await;
    }

    pub(crate) fn provider_grid(&self, deck: usize) -> Arc<BeatGridModel> {
        self.grids[deck % self.grids.len()].clone()
    }

    #[cfg(not(target_os = "android"))]
    fn record_capture_readiness_failure(
        &mut self,
        event: &str,
        declick: i64,
        window: CaptureWindow,
        rejected_mark_pair: Option<(
            TrackId,
            Option<kithara::render::bridge::SlotMark>,
            kithara::render::bridge::SlotMark,
        )>,
    ) {
        let decks: Vec<_> = self.decks.iter().map(|deck| deck.observe(|observation| {
            let item = deck.current().map(|entry| entry.id);
            let track = observation.tracks.iter()
                .find(|track| Some(track.track.item) == item).map(|track| &track.track);
            let slot = observation.consumed.iter()
                .find(|(owner, _)| Some(*owner) == item).map(|(_, slot)| *slot);
            let mark = slot.and_then(|slot| slot.mark);
            let info = slot.and_then(|slot| slot.source);
            let seq = observation.starts.iter().rev()
                .find(|(owner, _)| Some(*owner) == item).map(|(_, seq)| *seq);
            let slot_id = track.and_then(|track| track.slot);
            let at = item.zip(seq).zip(slot_id)
                .and_then(|((item, seq), slot)| native_start_at(observation, item, seq, slot));
            let stable_at = item.zip(at).and_then(|(item, at)| {
                let window_end = window.end_at(mark.map(|mark| mark.session))?;
                let speeds = project_speeds(observation, item);
                stable_capture_at(&speeds, at, declick, window_end)
            });
            let custody = item.zip(info).zip(slot_id)
                .and_then(|((item, info), slot)| segment_custody(observation, item, slot, info.segment));
            let owns_segment = mark.zip(custody.as_ref()).is_some_and(|(mark, (at, _))| {
                *at <= i64::from(mark.session)
            });
            let predicates = [
                ("current_item", item.is_some()),
                ("track_snapshot", track.is_some()),
                ("pending_lane_clear", track.is_some_and(|track| !track.pending_lane)),
                ("owner_playing", track.is_some_and(|track| matches!(track.status, kithara::play::TrackStatus::Playing { .. }))),
                ("consumed_slot", slot.is_some()),
                ("consumed_mark", mark.is_some()),
                ("source_payload", info.is_some()),
                ("consumed_playing", slot.is_some_and(|slot| slot.state == kithara::render::bridge::SlotState::Playing)),
                ("unity_gain", slot.is_some_and(|slot| slot.gain == 1.0)),
                ("matching_marks", track.zip(mark).is_some_and(|(track, mark)| track.mark == Some(mark))),
                ("matching_segment", mark.zip(info).is_some_and(|(mark, info)| mark.lane.segment == info.segment)),
                ("actual_start", seq.is_some()),
                ("applied_start", at.is_some()),
                ("declick_complete", mark.zip(stable_at).is_some_and(|(mark, stable)| i64::from(mark.session) >= stable)),
                ("current_segment_custody", owns_segment),
            ];
            let failed: Vec<_> = predicates.iter().filter_map(|(name, passed)| (!*passed).then_some(*name)).collect();
            let receipts: Vec<_> = observation.placement_receipts.iter().rev()
                .filter(|(owner, origin, _)| Some(*owner) == item && *origin == LinkReceiptOrigin::Deck)
                .take(6).map(|(_, _, receipt)| format!("{receipt:?}")).collect();
            let start_outcomes: Vec<_> = observation.timeline.iter()
                .filter(|entry| entry["event"].as_str() == Some("deck receipt")
                    && entry["item"].as_u64() == item.map(u64::from)
                    && entry["details"]["seq"].as_u64() == seq.map(Seq::get))
                .map(|entry| &entry["details"]).collect();
            let latest_start = seq.and_then(|seq| observation.timeline.iter().rev().find(|entry| {
                entry.get("event").and_then(serde_json::Value::as_str) == Some("deck receipt")
                    && entry.get("item").and_then(serde_json::Value::as_u64) == item.map(u64::from)
                    && entry.get("details").and_then(|details| details.get("seq")).and_then(serde_json::Value::as_u64) == Some(seq.get())
            })).and_then(|entry| entry.get("details"));
            serde_json::json!({
                "deck": u64::from(deck.id()), "item": item.map(u64::from),
                "failed_predicates": failed, "predicates": predicates,
                "track": format!("{track:?}"), "slot": format!("{slot:?}"),
                "latest_start_seq": seq.map(Seq::get), "latest_start_receipt": latest_start,
                "start_applied": at, "start_outcomes": start_outcomes,
                "stable_at": stable_at, "declick_frames": declick,
                "current_segment_custody": custody.iter().map(|(_, proof)| proof).collect::<Vec<_>>(), "latest_deck_receipts": receipts,
            })
        })).collect();
        if let Some(tap) = &mut self.master_tap {
            tap.evidence(event, serde_json::json!({
            "output_frame": self.output_frames,
            "rejected_mark_pair": rejected_mark_pair.map(|(item, track, consumed)| serde_json::json!({
                "item": u64::from(item), "track": format!("{track:?}"), "consumed": format!("{consumed:?}"),
            })),
            "decks": decks,
        }));
        }
    }

    fn record_tempo_failure(&mut self, failure: String) {
        if !self
            .failures
            .iter()
            .any(|failure| failure.starts_with("tempo request"))
        {
            self.failures.push(failure);
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(crate) async fn render(&mut self, case: SyncCase, frames: usize) -> Vec<f32> {
        hang_tick!(format!(
            "{}: rendering {frames} frames from {}",
            case.id, self.output_frames
        ));
        let start_frame = SessionFrame::new(
            i64::try_from(self.output_frames).expect("observed Host frame fits its session axis"),
        );
        let start = self.output_frames;
        let end = start
            .checked_add(u64::try_from(frames).expect("render frame count fits u64"))
            .expect("offline render timeline fits u64");
        let (before, samples, grid) = self
            .host
            .render_observed(frames, |host| host.snapshot())
            .await;
        self.host_grids.push((start_frame, before));
        assert_eq!(self.host.position(), end);
        hang_reset!();
        let end_frame = SessionFrame::new(
            i64::try_from(end).expect("observed Host frame fits its session axis"),
        );
        self.host_grids.push((end_frame, grid));
        self.output_frames = end;
        self.tick_all(case).await;
        #[cfg(not(target_os = "android"))]
        if let Some(tap) = &mut self.tap {
            tap.tap.push(&samples);
        }
        let master = self.master.drain();
        assert_eq!(self.master.drops(), 0, "the master tap keeps every frame");
        assert_eq!(
            master.len(),
            frames * usize::from(CHANNELS),
            "the master tap sees every rendered frame"
        );
        #[cfg(not(target_os = "android"))]
        {
            if let Some(tap) = &mut self.master_tap {
                tap.push(&master);
            }
            if let Some(tap) = &mut self.tap {
                tap.delta_peak = samples
                    .iter()
                    .zip(&master)
                    .map(|(output, master)| (output - master).abs())
                    .fold(tap.delta_peak, f32::max);
            }
        }
        master
    }

    pub(crate) async fn request_sync(&mut self, case: SyncCase) {
        self.request_sync_intent(case, SyncRequest::On).await;
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(crate) async fn request_sync_intent(&mut self, case: SyncCase, intent: SyncRequest) {
        #[cfg(not(target_os = "android"))]
        self.mark(&format!("sync {intent:?}"));
        for index in 0..self.decks.len() {
            hang_tick!(format!("request_sync_intent: deck {index}, {intent:?}"));
            let target = self.decks[index].id();
            let on = !matches!(intent, SyncRequest::Off);
            self.host
                .send(LinkedHostCommand::Sync { deck: target, on })
                .await
                .unwrap_or_else(|error| panic!("{}: sync deck {index}: {error}", case.id));
            if matches!(case.order, OperationOrder::SequentialSync) {
                let _ = self.render(case, self.block_frames).await;
            }
            hang_reset!();
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(crate) async fn ride_tempo(&mut self, case: SyncCase) {
        self.wait_playing(case, "tempo_ride_ready", CaptureWindow::AllPending)
            .await;
        let steps_per_leg = (case.updates_hz / 2).max(1);
        let mut start = case.start_bpm();
        let mut rendered = 0_u64;
        let mut update = 0_u64;
        for &target in case.ride.points() {
            for step in 1..=steps_per_leg {
                hang_tick!(format!(
                    "{}: tempo step {step}/{steps_per_leg} toward {target}",
                    case.id
                ));
                let fraction = f64::from(step) / f64::from(steps_per_leg);
                let bpm = start + (target - start) * fraction;
                self.set_tempo(case, bpm, false).await;
                update += 1;
                let deadline = update * u64::from(case.sample_rate) / u64::from(case.updates_hz);
                let frames = deadline.saturating_sub(rendered);
                rendered = deadline;
                if frames > 0 {
                    let frames = usize::try_from(frames).expect("tempo interval fits usize");
                    let _ = self.render(case, frames).await;
                }
                hang_reset!();
            }
            start = target;
        }
        self.settle(case, 4).await;
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(crate) async fn run_operations(&mut self, case: SyncCase) {
        self.operation_grid = Some(self.host.session_grid().await);
        for operation in case.order.operations() {
            hang_tick!(format!("run_operations: {operation:?}"));
            match operation {
                Operation::Play => {
                    self.play_all().await;
                    self.settle(case, 2).await;
                }
                Operation::Seek => self.seek_staggered(case).await,
                Operation::Sync => self.request_sync(case).await,
            }
            hang_reset!();
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(crate) async fn seek_staggered(&mut self, case: SyncCase) {
        let stagger_seconds = 3.0 / 8.0 * 60.0 / case.start_bpm();
        let mut requests = Vec::with_capacity(self.decks.len());
        for (index, deck) in self.decks.iter().enumerate() {
            hang_tick!(format!("{}: seeking deck {index}", case.id));
            let stagger: f64 = index.as_();
            let seconds = stagger.mul_add(stagger_seconds, self.cues[index]);
            #[cfg(not(target_os = "android"))]
            {
                if let Some(tap) = &mut self.tap {
                    tap.tap.mark(&format!("seek deck {index} to {seconds:.9}"));
                }
                if let Some(tap) = &mut self.master_tap {
                    tap.mark(&format!("seek deck {index} to {seconds:.9}"));
                }
            }
            let item = deck.current().expect("selected seek item").id;
            let before = deck
                .read_snapshot()
                .await
                .into_iter()
                .find(|(snapshot, _)| snapshot.track.item == item)
                .expect("seek track and its consumed slot")
                .1
                .mark;
            let (seeks, placements) =
                deck.observe(|observation| (observation.seeks.len(), observation.placements.len()));
            requests.push(SeekRequest {
                item,
                seeks,
                placements,
                before: before.map(|mark| mark.lane.segment),
            });
            let control = deck.control().clone();
            self.host
                .run(move || control.seek(seconds))
                .await
                .unwrap_or_else(|error| panic!("{}: seek deck {index}: {error}", case.id));
            hang_reset!();
        }
        self.wait_seeks(case, &requests).await;
    }

    pub(crate) async fn set_tempo(&mut self, case: SyncCase, bpm: f64, required: bool) {
        #[cfg(not(target_os = "android"))]
        self.mark(&format!("tempo {bpm:.9}"));
        let tempo = Tempo::new(bpm).expect("fixture tempo");
        match self.host.with(move |host| host.set_tempo(tempo)).await {
            Ok(()) => {}
            Err(error) if !required => self.record_tempo_failure(format!(
                "tempo request {bpm:.6} BPM could not reach Host: {error}"
            )),
            Err(error) => panic!("{}: set initial tempo: {error}", case.id),
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(crate) async fn settle(&mut self, case: SyncCase, blocks: usize) {
        for _ in 0..blocks {
            hang_tick!(format!(
                "{}: settling at frame {}",
                case.id, self.output_frames
            ));
            let _ = self.render(case, self.block_frames).await;
            hang_reset!();
        }
    }

    pub(crate) fn start_seconds(&self, deck: usize, start: Start) -> f64 {
        self.provider
            .start_seconds(start, &self.grids[deck % self.grids.len()])
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn start_staggered(&mut self, case: SyncCase) {
        let stagger_frames: usize = (f64::from(case.sample_rate) * 3.0 / 8.0 * 60.0
            / case.start_bpm())
        .round()
        .as_();
        for index in 0..self.decks.len() {
            hang_tick!(format!("start_staggered: deck {index}"));
            let control = self.decks[index].control().clone();
            self.host.run(move || control.play()).await;
            if index + 1 < self.decks.len() {
                let _ = self.render(case, stagger_frames).await;
            }
            hang_reset!();
        }
        self.settle(case, 2).await;
    }

    pub(super) async fn tick_all(&self, case: SyncCase) -> kithara::warp::BeatGridSnapshot {
        let controls: Vec<_> = self
            .decks
            .iter()
            .map(|deck| deck.control().clone())
            .collect();
        self.host
            .with(move |host| {
                for (index, control) in controls.iter().enumerate() {
                    control
                        .tick()
                        .unwrap_or_else(|error| panic!("{}: tick deck {index}: {error}", case.id));
                }
                host.snapshot()
            })
            .await
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn wait_loaded(&mut self, case: SyncCase, ids: &[TrackId]) {
        let deadline = Instant::now() + LOAD_TIMEOUT;
        let mut completed = 0;
        loop {
            hang_tick!(format!(
                "{}: awaiting loads {ids:?}, {completed} ready",
                case.id
            ));
            self.tick_all(case).await;
            let mut loaded = true;
            let mut ready = 0;
            for (index, (deck, id)) in self.decks.iter().zip(ids).enumerate() {
                match deck.track(*id).map(|track| track.status) {
                    Some(TrackStatus::Loaded | TrackStatus::Consumed) => ready += 1,
                    Some(TrackStatus::Failed(error)) => {
                        panic!("{}: deck {index} failed to load: {error}", case.id)
                    }
                    Some(_) | None => loaded = false,
                }
                loaded &= deck.current().is_some_and(|track| track.id == *id);
            }
            if loaded {
                hang_reset!();
                return;
            }
            if ready > completed {
                completed = ready;
                hang_reset!();
            }
            assert!(
                Instant::now() < deadline,
                "{}: deck load timed out",
                case.id
            );
            if ready == ids.len() {
                let _ = self.render(case, self.block_frames).await;
            } else {
                let _real_io = kithara::platform::flash::real_io();
                time::sleep(Duration::from_millis(1).min(__hang_detector.remaining())).await;
            }
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn wait_playing(&mut self, case: SyncCase, event: &str, window: CaptureWindow) {
        let deadline = Instant::now() + LOAD_TIMEOUT;
        let sample_rate = NonZeroU32::new(case.sample_rate).expect("capture sample rate");
        let declick = i64::try_from(linked_mixer().declick_frames(sample_rate).get())
            .expect("configured declick fits the session axis");
        #[cfg(not(target_os = "android"))]
        let mut first_live_at = None;
        #[cfg(not(target_os = "android"))]
        let mut sampled_live_after_second = false;
        loop {
            hang_tick!(format!(
                "{}: {event} waiting for actual Start and completed declick at {}",
                case.id, self.output_frames
            ));
            #[cfg(not(target_os = "android"))]
            let mut rejected_mark_pair = None;
            self.tick_all(case).await;
            let mut ready = Vec::with_capacity(self.decks.len());
            let mut next_boundary = None;
            for deck in &self.decks {
                let pair = deck.read_snapshot().await;
                ready.push((|| {
                    let item = deck.current()?.id;
                    let boundary = deck
                        .observe(|observation| {
                            observation
                                .play_requests
                                .iter()
                                .rev()
                                .find_map(|&(owner, at)| (owner == item).then_some(at))
                        })
                        .and_then(|at| match at {
                            When::At(at) => Some(i64::from(at) + declick),
                            When::Next | When::Deferred => None,
                        });
                    let (snapshot, slot) = pair
                        .iter()
                        .find(|(snapshot, _)| snapshot.track.item == item)?;
                    let cursor = i64::try_from(self.output_frames)
                        .expect("output cursor fits the session axis");
                    if !matches!(
                        snapshot.track.status,
                        kithara::play::TrackStatus::Playing { .. }
                    ) && let Some(boundary) = boundary.filter(|at| *at > cursor)
                    {
                        next_boundary =
                            Some(next_boundary.map_or(boundary, |prior: i64| prior.min(boundary)));
                    }
                    if snapshot.track.pending_lane
                        || !matches!(
                            snapshot.track.status,
                            kithara::play::TrackStatus::Playing { .. }
                        )
                    {
                        return None;
                    }
                    deck.observe(|observation| {
                        let mark = slot.mark?;
                        let info = slot.source?;
                        if slot.state != kithara::render::bridge::SlotState::Playing
                            || slot.gain != 1.0
                            || snapshot.track.mark != Some(mark)
                            || mark.lane.segment != info.segment
                        {
                            #[cfg(not(target_os = "android"))]
                            if snapshot.track.mark != Some(mark) {
                                rejected_mark_pair = Some((item, snapshot.track.mark, mark));
                            }
                            return None;
                        }
                        let &(_, seq) = observation
                            .starts
                            .iter()
                            .rev()
                            .find(|(owner, _)| *owner == item)?;
                        let slot_id = snapshot.track.slot?;
                        let at = native_start_at(observation, item, seq, slot_id)?;
                        let window_end = window.end_at(Some(mark.session))?;
                        let speeds = project_speeds(observation, item);
                        let stable_at = stable_capture_at(&speeds, at, declick, window_end)?;
                        if i64::from(mark.session) < stable_at {
                            next_boundary = Some(
                                next_boundary.map_or(stable_at, |prior: i64| prior.min(stable_at)),
                            );
                            return None;
                        }
                        let (custody_at, _) =
                            segment_custody(observation, item, slot_id, info.segment)?;
                        let owns_segment = custody_at <= i64::from(mark.session);
                        owns_segment.then(|| {
                            serde_json::to_string(&ReadyDeck {
                                item: u64::from(item),
                                start_seq: seq.get(),
                                start_applied: at,
                                declick_frames: declick,
                                stable_at,
                                consumed_at: i64::from(mark.session),
                                segment: info.segment.get(),
                                slot_gain: slot.gain,
                                timeline: &observation.timeline,
                            })
                            .expect("serialize ready deck evidence")
                        })
                    })
                })());
            }
            if let Some(ready) = ready.into_iter().collect::<Option<Vec<_>>>() {
                let mut json = String::from("[");
                for (index, item) in ready.iter().enumerate() {
                    if index > 0 {
                        json.push(',');
                    }
                    json.push_str(item);
                }
                json.push(']');
                #[cfg(not(target_os = "android"))]
                if let Some(tap) = &mut self.master_tap {
                    tap.evidence_raw_json(event, json);
                }
                #[cfg(target_os = "android")]
                eprintln!(
                    "SYNC_CAPTURE_READY case={} provider={:?} event={event} output_frame={} decks={json}",
                    case.id, self.provider, self.output_frames,
                );
                hang_reset!();
                return;
            }
            #[cfg(not(target_os = "android"))]
            if !sampled_live_after_second {
                let live = self.decks.iter().all(|deck| {
                    let Some(item) = deck.current().map(|entry| entry.id) else {
                        return false;
                    };
                    deck.observe(|observation| {
                        observation.consumed.iter().any(|(owner, slot)| {
                            *owner == item
                                && slot.state == kithara::render::bridge::SlotState::Playing
                                && slot.gain == 1.0
                                && slot.mark.is_some()
                                && slot.source.is_some()
                        })
                    })
                });
                if live {
                    let event = match first_live_at {
                        None => {
                            first_live_at = Some(self.output_frames);
                            Some("capture_readiness_first_live")
                        }
                        Some(first)
                            if self.output_frames.saturating_sub(first)
                                >= u64::from(case.sample_rate) =>
                        {
                            sampled_live_after_second = true;
                            Some("capture_readiness_live_after_one_second")
                        }
                        Some(_) => None,
                    };
                    if let Some(event) = event {
                        self.record_capture_readiness_failure(
                            event,
                            declick,
                            window,
                            rejected_mark_pair,
                        );
                    }
                }
            }
            let within_deadline = Instant::now() < deadline;
            #[cfg(not(target_os = "android"))]
            if !within_deadline {
                self.record_capture_readiness_failure(
                    "capture_readiness_failure",
                    declick,
                    window,
                    rejected_mark_pair,
                );
            }
            assert!(
                within_deadline,
                "{}: {event} has no real Applied Start/current Segment with a completed configured declick",
                case.id
            );
            let quantum = self.block_frames.min(128);
            let frames = next_boundary.map_or(quantum, |boundary| {
                let remaining = usize::try_from(boundary)
                    .expect("announced readiness frame is positive")
                    .saturating_sub(
                        usize::try_from(self.output_frames).expect("output cursor fits usize"),
                    );
                remaining.div_ceil(quantum) * quantum
            });
            let _ = self.render(case, frames).await;
            hang_reset!();
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn wait_seeks(&mut self, case: SyncCase, requests: &[SeekRequest]) {
        let deadline = Instant::now() + LOAD_TIMEOUT;
        let rate = NonZeroU32::new(case.sample_rate).expect("seek sample rate");
        let declick = i64::try_from(linked_mixer().declick_frames(rate).get())
            .expect("declick fits the session axis");
        let mut delivered = vec![None; self.decks.len()];
        loop {
            hang_tick!(format!(
                "{}: waiting for applied Seek at {}",
                case.id, self.output_frames
            ));
            self.tick_all(case).await;
            let mut ready = true;
            let mut needs_output = false;
            let mut preparing = Vec::new();
            let mut admissions = Vec::with_capacity(self.decks.len());
            for (index, (deck, request)) in self.decks.iter().zip(requests).enumerate() {
                let admission =
                    deck.observe(|observation| (observation.seeks.len(), observation.cues.len()));
                admissions.push(admission);
                let pair = deck
                    .read_snapshot()
                    .await
                    .into_iter()
                    .find(|(snapshot, _)| snapshot.track.item == request.item);
                let progress = pair
                    .filter(|_| deck.current().map(|entry| entry.id) == Some(request.item))
                    .map_or(SeekProgress::Render, |(snapshot, slot)| {
                        deck.observe(|observation| {
                            request.progress(&snapshot.track, &slot, observation, declick)
                        })
                    });
                match progress {
                    SeekProgress::Ready => {}
                    SeekProgress::Preparing => {
                        ready = false;
                        if delivered[index] == Some(admission) {
                            preparing.push((index, admission));
                        } else {
                            needs_output = true;
                        }
                    }
                    SeekProgress::Render => {
                        ready = false;
                        needs_output = true;
                    }
                }
            }
            if ready {
                #[cfg(not(target_os = "android"))]
                self.mark("seeks_applied");
                hang_reset!();
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{}: Seek did not complete",
                case.id
            );
            if needs_output {
                let _ = self.render(case, self.block_frames).await;
                for (delivered, admission) in delivered.iter_mut().zip(admissions) {
                    *delivered = Some(admission);
                }
            } else {
                let _real_io = kithara::platform::flash::real_io();
                kithara_test_utils::wait_until(
                    deadline.saturating_duration_since(Instant::now()),
                    "adopted paused seek preparation",
                    || {
                        if preparing.iter().any(|&(index, admission)| {
                            self.decks[index].observe(|observation| {
                                (observation.seeks.len(), observation.cues.len()) != admission
                            })
                        }) {
                            return true;
                        }
                        preparing.iter().all(|&(index, _)| {
                            let deck = &self.decks[index];
                            let pending = deck
                                .track_snapshot(requests[index].item)
                                .is_none_or(|snapshot| snapshot.track.pending_lane);
                            if pending {
                                kithara_test_utils::tracing::info!(
                                    target: "kithara_sync_probe",
                                    probe = "paused_seek_preparation_observed",
                                    item = u64::from(requests[index].item),
                                    seek = u64::try_from(requests[index].seeks)
                                        .expect("bounded seek observation history")
                                );
                                let _ticket = deck
                                    .post(kithara::queue::QueueCommand::Tick)
                                    .expect("refresh paused preparation without rendering PCM");
                            }
                            !pending
                        })
                    },
                )
                .await
                .expect("the adopted paused seek becomes ready");
            }
            hang_reset!();
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn warm_up_transport(&mut self, case: SyncCase) {
        let frames = u64::try_from(WARM_UP_BLOCKS * self.block_frames)
            .expect("fixture transport warm-up span");
        while self.output_frames < frames {
            hang_tick!(format!(
                "{}: warming frame {} to {frames}",
                case.id, self.output_frames
            ));
            let _ = self.render(case, self.block_frames).await;
            hang_reset!();
        }
        for deck in &self.decks {
            let item = deck.current().expect("selected item").id;
            let snapshot = deck
                .track_snapshot(item)
                .expect("Host publishes its loaded track");
            assert!(
                snapshot.track.attached,
                "{}: renderer attached the loaded track",
                case.id
            );
            deck.observe(|observation| {
                let load = observation
                    .loads
                    .iter()
                    .find_map(|&(owner, seq)| (owner == item).then_some(seq))
                    .expect("real Load sequence");
                assert!(
                    observation.dispatcher.contains(&(
                        load,
                        kithara_integration_tests::offline::linked::LinkVerdict::Applied
                    )),
                    "{}: dispatcher acknowledged that Load",
                    case.id
                );
                assert!(
                    observation
                        .settled
                        .iter()
                        .any(|(owner, receipt)| *owner == item
                            && matches!(receipt, Settled::Applied { .. })),
                    "{}: renderer acknowledged that track",
                    case.id
                );
            });
        }
    }
}

#[derive(serde::Serialize)]
struct ReadyDeck<'a> {
    item: u64,
    start_seq: u64,
    start_applied: i64,
    declick_frames: i64,
    stable_at: i64,
    consumed_at: i64,
    segment: u64,
    slot_gain: f32,
    timeline: &'a [serde_json::Value],
}

#[cfg(not(target_os = "android"))]
mod observation_evidence {
    use std::{collections::HashMap, fmt};

    use kithara::{render::bridge::SlotSnapshot, signal::SegmentId};
    use kithara_integration_tests::offline::linked::{LinkObservation, LinkedQueueHandle};
    use kithara_test_utils::bufpool::TestPools;
    use serde::{Serialize, Serializer};

    use super::{Duration, SessionFrame, TrackId, curve_evidence_key, verify_speed_references};

    #[derive(Serialize)]
    pub(super) struct CaptureMarkers {
        pub(super) beats: Vec<usize>,
        pub(super) downbeats: Vec<usize>,
    }

    struct DebugStr<'a>(&'a dyn fmt::Debug);

    impl Serialize for DebugStr<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_str(&format_args!("{:?}", self.0))
        }
    }

    struct PositionNs(Duration);

    impl Serialize for PositionNs {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_str(&format_args!("{}", self.0.as_nanos()))
        }
    }

    #[derive(Serialize)]
    struct CurveEntry<'a> {
        curve: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        definition: Option<DebugStr<'a>>,
    }

    #[derive(Serialize)]
    struct OwnerInputRow<'a> {
        index: usize,
        item: Option<u64>,
        at: Option<i64>,
        kind: DebugStr<'a>,
        trajectory: Option<DebugStr<'a>>,
    }

    #[derive(Serialize)]
    struct SpeedInputRow<'a> {
        item: u64,
        seq: u64,
        at: DebugStr<'a>,
        curve: CurveEntry<'a>,
        input: Option<usize>,
        host_input: Option<usize>,
        planned: DebugStr<'a>,
        landing: DebugStr<'a>,
        consumed: DebugStr<'a>,
    }

    #[derive(Serialize)]
    struct CueInputRow<'a> {
        item: u64,
        seq: u64,
        position_ns: PositionNs,
        host_input: Option<usize>,
        consumed: DebugStr<'a>,
        native_origin: Option<DebugStr<'a>>,
        adopted_segment: Option<u64>,
    }

    #[derive(Serialize)]
    struct CaptureFactRow<'a> {
        frame: i64,
        item: u64,
        slot: DebugStr<'a>,
    }

    struct CaptureFacts<'a> {
        marks: &'a [(SessionFrame, TrackId, SlotSnapshot)],
        observation: &'a LinkObservation,
    }

    impl Serialize for CaptureFacts<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;

            let mut seq = serializer.serialize_seq(None)?;
            for (frame, item, slot) in self.marks {
                if self
                    .observation
                    .tracks
                    .iter()
                    .any(|track| track.track.item == *item)
                {
                    seq.serialize_element(&CaptureFactRow {
                        frame: i64::from(*frame),
                        item: u64::from(*item),
                        slot: DebugStr(slot),
                    })?;
                }
            }
            seq.end()
        }
    }

    struct OwnerInputs<'a>(&'a LinkObservation);

    impl Serialize for OwnerInputs<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;

            let mut seq = serializer.serialize_seq(Some(self.0.owner_inputs.len()))?;
            for (index, input) in self.0.owner_inputs.iter().enumerate() {
                seq.serialize_element(&OwnerInputRow {
                    index,
                    item: input.item.map(u64::from),
                    at: input.at.map(i64::from),
                    kind: DebugStr(&input.kind),
                    trajectory: input.trajectory.as_ref().map(|host| DebugStr(host)),
                })?;
            }
            seq.end()
        }
    }

    struct CueInputs<'a>(&'a LinkObservation);

    impl Serialize for CueInputs<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;

            let mut seq = serializer.serialize_seq(Some(self.0.cue_curves.len()))?;
            for cue in &self.0.cue_curves {
                seq.serialize_element(&CueInputRow {
                    item: u64::from(cue.item),
                    seq: cue.seq.get(),
                    position_ns: PositionNs(cue.position),
                    host_input: cue.host_input,
                    consumed: DebugStr(&cue.consumed),
                    native_origin: cue.native.as_ref().map(|origin| DebugStr(origin)),
                    adopted_segment: cue.segment.map(SegmentId::get),
                })?;
            }
            seq.end()
        }
    }

    #[derive(Serialize)]
    struct DeckObservation<'a> {
        deck: u64,
        timeline: &'a [serde_json::Value],
        tracks: DebugStr<'a>,
        settled: DebugStr<'a>,
        sync_requests: DebugStr<'a>,
        owner_inputs: OwnerInputs<'a>,
        speed_inputs: Vec<SpeedInputRow<'a>>,
        cue_inputs: CueInputs<'a>,
        capture_facts: CaptureFacts<'a>,
    }

    pub(super) fn serialize(
        decks: &[LinkedQueueHandle<TestPools>],
        marks: &[(SessionFrame, TrackId, SlotSnapshot)],
    ) -> String {
        let mut curves: HashMap<Vec<u64>, usize> = HashMap::new();
        let mut json = String::from("[");
        for (index, deck) in decks.iter().enumerate() {
            if index > 0 {
                json.push(',');
            }
            let deck_json = deck.observe(|observation| {
                verify_speed_references(observation);
                let speed_inputs = observation
                    .speeds
                    .iter()
                    .map(|speed| {
                        let key = curve_evidence_key(&speed.curve);
                        let next = curves.len();
                        let curve = match curves.entry(key) {
                            std::collections::hash_map::Entry::Occupied(entry) => CurveEntry {
                                curve: *entry.get(),
                                definition: None,
                            },
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(next);
                                CurveEntry {
                                    curve: next,
                                    definition: Some(DebugStr(&speed.curve)),
                                }
                            }
                        };
                        SpeedInputRow {
                            item: u64::from(speed.item),
                            seq: speed.seq.get(),
                            at: DebugStr(&speed.at),
                            curve,
                            input: speed.input,
                            host_input: speed.host_input,
                            planned: DebugStr(&speed.planned),
                            landing: DebugStr(&speed.landing),
                            consumed: DebugStr(&speed.consumed),
                        }
                    })
                    .collect();
                let entry = DeckObservation {
                    deck: u64::from(deck.id()),
                    timeline: &observation.timeline,
                    tracks: DebugStr(&observation.tracks),
                    settled: DebugStr(&observation.settled),
                    sync_requests: DebugStr(&observation.sync_requests),
                    owner_inputs: OwnerInputs(observation),
                    speed_inputs,
                    cue_inputs: CueInputs(observation),
                    capture_facts: CaptureFacts { marks, observation },
                };
                serde_json::to_string(&entry).expect("serialize observation evidence")
            });
            json.push_str(&deck_json);
        }
        json.push(']');
        json
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::command::When;
    use kithara_test_utils::kithara;

    use super::{super::consumed, CLEANUP_BUDGET, SpeedProjection, stable_capture_at};

    const STALLED_JOIN_PROBE_BUDGET: super::Duration = super::Duration::from_millis(500);
    const STALLED_JOIN_ESCAPE_BUDGET: super::Duration =
        CLEANUP_BUDGET.saturating_sub(STALLED_JOIN_PROBE_BUDGET);

    #[kithara::test(
        native,
        tokio,
        multi_thread,
        serial,
        timeout(Long),
        flash(false),
        ignore(flash, "real-clock CPU work; runs in real-clock lane")
    )]
    async fn playback_worker_join_deadline_releases_a_stalled_native_join() {
        use std::{cell::RefCell, pin::pin};

        use ::kithara::platform::{
            flash,
            sync::mpsc,
            thread::{self, spawn_named},
            time::{Instant, WallInstant},
            tokio::sync::oneshot,
        };
        use futures::future::{Either, select};

        struct ExitGate {
            entered: Option<oneshot::Sender<()>>,
            release: mpsc::Receiver<()>,
        }

        impl Drop for ExitGate {
            fn drop(&mut self) {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
                let _ = self.release.recv();
            }
        }
        std::thread_local! {
            static EXIT_GATE: RefCell<Option<ExitGate>> = const { RefCell::new(None) };
        }

        let _real_io = flash::real_io();
        let ambient = flash::ambient_snapshot();
        let ((release, held), (stop, stopped), (escaped, escape_witness)) =
            flash::with_ambient(false, async {
                (
                    mpsc::channel::<()>(),
                    mpsc::channel::<()>(),
                    mpsc::channel::<()>(),
                )
            })
            .await;
        let (entered, tls_entered) = oneshot::channel();
        let held = spawn_named("sync-held-worker-tls-exit", move || {
            EXIT_GATE.with(|gate| {
                *gate.borrow_mut() = Some(ExitGate {
                    entered: Some(entered),
                    release: held,
                });
            });
        });
        tls_entered
            .await
            .expect("worker reaches its native TLS exit gate");
        assert!(
            held.is_finished(),
            "the closure exit precedes the stalled native TLS join"
        );
        let escape_release = release.clone();
        let escape = flash::with_ambient(false, async move {
            thread::spawn(move || {
                if matches!(
                    stopped.recv_timeout(Instant::now() + STALLED_JOIN_ESCAPE_BUDGET),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let _ = escaped.send(());
                    let _ = escape_release.send(());
                }
            })
        })
        .await;
        let (started, starting) = oneshot::channel();
        let (finished, completion) = oneshot::channel();
        let began = WallInstant::now();
        let closing = pin!(super::join_playback_worker(
            STALLED_JOIN_PROBE_BUDGET,
            move || {
                let _ = started.send(flash::ambient_snapshot());
                let result = held.join().map_err(|_| ());
                let _ = finished.send(());
                result
            }
        ));
        let (started_in_time, result) = match select(starting, closing).await {
            Either::Left((started, closing)) => (started.ok(), closing.await),
            Either::Right((result, _)) => (None, result),
        };
        let elapsed = began.elapsed();
        let exit_still_held = matches!(escape_witness.try_recv(), Err(mpsc::TryRecvError::Empty));
        let _ = release.send(());
        let _ = stop.send(());
        let completion_deadline = pin!(super::wait_until_wall(WallInstant::now() + CLEANUP_BUDGET));
        match select(completion, completion_deadline).await {
            Either::Left((completed, _)) => completed.expect("native join reports completion"),
            Either::Right(_) => panic!("released native join completes in wall time"),
        }
        super::join_playback_worker(CLEANUP_BUDGET, move || escape.join().map_err(|_| ()))
            .await
            .expect("the native escape thread is joined");
        assert_eq!(
            started_in_time,
            Some(ambient),
            "join starts before its deadline and keeps Flash accounting"
        );
        assert!(
            exit_still_held,
            "wall deadline must fire while the native TLS exit gate remains held"
        );
        assert!(result.is_err(), "nonzero native join budget expires");
        assert!(
            elapsed >= STALLED_JOIN_PROBE_BUDGET,
            "the deadline observes real elapsed time"
        );
    }

    const START: i64 = 100;
    const DECLICK: i64 = 48;

    fn speed(at: When<i64>, applied: Option<i64>, landing: Option<i64>) -> SpeedProjection {
        SpeedProjection {
            at,
            applied,
            landing,
        }
    }

    #[kithara::test(native)]
    #[case::no_speeds(&[], Some(1_000), Some(148))]
    #[case::pending_beyond_window(&[speed(When::At(1_001), None, None)], Some(1_000), Some(148))]
    #[case::pending_at_window_end(&[speed(When::At(1_000), None, None)], Some(1_000), None)]
    #[case::pending_inside_window(&[speed(When::At(600), None, None)], Some(1_000), None)]
    #[case::pending_unbounded(&[speed(When::At(1_001), None, None)], None, None)]
    #[case::pending_next(&[speed(When::Next, None, None)], Some(1_000), None)]
    #[case::pending_deferred(&[speed(When::Deferred, None, None)], Some(1_000), None)]
    #[case::applied_alignment(&[speed(When::At(200), Some(200), Some(248))], Some(1_000), Some(296))]
    #[case::applied_retime(&[speed(When::At(400), Some(400), None)], Some(1_000), Some(400))]
    #[case::applied_alignment_with_pending_beyond_window(
        &[speed(When::At(200), Some(200), Some(248)), speed(When::At(200_000), None, None)],
        Some(1_000),
        Some(296),
    )]
    #[case::applied_alignment_then_earlier_retime(
        &[speed(When::At(200), Some(200), Some(300)), speed(When::At(350), Some(350), None)],
        Some(1_000),
        Some(400),
    )]
    fn stable_capture_at_respects_take_window_and_speed_settlement(
        #[case] speeds: &[SpeedProjection],
        #[case] window_end: Option<i64>,
        #[case] expected: Option<i64>,
    ) {
        assert_eq!(
            stable_capture_at(speeds, START, DECLICK, window_end),
            expected
        );
    }

    #[kithara::test(native, tokio, multi_thread, serial, timeout(Heavy))]
    async fn new_with_track_retains_mixer_capture_source_geometry_and_cleanup() {
        let prepared = super::prepared_sources(super::Provider::Synthetic).await;
        let frames = 10 * super::BLOCK_FRAMES;
        let closing = {
            let mut harness = super::ProductHarness::new_with_track(
                super::ONE_DECK,
                &prepared,
                super::Start::Seconds(0.42),
                super::Audible::Deck(0),
                super::TrackSettings::default(),
                Vec::new(),
            )
            .await;
            #[cfg(not(target_os = "android"))]
            {
                let records_audio = std::env::var_os("KITHARA_AUDIO_ARTIFACT_DIR").is_some();
                assert_eq!(harness.tap.is_some(), records_audio);
                assert_eq!(harness.master_tap.is_some(), records_audio);
            }
            harness.seek_staggered(super::ONE_DECK).await;
            let pcm = harness
                .capture_frames(super::ONE_DECK, frames, super::BLOCK_FRAMES)
                .await;
            assert_eq!(pcm.len(), frames * usize::from(super::CHANNELS));
            assert!(pcm.iter().any(|sample| *sample != 0.0));

            let item = harness.decks[0].current().expect("selected deck item").id;
            let (_, slot) = harness.decks[0]
                .read_snapshot()
                .await
                .into_iter()
                .find(|(snapshot, _)| snapshot.track.item == item)
                .expect("active track snapshot");
            let consumed_segment = slot.source.expect("consumed source info").segment.get();
            assert!(
                consumed_segment > 0,
                "seek advances consumed segment past initial segment"
            );
            let (mixer, has_capture, capture_marks_len) = harness.decks[0].observe(|observation| {
                (
                    observation.mixer.clone(),
                    observation.capture.is_some(),
                    observation
                        .capture
                        .as_ref()
                        .map_or(0, |capture| capture.consumed.len()),
                )
            });
            let mixer = mixer.expect("new_with_track enables LinkObservation::mixer");
            assert_eq!(mixer.sample_rate, super::ONE_DECK.sample_rate);
            assert_eq!(mixer.metrics.underruns(), 0);
            assert_eq!(mixer.metrics.decode_errors(), 0);
            assert_eq!(mixer.metrics.event_overflows(), 0);
            assert_eq!(mixer.metrics.evicted_playing(), 0);
            assert!(has_capture, "new_with_track preserves LinkCapture");
            assert!(
                capture_marks_len > 0,
                "LinkCapture records consumed marks alongside mixer snapshots"
            );

            let geometry = harness
                .captured_source_geometry(super::ONE_DECK, frames)
                .expect("capture-relative source geometry");
            assert_eq!(geometry.len(), 1);
            let mut cursor = 0_i64;
            let total = i64::try_from(frames).expect("capture frames fit i64");
            for (&relative_start, interval) in &geometry[0] {
                assert_eq!(relative_start, cursor);
                assert_eq!(
                    interval.source.sample_rate().get(),
                    super::ONE_DECK.sample_rate
                );
                assert_eq!(interval.identity.spec.channels(), super::CHANNELS);
                assert_eq!(interval.segment, consumed_segment);
                cursor += i64::try_from(interval.source.output_frames())
                    .expect("interval frames fit i64");
            }
            assert_eq!(cursor, total);

            let end = i64::try_from(harness.output_frames).expect("output frames fit i64");
            let start = end - total;
            let direct = consumed::Capture::for_track(u64::from(item), super::ONE_DECK.sample_rate)
                .expect("direct source capture")
                .trajectory(start..end)
                .expect("direct source trajectory");
            let translated: std::collections::BTreeMap<i64, consumed::Interval> = direct
                .into_iter()
                .map(|(frame, interval)| (frame - start, interval))
                .collect();
            assert_eq!(geometry[0], translated);

            super::ProductHarness::close(harness)
        };
        closing.await;
    }
}
