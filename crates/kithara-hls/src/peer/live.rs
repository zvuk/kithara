use std::{
    io,
    task::{Context, Poll},
};

use futures::{FutureExt, future::join_all};
use kithara_assets::AssetsError;
use kithara_bufpool::HasPool;
use kithara_platform::{
    CancelToken,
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

type RefreshBatch = Vec<(usize, HlsResult<MediaPlaylist>)>;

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
    pending: Option<JoinHandle<HlsResult<RefreshBatch>>>,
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
        loaders: Vec<(usize, VariantPlaylist<S>)>,
        keys: KeyStore<S>,
        delay: Duration,
        cancel: CancelToken,
    ) -> JoinHandle<HlsResult<RefreshBatch>> {
        spawn(async move {
            kithara_platform::tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(HlsError::Cancelled),
                result = async {
                    time::sleep(delay).await;
                    Ok(join_all(loaders.into_iter().map(|(index, loader)| {
                        let keys = keys.clone();
                        async move {
                            let result = async {
                                let playlist = loader.refresh().await?;
                                keys.prefetch_aes128_keys(std::slice::from_ref(&playlist)).await?;
                                Ok(playlist)
                            }.await;
                            (index, result)
                        }
                    })).await)
                } => result,
            }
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
            Self::request(
                self.loaders
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| coord.variants[*index].is_open_live())
                    .map(|(index, loader)| (index, loader.clone()))
                    .collect(),
                self.keys.clone(),
                self.delay,
                coord.cancel.clone(),
            )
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
        let mut delay = None;
        for (index, result) in media {
            let variant = &coord.variants[index];
            let result = result.and_then(|playlist| {
                let decrypt = resolve_variant_decrypt_contexts(&self.keys, &playlist);
                let reader_floor = coord.resident_reader_floor(index, reader);
                tracing::debug!(
                    variant = index,
                    ?reader_floor,
                    first_sequence = playlist.segments.first().map(|segment| segment.sequence),
                    last_sequence = playlist.segments.last().map(|segment| segment.sequence),
                    "refreshed live rendition"
                );
                variant.refresh_playlist(
                    &playlist,
                    &self.master.variants[index],
                    &decrypt,
                    ctx,
                    reader_floor,
                )?;
                if variant.is_open_live() {
                    let interval = playlist.target_duration / 2;
                    delay = Some(delay.map_or(interval, |current: Duration| current.min(interval)));
                }
                Ok(())
            });
            if let Err(error) = result {
                if index == coord.variant_index() {
                    return Poll::Ready(Err(error));
                }
                tracing::warn!(variant = index, %error, "inactive live rendition failed");
                variant.fail_live(ctx);
            }
        }
        coord
            .playhead_write()
            .set_duration(coord.active().duration_if_complete());
        if let Some(delay) = delay {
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

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
pub(super) mod tests {
    use std::{
        assert_matches,
        num::NonZeroU64,
        sync::atomic::{AtomicU32, Ordering},
        task::Context,
    };

    use futures::task::noop_waker;
    use kithara_abr::{
        Abr, AbrController, AbrMode, AbrReason, AbrSettings, AbrState, VariantIndex,
    };
    use kithara_platform::{
        sync::Arc,
        tokio::{sync::mpsc, task::yield_now},
    };
    use kithara_stream::{
        ActivityWriter, ContainerFormat, PlayheadState, ReaderInput, ReaderProfile, ReaderWarmup,
        VariantControl,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        event::HlsEvents,
        peer::{HlsPeer, track::HlsTrackState},
        stream::HlsCoordEnv,
        test_pools::TestPools,
        variant::{
            PlaylistTail,
            tests::{live_manifest, live_master, radio_parts, test_ctx},
        },
    };

    pub(in crate::peer) fn live_coord(
        ctx: &PlanCtx<TestPools>,
        counts: &[usize],
    ) -> (Arc<HlsCoord<TestPools>>, KeyStore<TestPools>, Arc<AbrState>) {
        let variants = counts
            .iter()
            .enumerate()
            .map(|(index, &count)| {
                let media = live_manifest(0, count, false);
                let count = u32::try_from(count).expect("window size");
                radio_parts(ctx, ContainerFormat::Adts, count).into_variant(
                    index,
                    ctx,
                    PlaylistTail::from(&media),
                )
            })
            .collect::<Vec<_>>();
        let writer = ActivityWriter::new();
        let cancel = kithara_test_utils::cancel_token();
        let peer = Arc::new(HlsPeer::<TestPools>::new(
            writer.reader(),
            AbrMode::Auto(Some(VariantIndex::new(0))),
            cancel.clone(),
        ));
        let controller = AbrController::new(AbrSettings::builder().cancel(cancel.clone()).build());
        let abr = controller.register(&(peer.clone() as Arc<dyn Abr>));
        let handle = ctx.config.downloader.register(peer.clone(), None);
        let keys = KeyStore::new(
            handle,
            ctx.scope.clone(),
            ctx.bus.clone(),
            None,
            None,
            ctx.config.pools.clone(),
        );
        let coord = Arc::new(HlsCoord::new(
            HlsCoordEnv {
                lane: ctx.lane.clone(),
                emit: Arc::new(HlsEvents::new(ctx.bus.clone(), 8)),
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
            variants.into(),
        ));
        (coord, keys, peer.abr_state())
    }

    async fn ready_refresh(
        keys: KeyStore<TestPools>,
        batch: RefreshBatch,
    ) -> LiveRefresh<TestPools> {
        let variants = vec![live_master().variants[0].clone(); batch.len()];
        let pending = spawn(async move { Ok(batch) });
        while !pending.is_finished() {
            yield_now().await;
        }
        LiveRefresh {
            loaders: vec![],
            master: ParsedMaster { variants },
            keys,
            pending: Some(pending),
            delay: Duration::from_secs(1),
        }
    }

    #[kithara::test(tokio)]
    #[case::open(false)]
    #[case::closed(true)]
    async fn a_backpressured_refresh_keeps_the_live_source_until_admission(#[case] complete: bool) {
        let ctx = test_ctx(4);
        let (coord, keys, _) = live_coord(&ctx, &[60]);
        let before = (coord.active().segment_end(), coord.active().total_bytes());
        let media = live_manifest(1, 60, complete);
        let mut refresh = ready_refresh(keys.clone(), vec![(0, Ok(media.clone()))]).await;
        assert!(matches!(
            refresh.poll(&mut Context::from_waker(&noop_waker()), &coord, &ctx, 0),
            Poll::Ready(Ok(RefreshProgress::Updated))
        ));
        assert_eq!(
            before,
            (coord.active().segment_end(), coord.active().total_bytes())
        );
        assert!(coord.active().is_open_live());
        coord.set_position(64);
        let mut refresh = ready_refresh(keys, vec![(0, Ok(media))]).await;
        let result = refresh.poll(&mut Context::from_waker(&noop_waker()), &coord, &ctx, 2);
        if complete {
            assert!(matches!(result, Poll::Ready(Ok(RefreshProgress::Complete))));
        } else {
            assert!(matches!(result, Poll::Ready(Ok(RefreshProgress::Updated))));
        }
        assert_eq!(coord.active().segment_end(), 61);
        assert_eq!(coord.active().is_open_live(), !complete);
    }

    #[kithara::test(tokio)]
    #[case::crossed_boundary(false)]
    #[case::parked_at_old_end(true)]
    async fn refresh_reconciles_the_reader_before_retiring_the_window(#[case] parked_at_end: bool) {
        let ctx = test_ctx(4);
        let (coord, keys, _) = live_coord(&ctx, &[60]);
        coord.set_position(if parked_at_end { 60 * 32 } else { 32 });
        let reader = Arc::new(AtomicU32::new(if parked_at_end { 59 } else { 0 }));
        let refresh = ready_refresh(keys, vec![(0, Ok(live_manifest(1, 60, false)))]).await;
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut track = HlsTrackState::new(coord.clone(), reader.clone(), rx, Some(refresh));
        let waker = noop_waker();
        let outcome = track
            .reconcile(&mut Context::from_waker(&waker))
            .expect("active track");
        assert_eq!(coord.active().segment_end(), 61);
        let expected = if parked_at_end { 60 } else { 1 };
        assert_eq!(outcome.seg_at_reader, expected);
        assert_eq!(reader.load(Ordering::Acquire), expected);
    }

    #[kithara::test(tokio)]
    #[case::independent_window(false, false)]
    #[case::inactive_failure(true, false)]
    #[case::constructing_reader(false, true)]
    async fn inactive_refresh_is_independent_of_active_reader(
        #[case] failed: bool,
        #[case] incoming: bool,
    ) {
        let ctx = test_ctx(4);
        let (coord, keys, abr) = live_coord(&ctx, &[60, 3]);
        coord.set_position(50 * 32);
        if incoming {
            abr.request_target(VariantIndex::new(1), AbrReason::ManualOverride);
            let plan = VariantControl::plan_variant_reader(&*coord, Some(Duration::from_secs(4)))
                .expect("plan")
                .expect("switch");
            let profile =
                ReaderProfile::new(ReaderInput::InitOnly, ReaderWarmup::None, NonZeroU64::MIN);
            VariantControl::prepare_variant_reader(&*coord, plan, profile)
                .expect("prepare")
                .expect("incoming");
        }
        let inactive = if failed {
            Err(HlsError::PlaylistParse("inactive failure".into()))
        } else {
            Ok(live_manifest(if incoming { 2 } else { 1 }, 3, false))
        };
        let mut refresh = ready_refresh(
            keys.clone(),
            vec![(0, Ok(live_manifest(1, 60, false))), (1, inactive)],
        )
        .await;
        assert!(matches!(
            refresh.poll(&mut Context::from_waker(&noop_waker()), &coord, &ctx, 50),
            Poll::Ready(Ok(_))
        ));
        assert!(coord.active().is_open_live());
        assert_eq!(coord.variants[1].is_open_live(), !failed);
        if !failed {
            assert_eq!(coord.variants[1].segment_byte_offset(0), Some(0));
        }
        if incoming {
            let header = &coord.dispatch_incoming(&ctx, 1)[0];
            assert_eq!(header.url().path(), "/seg0.m4s");
        }
        let delay = Duration::from_secs(3600);
        let pending = LiveRefresh::request(vec![], keys, delay, coord.cancel.clone());
        coord.cancel.cancel();
        assert_matches!(
            pending.await.expect("refresh task"),
            Err(HlsError::Cancelled)
        );
    }
}
