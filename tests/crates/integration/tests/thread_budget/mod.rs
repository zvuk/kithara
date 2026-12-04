#![cfg(not(target_arch = "wasm32"))]

mod consts;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native;
mod scenarios;
