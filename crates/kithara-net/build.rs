//! Names the backends the enabled features select for the target, so the
//! sources gate on `apple_backend`, `reqwest_backend`, `wreq_backend`, and
//! `native_backend` instead of repeating the feature and target predicates.
//! `native_backend` marks a backend that owns its connections and content
//! coding: Apple, or the reqwest family off wasm32 where the browser does not.

use std::env;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!(
        "cargo::rustc-check-cfg=cfg(apple_backend, reqwest_backend, wreq_backend, native_backend)"
    );
    let apple = env::var_os("CARGO_FEATURE_CLIENT_APPLE").is_some()
        && matches!(
            env::var("CARGO_CFG_TARGET_OS").as_deref(),
            Ok("macos" | "ios")
        );
    let host = env::var_os("CARGO_FEATURE_CLIENT_HOST").is_some();
    let wasm = env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32");
    let reqwest = !apple && !host;
    let wreq = reqwest && !wasm && env::var_os("CARGO_FEATURE_CLIENT_WREQ").is_some();
    if apple {
        println!("cargo::rustc-cfg=apple_backend");
    }
    if reqwest {
        println!("cargo::rustc-cfg=reqwest_backend");
    }
    if wreq {
        println!("cargo::rustc-cfg=wreq_backend");
    }
    if apple || (reqwest && !wasm) {
        println!("cargo::rustc-cfg=native_backend");
    }
}
