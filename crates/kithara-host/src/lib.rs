#![forbid(unsafe_code)]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

//! Multi-player session ownership and output-graph runtime.

pub mod api;
pub mod bridge;
mod error;
mod host;
mod instrument;
mod output_device;
pub mod owner;
mod rt;
pub mod sampler;
mod session;
mod settings;

#[cfg(target_arch = "wasm32")]
pub mod wasm;

pub use api::{CrossfaderBus, Tap, crossfader_gain};
pub use consts::DEFAULT_MAX_SAMPLE_RATE;
pub use error::PlayError;
pub use host::{Host, HostConfig, HostCore, HostOwned, HostPoster, SourceHandle};
pub use instrument::{InstrumentCommand, InstrumentControl, InstrumentDeck, PrepareInstrument};
pub use kithara_play::{
    FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxRackSnapshot, FxSlotAddress,
    FxSlotChange, FxSlotEdit, FxSlotParamSnapshot, FxSlotRefusal, FxSlotSnapshot, InterruptionKind,
    MasterFx, SessionSampleRate,
};
pub use output_device::{
    OutputDeviceId, OutputDeviceInfo, OutputDeviceSelection, OutputDeviceSnapshot, RealtimeOutput,
    output_devices,
};
pub use rt::{
    FxRack, MetronomeConfig, MetronomeConfigChange, MetronomeConfigControl, production_fx_rack,
    production_master_fx,
};
pub use sampler::{
    HostedSampler, SamplerBatch, SamplerDeck, SamplerDeckControl, SamplerDeckSource, SamplerError,
    SamplerFailures, SamplerOutputs, SamplerRegistration, SamplerSnapshot, SamplerState,
    SamplerTarget,
};
pub use session::{
    TransportEvent,
    cycle::{
        BeatCycle, Binding, CycleBlock, CycleEdit, CycleEvent, CycleFault, CycleId, CycleLimits,
        CycleReject, CycleRequest, CycleRevision, CycleSnapshot, CycleState, CycleSummary,
        DestinationId, EventBatch, EventSink, EventSource, MusicalEvent, NoteId, OccurrenceId,
        Pairing, PreparedEvent, ReleaseScope, ResolvedLaunch, ScheduledEvent, SequencedSource,
        TimedEvent, open_cycle_block, resolve_launch,
    },
};
pub use settings::{HostSettings, HostSettingsChange, HostSettingsControl, HostSettingsExec};
mod consts;
#[cfg(all(feature = "offline", feature = "mock", not(target_arch = "wasm32")))]
pub mod mock;

pub use owner::{
    DeckControl, DeckId, HostCommand, HostOwner, HostRegistration, HostSettled, PassClock,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
