//! Document shader snapshots and toolkit-specific GPU adapters.

pub(crate) mod frame;
pub(crate) mod pipeline;
#[cfg(test)]
mod tests;

pub(crate) use frame::{ShaderFrame, logical_extent};
#[cfg(feature = "iced")]
pub(crate) use pipeline::COMPOSITE_WGSL;
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) use pipeline::UniformSlot;
pub(crate) use pipeline::{
    UniformSlotLabels, WgslPipelineConfig, fragment_uniform_layout, uniform_buffer_slot,
    wgsl_render_pipeline,
};
