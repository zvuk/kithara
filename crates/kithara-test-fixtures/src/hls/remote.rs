use std::sync::OnceLock;

use super::{HlsBundle, HlsBundleError};
use crate::{
    asset::Asset,
    assets::{remote_hls_bundle_zvuk_112355726_1_drm, remote_hls_plain_zvuk_112355726_1},
};

fn load(
    cell: &'static OnceLock<Result<HlsBundle, HlsBundleError>>,
    asset: fn() -> Asset,
) -> Result<&'static HlsBundle, &'static HlsBundleError> {
    cell.get_or_init(|| HlsBundle::try_from(&asset())).as_ref()
}

/// Hydrated Zvuk real-track AES-128 HLS ladder fixture (`112355726_1`).
///
/// # Errors
///
/// Returns [`HlsBundleError`] if the optional remote fixture could not be
/// hydrated or its cached manifest violates the bundle contract.
pub fn zvuk_112355726_drm() -> Result<&'static HlsBundle, &'static HlsBundleError> {
    static BUNDLE: OnceLock<Result<HlsBundle, HlsBundleError>> = OnceLock::new();
    load(&BUNDLE, remote_hls_bundle_zvuk_112355726_1_drm)
}

/// Decrypted Zvuk real-track plain HLS ladder fixture (`112355726_1`)
/// derived from the hydrated DRM snapshot.
///
/// # Errors
///
/// Returns [`HlsBundleError`] if the optional remote fixture could not be
/// hydrated or its cached manifest violates the bundle contract.
pub fn zvuk_112355726_plain() -> Result<&'static HlsBundle, &'static HlsBundleError> {
    static BUNDLE: OnceLock<Result<HlsBundle, HlsBundleError>> = OnceLock::new();
    load(&BUNDLE, remote_hls_plain_zvuk_112355726_1)
}
