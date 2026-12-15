/// When a preference takes effect in the running app.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ApplyClass {
    Now,
    NextStart,
}

#[cfg_attr(target_arch = "wasm32", path = "preferences/web.rs")]
#[cfg_attr(not(target_arch = "wasm32"), path = "preferences/native.rs")]
mod platform;

#[cfg(not(target_arch = "wasm32"))]
pub use platform::PreferenceWriter;
pub(crate) use platform::Preferences;
