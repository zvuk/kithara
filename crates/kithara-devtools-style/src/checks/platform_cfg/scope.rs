/// Converted crates from slices 1–6; slice 8b converted individual files only.
pub(super) fn in_scope(rel: &str) -> bool {
    const CRATES: &[&str] = &[
        "kithara-storage",
        "kithara-assets",
        "kithara-worker",
        "kithara-platform",
        "kithara-audio",
        "kithara-net",
        "kithara-download",
        "kithara-encode",
        "kithara-dsp",
        "kithara-stretch",
        "kithara-resampler",
        "kithara-hls",
        "kithara-file",
        "kithara-app",
        "kithara-ui",
        "kithara-ui-lottie",
        "kithara-ui-draw",
        "kithara-ui-gallery",
        "kithara-ui-input",
        "kithara-ui-capture",
        "kithara-ui-shaping",
        "kithara-app-library",
        "kithara-app-zvuk",
        "kithara-app-document",
        "kithara-ffi",
        "kithara-android",
        "kithara-apple",
        "kithara-broadcast",
        "kithara-command",
        "kithara-host",
        "kithara-decode",
        "kithara-render",
        "kithara-queue",
        "kithara-signal",
        "kithara-effects",
        "kithara-play",
        "kithara-link",
    ];
    const FILES: &[&str] = &[
        "crates/kithara-devtools-context/src/cargo/git/home.rs",
        "crates/kithara-devtools-perf/src/bench/tests.rs",
        "crates/kithara-devtools-similarity/src/config.rs",
        "crates/kithara-devtools/tests/viz_portable.rs",
    ];
    FILES.contains(&rel)
        || rel
            .strip_prefix("crates/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(name, path)| {
                CRATES.contains(&name) && (path.starts_with("src/") || path.starts_with("tests/"))
            })
}
