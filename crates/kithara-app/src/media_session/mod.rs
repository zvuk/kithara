mod bridge;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod mpris;
mod platform;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
#[cfg(any(target_os = "windows", test))]
pub(crate) mod windows;

pub(crate) use bridge::UiWake;
pub(crate) use platform::spawn;
