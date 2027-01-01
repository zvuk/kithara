#![forbid(unsafe_code)]
#![cfg_attr(all(), allow(clippy::missing_errors_doc))]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

mod error;
mod failure;
mod guard;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
use serde as _;

pub mod api;
pub mod offline;
pub mod player;
pub mod policy;
pub mod resource;
pub mod session;
pub mod signal_path;

#[cfg(target_arch = "wasm32")]
pub mod wasm;

#[cfg(any(test, feature = "mock"))]
pub mod mock;

pub use api::{
    BpmInfo, DjEvent, EngineEvent, InterruptionKind, ItemRole, ItemStatus, MediaTime,
    PlaybackDirection, PlayerEvent, PlayerStatus, PortDescription, PortType, RouteChangeReason,
    RouteDescription, SessionBeat, SessionDuckingMode, SessionEvent, SessionTransportSnapshot,
    SlotId, StretchBackendKind, SyncUnavailable, Tempo, TempoError, TimeControlStatus, TimeRange,
    TrackBinding, TrackRef, TransportRevision, WaitingReason,
};
pub use error::PlayError;
pub use failure::{SourceFailure, SourceFailureKind, find_net_cause};
pub use kithara_assets::{
    AssetLayout, DefaultLayout, OfflinePinKey, OfflinePinRecord, OfflinePinState,
};
pub use kithara_audio::SeekOutcome;
pub use kithara_effects::{
    FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, GainDb, MasterFx,
    eq::EqBandConfig,
    filter::{Cutoff, FilterKnob, FilterSettings, Q},
};
pub use kithara_hls::RegisteredKeyAuth;
pub use kithara_net::Headers;
pub use kithara_render::{
    CrossfadeCurve, CrossfadeEnvelope, CrossfadeLength, CrossfadeSettings, CrossfadeSettingsPatch,
    CrossfadeSettingsPatchError, DispatcherProtocol, EngineLoad, EngineLoadSnapshot,
    InvalidCrossfade, LaneId, LoadRefusal, PlayWorker, PlayWorkerConfig, PlayWorkerConfigPatch,
    PlayerNode, ServiceClass, TrackConfig,
    bridge::{
        CrossfaderGain, CurveShape, CurveShapeError, DeckEqChange, DeckEvent, DeckFxChange,
        DeckMixSettings, DeckMixSettingsChange, DeckParameter, DeckPart, DeckProgram, DeckProtocol,
        DeckRefusal, DeckSnapshot, EqSnapshot, FadeDir, FilterSnapshot, FxRackSnapshot,
        FxSlotAddress, FxSlotChange, FxSlotEdit, FxSlotParamSnapshot, FxSlotRefusal,
        FxSlotSnapshot, FxTarget, LayoutRevision, MixTapWriter, OutputMeterReport,
        ParameterCurveError, ParameterKnot, ParameterSnapshot, PlaybackFault, ProgramVerdict,
        Returned, RouteKnob, RtMetricsSnapshot, Slot, SlotGainProgram, SlotOutputSnapshot,
        SlotSnapshot, SourceGeneration, TrackClock, Trim,
        protocol::{MATERIAL_CUT, MATERIAL_CUT_SECONDS},
    },
    dispatch,
    rt::{
        BufferGeometryError, DeckMixerConfig, DeckMixerConfigPatch, DeckMixerConfigPatchError,
        DeckSource, PreparedSource, SlotCount, SourceLayout, SourceSwap, StreamShape,
    },
};
pub use kithara_source::ResolveError;
pub use kithara_sync::{MIN_SPEED, TempoTrajectory};
pub use kithara_warp::{
    BeatGrid, BeatGridId, BeatGridSnapshot, Pitch, PitchStep, Semitones, StretchKind, WarpControls,
    WarpControlsChange,
};
pub use offline::{
    OfflineDownloadManager, OfflineDownloadStatus, OfflinePinEntry, OfflinePinRequest,
};
pub use player::{
    Bound, DeckControl, DeckPass, HostedDeck, Outbox, Player, PlayerConfig, PlayerFactory,
    PlayerImpl, Position, SeekBatch, Settled, SourceActivation, SourceBinding, SourceCompletion,
    SourceLifetime, SourceRequest, SyncObservation, SyncStatus, TempoBounds, TempoProposal, Track,
    TrackCommand, TrackFactory, TrackReceipt, TrackSettings, TrackSettingsChange,
    TrackSettingsPatch, TrackSettingsPatchError, TrackSnapshot, TrackStatus,
};
pub use resource::{
    ArtifactDocument, ArtifactFetch, ArtifactLoadError, ArtifactRequest, ArtifactState,
    BeatGridSource, Cover, MAX_ARTIFACT_BYTES, OpenedTrack, PlaybackResamplerBackend, Resource,
    ResourceConfig, ResourceLane, ResourceLoad, ResourceMetadata, ResourceOpenError, ResourcePrep,
    ResourcePrepPatch, ResourceSrc, SourceProtocol, SourceType,
};
pub use session::{OutputSnapshot, PlayerId, SessionError, SessionOutputView, SessionSampleRate};
pub use signal_path::{
    AlterationReason, AppliedDither, ConversionPreservation, DeviceStage, OutputMode, PathEvidence,
    PathInputs, PathStage, PcmRepresentation, ResamplerStage, SignalPathSnapshot, SignalPathStage,
    SignalPathVerdict, StageEvidence, TransportOrigin, verdict,
};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
