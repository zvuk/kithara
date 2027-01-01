#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]
#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

#[cfg(not(target_arch = "wasm32"))]
mod audio_artifact;
#[cfg(not(target_arch = "wasm32"))]
mod audio_cache;
mod browser_runner_smoke;
mod cochlea_continuity_oracle;
#[cfg(not(target_arch = "wasm32"))]
mod fixture_server;
mod flash_mode;
#[cfg(all(not(target_arch = "wasm32"), feature = "no-block"))]
mod no_block;
mod offline_harness_smoke;
#[cfg(all(not(target_arch = "wasm32"), feature = "no-block"))]
mod scoped_fixture;

#[cfg(all(rtsan, not(target_arch = "wasm32")))]
mod negative_control {
    use std::{
        env,
        path::Path,
        process::{Command, Output},
    };

    use kithara::platform::time::WallInstant;

    pub(super) fn run(
        exe: &Path,
        test: &str,
        key: &str,
        mode: &str,
        started: WallInstant,
    ) -> Output {
        let mut options = env::var_os("RTSAN_OPTIONS").unwrap_or_default();
        if !options.is_empty() {
            options.push(":");
        }
        options.push("symbolize=0");
        let mut child = Command::new(exe);
        child
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(key, mode)
            .env("RTSAN_OPTIONS", options);
        let now = WallInstant::now();
        eprintln!("{test} mode={mode} start={:?}", now.duration_since(started));
        let output = child.output();
        eprintln!("{test} mode={mode} elapsed={:?}", now.elapsed());
        output.expect("run negative control")
    }
}
