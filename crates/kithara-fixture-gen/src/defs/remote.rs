#![cfg(feature = "remote")]

use bytes::Bytes;
use kithara_drm::UniqueBinaryCipher;
use kithara_platform::time::Duration;
use kithara_test_macros as kithara;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use thiserror::Error;
use url::Url;

use crate::{
    context::BuildContext,
    hls_hydrate::{HydrateMode, KeyPolicy, Options, flatten, hydrate},
};

mod consts {
    use super::Duration;

    pub(super) const AUTH_ENV: &str = "KITHARA_DRM_PROD_AUTH_TOKEN";
    pub(super) const CIPHER_ENV: &str = "KITHARA_DRM_PROD_KEY";
    pub(super) const MASTER: &str =
        "https://cdn-hls-slicer.zvuk.com/drm/track/172833120_3/master.m3u8";
    pub(super) const REAL_TRACK_MASTER: &str =
        "https://cdn-hls-slicer.zvuk.com/drm2/track/112355726_1/master.m3u8";
    pub(super) const REAL_TRACK_TIMEOUT: Duration = Duration::from_secs(300);
    pub(super) const SEED: &str = "aaaaaaaa";
    pub(super) const SP_ZV_ENV: &str = "KITHARA_DRM_PROD_SP_ZV_TOKEN";
    pub(super) const STALL: Duration = Duration::from_secs(20);
    pub(super) const TIMEOUT: Duration = Duration::from_secs(20);
    pub(super) const TRACK_TIMEOUT: Duration = Duration::from_secs(300);
}

#[derive(Debug, Error)]
enum RemoteError {
    #[error("repository variable {0} is missing")]
    Missing(&'static str),
    #[error("repository variable {0} is not a valid HTTP header value")]
    Header(&'static str),
    #[error("invalid remote fixture URL")]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Hydrate(#[from] crate::hls_hydrate::HydrateError),
}

fn required_with<F: FnMut(&str) -> Option<String>>(
    name: &'static str,
    mut env_var: F,
) -> Result<String, RemoteError> {
    env_var(name)
        .filter(|value| !value.is_empty())
        .ok_or(RemoteError::Missing(name))
}

fn header_with<F: FnMut(&str) -> Option<String>>(
    headers: &mut HeaderMap,
    name: &'static str,
    env: &'static str,
    env_var: F,
) -> Result<(), RemoteError> {
    let value = HeaderValue::from_str(&required_with(env, env_var)?)
        .map_err(|_| RemoteError::Header(env))?;
    headers.insert(HeaderName::from_static(name), value);
    Ok(())
}

/// Zvuk production request options: the account headers, and the key
/// processor that turns a keyserver answer into the AES-128 key.
fn options_with<F: FnMut(&str) -> Option<String>>(
    timeout: Duration,
    mut env_var: F,
) -> Result<Options, RemoteError> {
    let cipher_key = required_with(consts::CIPHER_ENV, &mut env_var)?;
    let mut headers = HeaderMap::new();
    header_with(&mut headers, "x-auth-token", consts::AUTH_ENV, &mut env_var)?;
    header_with(&mut headers, "x-sp-zv", consts::SP_ZV_ENV, &mut env_var)?;
    let mut key_headers = headers.clone();
    key_headers.insert("x-encrypted-key", HeaderValue::from_static(consts::SEED));
    let cipher = UniqueBinaryCipher::new(&format!("{cipher_key}{}", consts::SEED));
    let processor =
        Box::new(move |bytes: Vec<u8>| Ok(cipher.decrypt(&Bytes::from(bytes)).to_vec()));
    Ok(Options {
        headers,
        stall: consts::STALL,
        timeout,
        key: Some(KeyPolicy {
            processor,
            headers: key_headers,
        }),
        refresh: &[consts::AUTH_ENV, consts::SP_ZV_ENV],
    })
}

fn options(timeout: Duration) -> Result<Options, RemoteError> {
    options_with(timeout, |name| std::env::var(name).ok())
}

#[kithara::asset(
    ext = "toml",
    content_type = "application/x-kithara-hls-bundle",
    env = [
        "KITHARA_DRM_PROD_AUTH_TOKEN",
        "KITHARA_DRM_PROD_KEY",
        "KITHARA_DRM_PROD_SP_ZV_TOKEN"
    ],
    optional
)]
#[case::gapless_172833120_3(consts::MASTER, HydrateMode::Drm, consts::TIMEOUT)]
#[case::zvuk_112355726_1_drm(
    consts::REAL_TRACK_MASTER,
    HydrateMode::Drm,
    consts::REAL_TRACK_TIMEOUT
)]
#[case::zvuk_112355726_1_plain(
    consts::REAL_TRACK_MASTER,
    HydrateMode::Plain,
    consts::REAL_TRACK_TIMEOUT
)]
fn remote_hls_bundle(
    context: &BuildContext<'_>,
    master: &str,
    mode: HydrateMode,
    timeout: Duration,
) -> Result<Vec<u8>, RemoteError> {
    let master = Url::parse(master)?;
    Ok(hydrate(context, &master, &options(timeout)?, mode)?)
}

/// A catalogue track as delivered: the widest variant of its HLS stream,
/// decrypted into one fMP4 file.
#[kithara::asset(
    ext = "mp4",
    content_type = "audio/mp4",
    env = [
        "KITHARA_DRM_PROD_AUTH_TOKEN",
        "KITHARA_DRM_PROD_KEY",
        "KITHARA_DRM_PROD_SP_ZV_TOKEN"
    ],
    optional
)]
#[case::techno_160997949_1("https://cdn-hls-slicer.zvuk.com/drm/track/160997949_1/master.m3u8")]
fn remote_track(_context: &BuildContext<'_>, master: &str) -> Result<Vec<u8>, RemoteError> {
    Ok(flatten(
        &Url::parse(master)?,
        &options(consts::TRACK_TIMEOUT)?,
    )?)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native, flash(false))]
    fn missing_keyserver_credential_reports_variable_without_partial_bundle() {
        for missing in [consts::CIPHER_ENV, consts::AUTH_ENV, consts::SP_ZV_ENV] {
            let vars = HashMap::from([
                (consts::CIPHER_ENV, "cipher-key"),
                (consts::AUTH_ENV, "auth-token"),
                (consts::SP_ZV_ENV, "sp-zv-token"),
            ]);
            let error = options_with(consts::REAL_TRACK_TIMEOUT, |name| {
                (name != missing)
                    .then(|| vars.get(name).copied())
                    .flatten()
                    .map(str::to_owned)
            })
            .err()
            .expect("missing credential must fail before fetch or store write");
            assert!(
                matches!(error, RemoteError::Missing(var) if var == missing),
                "unexpected error for {missing}: {error}"
            );
            assert!(error.to_string().contains(missing), "{error}");
        }
    }
}
