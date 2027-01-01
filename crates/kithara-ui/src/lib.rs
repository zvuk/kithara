#![cfg_attr(not(feature = "masonry"), forbid(unsafe_code))]

//! Serializable modular UI model for kithara.

pub mod app;
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod atoms;
#[cfg(any(feature = "render", feature = "vello"))]
pub mod backends;
pub mod builtin;
pub mod capture;
pub mod compile;
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod engine;
pub mod error;
pub mod expand;
pub mod ids;
#[cfg(any(test, feature = "mock"))]
pub mod mock;
pub(crate) mod mount;
#[cfg(any(feature = "iced", feature = "masonry"))]
pub mod region;
pub mod registry;
#[cfg(feature = "render")]
pub mod render;
pub mod size;
pub mod source;
pub mod view;

pub use consts::MODAL_MARGIN;
pub use doc::{envelope, layout, module, package, param, skin, text};
pub use kithara_ui_draw::geom;
pub use kithara_ui_input as interact;
pub use kithara_ui_menu as menu;
#[cfg(feature = "render")]
pub use {kithara_ui_draw as draw, kithara_ui_lottie as lottie, kithara_ui_shaping as shaping};

mod consts;
mod doc;
#[cfg(any(feature = "iced", feature = "masonry"))]
mod hosts;
#[cfg(feature = "iced")]
mod iced;
#[cfg(feature = "masonry")]
mod masonry;
mod resolve;
mod room;
mod shader;
#[cfg(feature = "render")]
mod solve;
mod validate;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
