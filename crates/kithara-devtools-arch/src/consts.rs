#[cfg(test)]
pub(crate) const GATE: &str = "#[cfg(all(not(target_arch = \"wasm32\"), feature = \"flash\"))]";

#[cfg(test)]
pub(crate) const BASE_CRATES: &[&str] = &["kithara-platform", "kithara-abr", "kithara-drm"];

#[cfg(test)]
pub(crate) const HIGH_CRATES: &[&str] = &[
    "kithara-hls",
    "kithara-file",
    "kithara-audio",
    "kithara-decode",
];

#[cfg(test)]
pub(crate) const MID_CRATES: &[&str] = &[
    "kithara-storage",
    "kithara-bufpool",
    "kithara-assets",
    "kithara-net",
    "kithara-stream",
    "kithara-decode",
    "kithara-file",
    "kithara-hls",
    "kithara-audio",
    "kithara-events",
];

#[cfg(test)]
pub(crate) const FACADE_CRATE: &str = "kithara";
