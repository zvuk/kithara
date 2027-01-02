//! What only the immediate host reads of the parts both hosts share.

pub(crate) mod context;

pub(crate) mod controls;
pub mod fonts;
pub(crate) mod hover;
pub(crate) mod icons;
pub(crate) mod immediate;
pub(crate) mod layer;
pub(crate) mod paint;
pub(crate) mod picker;
pub(crate) mod placed;
#[cfg(any(feature = "capture", all(test, feature = "masonry")))]
pub(crate) mod screenshot;
pub(crate) mod shader;
pub(crate) mod skin;
pub(crate) mod table;
#[cfg(test)]
mod testing;
pub(crate) mod text_input;
pub mod tree;
pub(crate) mod vis;
pub(crate) mod window;

pub(crate) use immediate::cache::forward_anchor_widget;

pub(crate) mod engine;
