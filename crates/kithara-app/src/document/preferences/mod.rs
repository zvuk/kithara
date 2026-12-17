mod apply_class;
mod consts;
mod keys;
mod source;

#[cfg_attr(target_arch = "wasm32", path = "web.rs")]
#[cfg_attr(not(target_arch = "wasm32"), path = "native.rs")]
mod platform;

pub use apply_class::ApplyClass;
pub(crate) use consts::KEYS;
pub(crate) use keys::{Key, Leaf, Shape, admitted};
#[cfg(not(target_arch = "wasm32"))]
pub use platform::PreferenceWriter;
pub(crate) use platform::{Preferences, admits};
pub use source::SettingsSource;
pub(crate) use source::{Edit, edit_path, read_path};
