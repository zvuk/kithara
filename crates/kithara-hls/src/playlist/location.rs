use kithara_assets::{AssetResource, AssetScope, ResourceKey};
use kithara_bufpool::HasPool;
use url::Url;

use crate::HlsResult;

#[derive(Clone)]
pub(super) struct PlaylistLocation {
    pub(super) key: ResourceKey,
    pub(super) url: Url,
}

impl PlaylistLocation {
    pub(super) fn for_variant<S>(
        scope: &AssetScope<S>,
        master_url: &Url,
        master_key: &ResourceKey,
        url: Url,
    ) -> HlsResult<Self>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let key = if &url == master_url {
            master_key.clone()
        } else {
            scope.key(&AssetResource::Url(url.clone()))?
        };
        Ok(Self { key, url })
    }
}
