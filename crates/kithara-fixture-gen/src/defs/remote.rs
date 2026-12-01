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
    hls_hydrate::{KeyPolicy, Options, decrypt_bundle, flatten, hydrate},
};

mod consts {
    use super::Duration;

    pub(super) const AUTH_ENV: &str = "KITHARA_DRM_PROD_AUTH_TOKEN";
    pub(super) const CIPHER_ENV: &str = "KITHARA_DRM_PROD_KEY";
    pub(super) const KEYSERVER_ORIGIN: &str = "https://zvuk.com";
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
    #[error("required dependency input `{0}` is missing")]
    MissingInput(&'static str),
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

/// Zvuk production keyserver options: credentials stay scoped to the
/// HTTPS keyserver origin rather than CDN playlists or media segments.
fn options_with<F: FnMut(&str) -> Option<String>>(
    timeout: Duration,
    mut env_var: F,
) -> Result<Options, RemoteError> {
    let cipher_key = required_with(consts::CIPHER_ENV, &mut env_var)?;
    let mut key_headers = HeaderMap::new();
    header_with(
        &mut key_headers,
        "x-auth-token",
        consts::AUTH_ENV,
        &mut env_var,
    )?;
    header_with(&mut key_headers, "x-sp-zv", consts::SP_ZV_ENV, &mut env_var)?;
    key_headers.insert("x-encrypted-key", HeaderValue::from_static(consts::SEED));
    let allowed_origin = Url::parse(consts::KEYSERVER_ORIGIN)?;
    let cipher = UniqueBinaryCipher::new(&format!("{cipher_key}{}", consts::SEED));
    let processor =
        Box::new(move |bytes: Vec<u8>| Ok(cipher.decrypt(&Bytes::from(bytes)).to_vec()));
    Ok(Options {
        refresh: &[consts::AUTH_ENV, consts::SP_ZV_ENV],
        stall: consts::STALL,
        timeout,
        key: Some(KeyPolicy {
            allowed_origin,
            headers: key_headers,
            processor,
        }),
    })
}

fn options(timeout: Duration) -> Result<Options, RemoteError> {
    options_with(timeout, |name| std::env::var(name).ok())
}

fn hls_bundle_format() -> Vec<u8> {
    b"remote-hls-bundle-v2".to_vec()
}

fn hls_plain_format() -> Vec<u8> {
    b"remote-hls-plain-v2".to_vec()
}

#[kithara::asset(
    ext = "toml",
    content_type = "application/x-kithara-hls-bundle",
    env = [
        "KITHARA_DRM_PROD_AUTH_TOKEN",
        "KITHARA_DRM_PROD_KEY",
        "KITHARA_DRM_PROD_SP_ZV_TOKEN"
    ],
    format = hls_bundle_format,
    optional
)]
#[case::gapless_172833120_3(consts::MASTER, consts::TIMEOUT)]
#[case::zvuk_112355726_1_drm(consts::REAL_TRACK_MASTER, consts::REAL_TRACK_TIMEOUT)]
fn remote_hls_bundle(
    context: &BuildContext<'_>,
    master: &str,
    timeout: Duration,
) -> Result<Vec<u8>, RemoteError> {
    let master = Url::parse(master)?;
    Ok(hydrate(context, &master, &options(timeout)?)?)
}

/// Unencrypted HLS ladder derived locally from the hydrated DRM snapshot.
#[kithara::asset(
    ext = "toml",
    content_type = "application/x-kithara-hls-bundle",
    format = hls_plain_format,
    depends_on = ["remote_hls_bundle_{case}_drm"],
    optional
)]
#[case::zvuk_112355726_1()]
fn remote_hls_plain(context: &BuildContext<'_>, inputs: &[&[u8]]) -> Result<Vec<u8>, RemoteError> {
    let drm_manifest = inputs
        .first()
        .ok_or(RemoteError::MissingInput("remote_hls_bundle"))?;
    Ok(decrypt_bundle(context, drm_manifest)?)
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
    #[case::cipher_key(consts::CIPHER_ENV)]
    #[case::auth_token(consts::AUTH_ENV)]
    #[case::sp_zv_token(consts::SP_ZV_ENV)]
    fn missing_keyserver_credential_reports_variable_without_partial_bundle(
        #[case] missing: &'static str,
    ) {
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

    #[kithara::test(native, flash(false))]
    fn options_pins_account_headers_to_https_zvuk_keyserver_origin() {
        let vars = HashMap::from([
            (consts::CIPHER_ENV, "cipher-key"),
            (consts::AUTH_ENV, "auth-token"),
            (consts::SP_ZV_ENV, "sp-zv-token"),
        ]);
        let opts = options_with(consts::REAL_TRACK_TIMEOUT, |name| {
            vars.get(name).copied().map(str::to_owned)
        })
        .expect("valid credentials build options");
        let policy = opts.key.expect("key policy");
        assert_eq!(policy.allowed_origin.scheme(), "https");
        assert_eq!(policy.allowed_origin.host_str(), Some("zvuk.com"));
        assert_eq!(policy.allowed_origin.port_or_known_default(), Some(443));
        assert!(policy.allowed_origin.username().is_empty());
        assert!(policy.allowed_origin.password().is_none());
        assert_eq!(
            policy
                .headers
                .get("x-auth-token")
                .and_then(|value| value.to_str().ok()),
            Some("auth-token")
        );
        assert_eq!(
            policy
                .headers
                .get("x-sp-zv")
                .and_then(|value| value.to_str().ok()),
            Some("sp-zv-token")
        );
        assert_eq!(
            policy
                .headers
                .get("x-encrypted-key")
                .and_then(|value| value.to_str().ok()),
            Some(consts::SEED)
        );
    }
}
