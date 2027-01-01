//! What only the retained host reads of the parts both hosts share.

pub(crate) mod context;

pub(crate) mod engine;
pub(crate) mod event;
pub mod external;
pub(crate) mod grip;
mod host;
pub(crate) mod hosted;
pub(crate) mod paint;
pub(crate) mod poses;
pub(crate) mod rack;
pub(crate) mod refresh;
pub mod retained;
mod root;
mod scroll;
pub mod shader;
pub mod vis;
pub(crate) mod widgets;

pub(crate) mod custom;
