mod command;
mod config;
mod context;
mod inputs;
mod processor;
mod render;
mod slots;
mod tail;
#[cfg(test)]
pub(crate) mod test_effects;
pub mod track;

pub(crate) use command::RenderClock;
pub use config::{DeckMixerConfig, DeckMixerConfigPatch, DeckMixerConfigPatchError, SlotCount};
pub use context::{
    install_render_context, invalidate_render_context, publish_render_context, read_render_context,
};
pub use inputs::MixerInputs;
#[cfg(any(test, feature = "mock"))]
pub(crate) use processor::mock as processor_fixture;
pub use processor::{
    BufferGeometryError, DeckMixer, DeckSource, PreparedSource, SourceLayout, SourceSwap,
    StreamShape,
};
pub(crate) use processor::{OfflineProcessor, PreparedDeck};
pub(crate) use render::RenderPass;
pub use render::{
    FxSlotStore, converge_fx_slots, install_fx_slots, put_fx_slots, read_fx_slots, take_fx_slots,
};
pub(crate) use slots::TrackSlots;
