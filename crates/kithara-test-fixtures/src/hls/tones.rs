use std::sync::OnceLock;

use super::HlsBundle;
use crate::assets::tones_hls_plain;

/// Build-cached plain tones HLS fixture (five synthetic signal variants).
///
/// # Panics
///
/// Panics when the generated bundle manifest violates the fixture contract.
#[must_use]
pub fn tones_plain() -> &'static HlsBundle {
    static BUNDLE: OnceLock<HlsBundle> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        HlsBundle::try_from(&tones_hls_plain()).expect("invariant: generated tones HLS bundle")
    })
}
