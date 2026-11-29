#![forbid(unsafe_code)]

#[cfg(not(target_arch = "wasm32"))]
mod sync_oracle;

#[doc = include_str!("../README.md")]
mod readme_example;
