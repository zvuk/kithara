//! The settings window's owner: the core sections the window lists ahead of
//! the plugins, and the keyed preference endpoints every row binds to.

mod consts;
pub(in crate::gui) mod node;
pub(in crate::gui) mod sections;
mod state;

#[cfg_attr(target_arch = "wasm32", path = "web.rs")]
#[cfg_attr(not(target_arch = "wasm32"), path = "native.rs")]
mod platform;

pub(crate) use consts::{SECTION, SECTIONS};
pub(crate) use node::SettingsNode;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use platform::Writer;
pub(in crate::gui) use sections::opening;
pub(crate) use state::Settings;
