mod apply_class;

#[cfg_attr(target_arch = "wasm32", path = "web.rs")]
#[cfg_attr(not(target_arch = "wasm32"), path = "native.rs")]
mod platform;

pub use apply_class::ApplyClass;
#[cfg(not(target_arch = "wasm32"))]
pub use platform::PreferenceWriter;
pub(crate) use platform::Preferences;
