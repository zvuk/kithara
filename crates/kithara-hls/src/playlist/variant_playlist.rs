#![forbid(unsafe_code)]

use futures::future::try_join_all;
use kithara_assets::{AssetScope, ResourceKey};
use kithara_bufpool::HasPool;
use url::Url;

use super::{
    location::PlaylistLocation,
    parse::{MediaPlaylist, VariantId, VariantStream},
    playlist_cache::PlaylistCache,
};
use crate::HlsResult;

#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
pub(crate) struct VariantPlaylist<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    cache: PlaylistCache<S>,
    location: PlaylistLocation,
    variant_id: VariantId,
}

impl<S> VariantPlaylist<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Reuses the master key when a single-rendition master doubles as the media playlist, so both
    /// point at one cache entry instead of minting a second.
    pub(crate) fn for_variant(
        cache: &PlaylistCache<S>,
        scope: &AssetScope<S>,
        master_url: &Url,
        master_key: &ResourceKey,
        variant: &VariantStream,
    ) -> HlsResult<Self> {
        let media_url = cache.resolve_url(master_url, &variant.uri)?;
        let location = PlaylistLocation::for_variant(scope, master_url, master_key, media_url)?;
        Ok(Self {
            location,
            cache: cache.clone(),
            variant_id: VariantId(variant.id.0),
        })
    }

    /// Fetch + parse this variant's media playlist (deduped + disk-cached through
    /// the `PlaylistCache`).
    ///
    /// # Errors
    /// Returns an error when fetching or parsing fails.
    pub(crate) async fn load(&self) -> HlsResult<MediaPlaylist> {
        self.cache
            .media_playlist(&self.location.key, &self.location.url, self.variant_id)
            .await
    }

    pub(crate) async fn refresh(&self) -> HlsResult<MediaPlaylist> {
        self.cache
            .reload_media_playlist(&self.location.key, &self.location.url)
            .await
    }
}

/// Load every variant's media playlist for `master`, in master order, by
/// constructing one [`VariantPlaylist`] per variant and loading variants
/// concurrently through `try_join_all`. `try_join_all` preserves input order, so
/// the returned playlists stay in master order.
///
/// # Errors
/// Returns an error when any variant URL fails to resolve or any media playlist
/// fails to fetch or parse.
pub(crate) async fn load_variant_playlists<S>(
    cache: &PlaylistCache<S>,
    scope: &AssetScope<S>,
    master_url: &Url,
    master_key: &ResourceKey,
    variants: &[VariantStream],
) -> HlsResult<(Vec<MediaPlaylist>, Vec<VariantPlaylist<S>>)>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let loadables = variants
        .iter()
        .map(|variant| VariantPlaylist::for_variant(cache, scope, master_url, master_key, variant))
        .collect::<HlsResult<Vec<_>>>()?;
    let media = try_join_all(loadables.iter().map(VariantPlaylist::load)).await?;
    Ok((media, loadables))
}
