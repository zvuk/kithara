use std::{
    io,
    task::{Context, Poll},
};

use futures::{FutureExt, future::try_join_all};
use kithara_assets::AssetsError;
use kithara_bufpool::HasPool;
use kithara_platform::{
    time::{self, Duration},
    tokio::task::{JoinHandle, spawn},
};

use crate::{
    HlsError, HlsResult,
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
    pending: Option<JoinHandle<HlsResult<Vec<MediaPlaylist>>>>,
    delay: Duration,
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
        Some(Self {
            loaders,
            master,
            keys,
            pending: None,
            delay,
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
    ) -> JoinHandle<HlsResult<Vec<MediaPlaylist>>> {
        spawn(async move {
            time::sleep(delay).await;
            let media = try_join_all(loaders.iter().map(VariantPlaylist::refresh)).await?;
            keys.prefetch_aes128_keys(&media).await?;
            Ok(media)
        })
    }

    pub(super) fn poll(
        &mut self,
        cx: &mut Context<'_>,
        coord: &HlsCoord<S>,
        ctx: &PlanCtx<S>,
        reader: u32,
    ) -> Poll<HlsResult<RefreshProgress>> {
        // Initialize JS-backed timers on the downloader worker that polls this peer.
        let pending = self.pending.get_or_insert_with(|| {
            Self::request(self.loaders.clone(), self.keys.clone(), self.delay)
        });
        let media = match pending.poll_unpin(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result.map_err(|error| {
                if error.is_cancelled() {
                    HlsError::Cancelled
                } else {
                    HlsError::Assets(AssetsError::Io(io::Error::other(error)))
                }
            })??,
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
            self.pending = None;
            self.delay = delay;
            cx.waker().wake_by_ref();
            Poll::Ready(Ok(RefreshProgress::Updated))
        } else {
            Poll::Ready(Ok(RefreshProgress::Complete))
        }
    }
}

impl<S> Drop for LiveRefresh<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.abort();
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) mod tests {
    use std::{
        sync::atomic::{AtomicU32, Ordering},
        task::Context,
    };

    use futures::task::noop_waker;
    use kithara_abr::{Abr, AbrController, AbrMode, AbrSettings, VariantIndex};
    use kithara_download::Peer;
    use kithara_events::DeferredBus;
    use kithara_platform::{
        CancelToken,
        sync::Arc,
        tokio::{sync::mpsc, task::yield_now},
    };
    use kithara_stream::{ActivityWriter, AudioCodec, ContainerFormat, PlayheadState};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        handle::StreamPeer,
        peer::{HlsPeer, track::HlsTrackState},
        stream::HlsCoordEnv,
        variant::{
            PlaylistTail, VariantParts,
            tests::{live_manifest, make_seg, test_ctx},
        },
    };

    pub(in crate::peer) fn live_coord(
        ctx: &PlanCtx<crate::test_pools::TestPools>,
    ) -> (
        Arc<HlsCoord<crate::test_pools::TestPools>>,
        KeyStore<crate::test_pools::TestPools>,
    ) {
        let media = live_manifest(0, 60, false);
        let variant = VariantParts {
            init: None,
            segments: (0..60)
                .map(|index| make_seg(index, 32, &ctx.scope))
                .collect(),
            codec: Some(AudioCodec::AacLc),
            container: Some(ContainerFormat::Adts),
        }
        .into_variant(0, ctx, PlaylistTail::from(&media));
        let writer = ActivityWriter::new();
        let cancel = CancelToken::never();
        let peer = Arc::new(HlsPeer::<crate::test_pools::TestPools>::new(
            writer.reader(),
            AbrMode::Auto(Some(VariantIndex::new(0))),
            cancel.clone(),
        ));
        let abr_peer: Arc<dyn Abr> = peer.clone();
        let controller = AbrController::new(AbrSettings::builder().cancel(cancel.clone()).build());
        let abr = controller.register(&abr_peer);
        let download_peer: Arc<dyn Peer> = peer.clone();
        let stream_peer = StreamPeer::register(
            &ctx.config.downloader,
            download_peer,
            ctx.bus.clone(),
            ctx.scope.clone(),
        );
        let keys = KeyStore::new(
            stream_peer.peer_handle(),
            ctx.scope.clone(),
            ctx.bus.clone(),
            None,
            None,
            ctx.config.pools.clone(),
        );
        let coord = Arc::new(HlsCoord::new(
            HlsCoordEnv {
                emit: Arc::new(DeferredBus::new(ctx.bus.clone(), 8)),
                scope: ctx.scope.clone(),
                cancel,
                config: ctx.config.clone(),
                look_ahead_segments: None,
                signal: ctx.signal.clone(),
            },
            Arc::new(PlayheadState::new()),
            writer,
            abr,
            peer.abr_state(),
            Arc::from(vec![variant]),
        ));
        (coord, keys)
    }

    #[kithara::test(tokio)]
    #[case::crossed_boundary(false)]
    #[case::parked_at_old_end(true)]
    async fn refresh_reconciles_the_reader_before_retiring_the_window(#[case] parked_at_end: bool) {
        let ctx = test_ctx(4);
        let (coord, keys) = live_coord(&ctx);
        coord.set_position(if parked_at_end { 60 * 32 } else { 32 });
        let reader = Arc::new(AtomicU32::new(if parked_at_end { 59 } else { 0 }));
        let refreshed = live_manifest(1, 60, false);
        let pending = spawn(async move { Ok(vec![refreshed]) });
        while !pending.is_finished() {
            yield_now().await;
        }
        let master = crate::parse_master_playlist(
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nradio.m3u8\n",
        )
        .expect("master");
        let refresh = LiveRefresh {
            loaders: vec![],
            master,
            keys,
            pending: Some(pending),
            delay: Duration::from_secs(1),
        };
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut track = HlsTrackState::new(coord.clone(), reader.clone(), rx, Some(refresh));
        let waker = noop_waker();
        let outcome = track
            .reconcile(&mut Context::from_waker(&waker))
            .expect("active track");
        assert_eq!(
            coord.active().segment_end(),
            61,
            "reader in the window must not terminate refresh"
        );
        let expected = if parked_at_end { 60 } else { 1 };
        assert_eq!(outcome.seg_at_reader, expected);
        assert_eq!(reader.load(Ordering::Acquire), expected);
    }
}
