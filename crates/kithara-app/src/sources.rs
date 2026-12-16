use std::fmt;

use kithara::{
    hls::KeyOptions,
    play::{Headers, ResourceSrc},
};
use url::Url;

use crate::{
    config::AppConfig,
    pools::{AppResourceConfig, AppTrackSource},
};

/// Build a track source with the app's network, asset, and DRM state.
/// Matching policy headers also apply to playlist and segment requests.
#[must_use]
pub fn build_source(url: &str, config: &AppConfig) -> AppTrackSource {
    build_resource_config(url, config).map_or_else(
        || AppTrackSource::Uri(url.to_string()),
        |cfg| AppTrackSource::Config(Box::new(cfg)),
    )
}

/// Builds a resolved media request through the same shared resource pipeline.
///
/// # Errors
/// Returns invalid input rather than discarding headers on an invalid URL.
pub(crate) fn build_resolved_source(
    stream: &kithara_app_library::ResolvedStream,
    config: &AppConfig,
) -> Result<AppTrackSource, kithara_app_library::SourceFault> {
    if !matches!(stream.url.scheme(), "http" | "https") {
        return Err(kithara_app_library::SourceFault::InvalidInput);
    }
    let resource = resource_config(
        stream.url.as_str(),
        config,
        Some(&stream.headers),
        stream.cache_scope.as_deref(),
    )
    .ok_or(kithara_app_library::SourceFault::InvalidInput)?;
    Ok(AppTrackSource::Config(Box::new(resource)))
}

/// Build an [`AppResourceConfig`] for `url` with the app's shared stores,
/// downloader, flush hub, and DRM routing injected (same as
/// [`build_source`]). `None` when `url` is not a valid source.
#[must_use]
pub(crate) fn build_resource_config(url: &str, config: &AppConfig) -> Option<AppResourceConfig> {
    resource_config(url, config, None, None)
}

fn resource_config(
    url: &str,
    config: &AppConfig,
    request_headers: Option<&Headers>,
    cache_scope: Option<&str>,
) -> Option<AppResourceConfig> {
    let src = match ResourceSrc::parse(url) {
        Ok(src) => src,
        Err(e) => {
            tracing::error!(%e, "failed to build resource config");
            return None;
        }
    };
    let builder = AppResourceConfig::for_src(src);
    let registry = config.drm.registry();
    let keys = if registry.is_empty() {
        KeyOptions::default()
    } else {
        KeyOptions::builder().key_registry(registry.clone()).build()
    };
    let headers = Url::parse(url).ok().and_then(|parsed| {
        let host = parsed.host_str().unwrap_or("");
        config.drm.resource_headers(&parsed).map_or_else(
            || {
                tracing::debug!(
                    host,
                    "drm: no registry rule for host -- plain (non-DRM) resource path"
                );
                None
            },
            |h| {
                tracing::info!(
                    host,
                    header_names = ?HeaderNames(&h),
                    "drm: registry rule matched, forwarding headers to resource"
                );
                Some(h)
            },
        )
    });
    let merged_headers = merge_headers(headers, request_headers);
    let discriminator = cache_scope.map(str::to_owned).or_else(|| {
        merged_headers
            .as_ref()
            .and_then(Headers::sensitive_fingerprint)
    });
    Some(
        builder
            .downloader(config.downloader.clone())
            .store(config.store.clone())
            .keys(keys)
            .maybe_headers(merged_headers)
            .maybe_discriminator(discriminator)
            .audio(config.audio.clone())
            .maybe_preload_chunks(config.preload_chunks)
            .maybe_audio_buffer_chunks(config.audio_buffer_chunks)
            .hls(config.hls.clone())
            .file(config.file.clone())
            .build(),
    )
}

fn merge_headers(mut policy: Option<Headers>, request: Option<&Headers>) -> Option<Headers> {
    if let Some(request) = request.filter(|headers| !headers.is_empty()) {
        let headers = policy.get_or_insert_default();
        for (name, value) in request.iter() {
            headers.insert(name, value);
        }
    }
    policy
}

/// Build the full set of [`AppTrackSource`]s from `config.tracks`.
#[must_use]
pub fn build_sources(config: &AppConfig) -> Vec<AppTrackSource> {
    config
        .tracks
        .iter()
        .map(|url| build_source(url, config))
        .collect()
}

struct HeaderNames<'a>(&'a Headers);

impl fmt::Debug for HeaderNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(name, _)| name))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn stream_headers_preserve_policy_fields_and_override_the_same_name() {
        let mut policy = Headers::default();
        policy.insert("User-Agent", "configured-agent");
        policy.insert("Authorization", "old-token");
        let mut stream = Headers::default();
        stream.insert("authorization", "resolved-token");
        let merged = merge_headers(Some(policy), Some(&stream)).expect("merged request headers");
        assert_eq!(merged.get("user-agent"), Some("configured-agent"));
        assert_eq!(merged.get("Authorization"), Some("resolved-token"));
        assert_eq!(merge_headers(None, Some(&stream)), Some(stream));
        assert_eq!(merge_headers(None, Some(&Headers::default())), None);
    }

    #[cfg(feature = "gui")]
    #[kithara::test(native, tokio)]
    async fn authorized_streams_isolate_cache_keys_across_accounts_for_identical_urls() {
        use ::kithara::{assets::AssetResource, platform::CancelScope};
        use kithara_app_library::ResolvedStream;

        let scope = CancelScope::new(None);
        let cancel = scope.token();
        let config = crate::analysis::fixtures::app_config(
            &cancel,
            crate::analysis::fixtures::memory_store(),
        );
        let url = Url::parse("https://media.example/track.mp3").expect("valid URL");
        let resource = AssetResource::Source {
            extension: "mp3".to_owned(),
        };

        let key_of = |stream: &ResolvedStream| {
            let AppTrackSource::Config(cfg) =
                build_resolved_source(stream, &config).expect("valid resolved source")
            else {
                panic!("resolved stream must build a resource config");
            };
            cfg.asset_key(&resource).expect("file layout key")
        };

        let plain = ResolvedStream {
            url: url.clone(),
            headers: Headers::default(),
            cache_scope: None,
        };
        let scoped_a = ResolvedStream {
            url: url.clone(),
            headers: Headers::default(),
            cache_scope: Some("account:alpha".to_owned()),
        };
        let scoped_b = ResolvedStream {
            url: url.clone(),
            headers: Headers::default(),
            cache_scope: Some("account:beta".to_owned()),
        };
        assert_ne!(
            key_of(&scoped_a).asset_root(),
            key_of(&scoped_b).asset_root()
        );
        assert_ne!(key_of(&scoped_a).asset_root(), key_of(&plain).asset_root());

        let mut headers_a = Headers::default();
        headers_a.insert("Authorization", "Bearer account-alpha-token");
        let mut headers_b = Headers::default();
        headers_b.insert("Authorization", "Bearer account-beta-token");
        let auth_a = ResolvedStream {
            url: url.clone(),
            headers: headers_a.clone(),
            cache_scope: None,
        };
        let auth_a_repeat = ResolvedStream {
            url: url.clone(),
            headers: headers_a,
            cache_scope: None,
        };
        let auth_b = ResolvedStream {
            url,
            headers: headers_b,
            cache_scope: None,
        };

        assert_eq!(
            key_of(&auth_a).asset_root(),
            key_of(&auth_a_repeat).asset_root()
        );
        assert_ne!(key_of(&auth_a).asset_root(), key_of(&auth_b).asset_root());
        assert_ne!(key_of(&auth_a).asset_root(), key_of(&plain).asset_root());
    }
}
