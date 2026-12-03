use std::task::{Context, Poll};

use futures::{
    FutureExt,
    future::{BoxFuture, try_join_all},
};
use kithara_bufpool::HasPool;
use kithara_platform::time::{self, Duration};

use crate::{
    HlsResult,
    playlist::{
        KeyStore, MediaPlaylist, ParsedMaster, resolve_variant_decrypt_contexts,
        variant_playlist::VariantPlaylist,
    },
    stream::HlsCoord,
    variant::PlanCtx,
};

pub(super) enum RefreshProgress {
    Updated,
    Complete,
}

pub(crate) struct LiveRefresh<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    loaders: Vec<VariantPlaylist<S>>,
    master: ParsedMaster,
    keys: KeyStore<S>,
    pending: BoxFuture<'static, HlsResult<Vec<MediaPlaylist>>>,
}

impl<S> LiveRefresh<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(
        loaders: Vec<VariantPlaylist<S>>,
        master: ParsedMaster,
        keys: KeyStore<S>,
        media: &[MediaPlaylist],
    ) -> Option<Self> {
        let delay = Self::interval(media)?;
        let pending = Self::request(loaders.clone(), keys.clone(), delay);
        Some(Self {
            loaders,
            master,
            keys,
            pending,
        })
    }

    fn interval(media: &[MediaPlaylist]) -> Option<Duration> {
        media
            .iter()
            .filter(|playlist| !playlist.has_end_list)
            .map(|playlist| playlist.target_duration / 2)
            .min()
    }

    fn request(
        loaders: Vec<VariantPlaylist<S>>,
        keys: KeyStore<S>,
        delay: Duration,
    ) -> BoxFuture<'static, HlsResult<Vec<MediaPlaylist>>> {
        async move {
            time::sleep(delay).await;
            let media = try_join_all(loaders.iter().map(VariantPlaylist::refresh)).await?;
            keys.prefetch_aes128_keys(&media).await?;
            Ok(media)
        }
        .boxed()
    }

    pub(super) fn poll(
        &mut self,
        cx: &mut Context<'_>,
        coord: &HlsCoord<S>,
        ctx: &PlanCtx<S>,
        reader: u32,
    ) -> Poll<HlsResult<RefreshProgress>> {
        let media = match self.pending.poll_unpin(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result?,
        };
        for (index, playlist) in media.iter().enumerate() {
            let decrypt = resolve_variant_decrypt_contexts(&self.keys, playlist);
            coord.variants[index].refresh_playlist(
                playlist,
                &self.master.variants[index],
                &decrypt,
                ctx,
                reader,
            )?;
        }
        coord
            .playhead_write()
            .set_duration(coord.active().duration_if_complete());
        if let Some(delay) = Self::interval(&media) {
            self.pending = Self::request(self.loaders.clone(), self.keys.clone(), delay);
            cx.waker().wake_by_ref();
            Poll::Ready(Ok(RefreshProgress::Updated))
        } else {
            Poll::Ready(Ok(RefreshProgress::Complete))
        }
    }
}
