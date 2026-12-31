use std::{
    env,
    path::Path,
    process::{Command, Output},
};

use kithara::platform::time::WallInstant;

pub(super) fn run(exe: &Path, test: &str, key: &str, mode: &str, started: WallInstant) -> Output {
    let mut child = Command::new(exe);
    child
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(key, mode);
    if cfg!(rtsan) {
        let mut options = env::var_os("RTSAN_OPTIONS").unwrap_or_default();
        if !options.is_empty() {
            options.push(":");
        }
        options.push("symbolize=0");
        child.env("RTSAN_OPTIONS", options);
    }
    let now = WallInstant::now();
    eprintln!("{test} mode={mode} start={:?}", now.duration_since(started));
    let output = child.output();
    eprintln!("{test} mode={mode} elapsed={:?}", now.elapsed());
    output.expect("run negative control")
}
