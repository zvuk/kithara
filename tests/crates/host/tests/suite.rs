#![forbid(unsafe_code)]
#![recursion_limit = "256"]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

#[cfg(not(target_arch = "wasm32"))]
mod deck_fx;
#[cfg(not(target_arch = "wasm32"))]
mod deck_membership;
#[cfg(not(target_arch = "wasm32"))]
mod effect_geometry;
#[cfg(not(target_arch = "wasm32"))]
mod fx_programs;
#[cfg(not(target_arch = "wasm32"))]
mod linked_ask;
#[cfg(not(target_arch = "wasm32"))]
mod material_cut;
#[cfg(not(target_arch = "wasm32"))]
mod mix_tap;
mod mixing;
#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
mod offline_recording;
#[cfg(not(target_arch = "wasm32"))]
mod sampler_deck;
#[cfg(not(target_arch = "wasm32"))]
mod sampler_host;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod sampler_host_artifact;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod sampler_host_bank;
#[cfg(not(target_arch = "wasm32"))]
mod sampler_host_routes;
#[cfg(not(target_arch = "wasm32"))]
mod send_fx;
#[cfg(not(target_arch = "wasm32"))]
mod session_publication;
#[cfg(not(target_arch = "wasm32"))]
mod underrun;
