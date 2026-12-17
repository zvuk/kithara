//! The settings window's owner: the core sections the window lists ahead of
//! the plugins, and the keyed preference endpoints every row binds to.

mod consts;
pub(in crate::gui) mod node;
mod outcome;
pub(in crate::gui) mod sections;
mod state;

#[cfg_attr(target_arch = "wasm32", path = "web.rs")]
#[cfg_attr(not(target_arch = "wasm32"), path = "native.rs")]
mod platform;

pub(crate) use consts::SECTIONS;
pub(crate) use node::SettingsNode;
pub(crate) use outcome::Outcome;
pub(crate) use platform::Writer;
pub(crate) use state::Settings;
