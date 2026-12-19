#![forbid(unsafe_code)]

use kithara_assets::{AssetResource, AssetScope, ResourceKey};
use kithara_bufpool::HasPool;
use url::Url;

use super::{parse::ParsedMaster, playlist_cache::PlaylistCache};
use crate::HlsResult;

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct MasterPlaylist<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    cache: PlaylistCache<S>,
    #[field(get, vis = "pub(crate)")]
    key: ResourceKey,
    url: Url,
}

impl<S> MasterPlaylist<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(cache: PlaylistCache<S>, scope: &AssetScope<S>, url: Url) -> HlsResult<Self> {
        let key = scope.key(&AssetResource::Url(url.clone()))?;
        Ok(Self { cache, key, url })
    }

    /// Fetch + parse the master playlist (deduped + disk-cached through the
    /// `PlaylistCache`).
    ///
    /// # Errors
    /// Returns an error when fetching or parsing fails.
    pub(crate) async fn load(&self) -> HlsResult<ParsedMaster> {
        self.cache.master_playlist(&self.key, &self.url).await
    }
}
