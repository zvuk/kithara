use std::{
    sync::atomic::{AtomicU32, Ordering},
    task::{Context, Waker},
};

use kithara_assets::ResourceKey;
use kithara_bufpool::HasPool;
use kithara_platform::{sync::Arc, tokio::sync::mpsc};

use super::{
    live::{LiveRefresh, RefreshProgress},
    scheduler::Dispatch,
};
use crate::{stream::HlsCoord, variant::PlanCtx};

pub(super) struct HlsTrackState<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) coord: Arc<HlsCoord<S>>,
    pub(super) dispatch: Dispatch,
    /// Reused from the parent peer: the reader's last-known segment index,
    /// observed by ABR progress and initialized when the peer activates.
    reader_segment: Arc<AtomicU32>,
    pub(super) waker: Option<Waker>,
    eviction_rx: mpsc::UnboundedReceiver<ResourceKey>,
    /// Variant against which the stored reader segment was resolved. A flip
    /// re-keys the byte space even when the segment index stays unchanged.
    reader_variant: usize,
    refresh: Option<LiveRefresh<S>>,
}

pub(super) struct PollOutcome<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) coord: Arc<HlsCoord<S>>,
    pub(super) ctx: PlanCtx<S>,
    pub(super) evictions: Vec<ResourceKey>,
    pub(super) seg_at_reader: u32,
    pub(super) needs_retick: bool,
}

impl<S> HlsTrackState<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) fn new(
        coord: Arc<HlsCoord<S>>,
        reader_segment: Arc<AtomicU32>,
        eviction_rx: mpsc::UnboundedReceiver<ResourceKey>,
        refresh: Option<LiveRefresh<S>>,
    ) -> Self {
        Self {
            reader_variant: coord.variant_index(),
            coord,
            dispatch: Dispatch::default(),
            reader_segment,
            eviction_rx,
            waker: None,
            refresh,
        }
    }

    /// Reconcile under the peer's state guard. The returned work runs after
    /// that guard drops: ABR reevaluation reads peer progress and re-locks it.
    pub(super) fn reconcile(&mut self, cx: &mut Context<'_>) -> Option<PollOutcome<S>> {
        self.waker = Some(cx.waker().clone());
        let coord = Arc::clone(&self.coord);
        if coord.cancel.is_cancelled() {
            self.refresh = None;
            return None;
        }
        let ctx = self.plan_ctx();
        let mut seg_at_reader = self.apply_boundary_crossing(&coord, &ctx);
        let mut refreshed = false;
        if let Some(refresh) = self.refresh.as_mut() {
            match refresh.poll(cx, &coord, &ctx, seg_at_reader) {
                std::task::Poll::Pending => {}
                std::task::Poll::Ready(Ok(RefreshProgress::Updated)) => refreshed = true,
                std::task::Poll::Ready(Ok(RefreshProgress::Complete)) => {
                    refreshed = true;
                    self.refresh = None;
                }
                std::task::Poll::Ready(Err(error)) => {
                    coord.fail_live_refresh(&ctx, &error);
                    self.refresh = None;
                }
            }
        }
        if refreshed {
            seg_at_reader = self.apply_boundary_crossing(&coord, &ctx);
        }
        let needs_retick = coord.reconcile_escape(seg_at_reader) || refreshed;
        let evictions = self.drain_evictions();
        Some(PollOutcome {
            coord,
            ctx,
            evictions,
            seg_at_reader,
            needs_retick,
        })
    }

    /// Track the reader's segment and re-aim the plan when a seek or variant
    /// change re-keys the byte space. Exact incoming sessions own promotion.
    fn apply_boundary_crossing(&mut self, coord: &HlsCoord<S>, ctx: &PlanCtx<S>) -> u32 {
        let pos = coord.position();
        let prev = self.reader_segment.load(Ordering::Acquire);
        let variant_now = coord.variant_index();
        let variant_changed = self.reader_variant != variant_now;
        self.reader_variant = variant_now;
        let demand_segment = coord.demand_segment_at_offset(pos);
        let resolved = demand_segment.unwrap_or(prev);
        let boundary_crossed = prev != resolved;
        if boundary_crossed {
            self.reader_segment.store(resolved, Ordering::Release);
        }
        let discontinuous_advance = boundary_crossed && resolved != prev.saturating_add(1);
        let aligned_rescue =
            variant_changed && demand_segment.is_some() && coord.active().header_is_addressable();
        if aligned_rescue {
            coord.active().rebuild_with_decoder_probe(ctx, resolved);
            coord.dispatch_inputs_changed();
        } else if discontinuous_advance {
            let active = coord.active();
            active.rebuild(ctx, active.seek_readahead_start_segment(resolved));
            coord.dispatch_inputs_changed();
        }
        resolved
    }

    /// Buffer eviction work for the lock-free dispatch phase.
    fn drain_evictions(&mut self) -> Vec<ResourceKey> {
        let mut out: Vec<ResourceKey> = Vec::new();
        while let Ok(key) = self.eviction_rx.try_recv() {
            out.push(key);
        }
        out
    }

    fn plan_ctx(&self) -> PlanCtx<S> {
        PlanCtx {
            lane: self.coord.lane.clone(),
            bus: self.coord.emit.bus().clone(),
            scope: self.coord.scope.clone(),
            config: Arc::clone(&self.coord.config),
            look_ahead_segments: self.coord.look_ahead_segments,
            signal: self.coord.signal(),
        }
    }
}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests {
    use futures::task::noop_waker;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        peer::live::tests::live_coord,
        variant::tests::{live_manifest, live_master, test_ctx},
    };

    #[kithara::test(tokio)]
    async fn changed_live_variant_probes_the_first_retained_header() {
        let ctx = test_ctx(4);
        let (coord, keys, _) = live_coord(&ctx, &[60]);
        let variant = coord.active();
        let master = live_master();
        variant
            .refresh_playlist(
                &live_manifest(2, 60, false),
                &master.variants[0],
                &vec![None; 60],
                &ctx,
                Some(2),
            )
            .expect("retire first segment");
        assert_eq!(variant.segment_byte_offset(0), None);
        assert_eq!(
            variant.header_byte_range().expect("retained header").start,
            32
        );
        coord.set_position(variant.segment_byte_offset(4).expect("retained position"));
        let reader = Arc::new(AtomicU32::new(4));
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut track = HlsTrackState::new(coord.clone(), reader, rx, None);
        track.reader_variant = 1;
        variant.rebuild(&ctx, 4);
        track
            .reconcile(&mut Context::from_waker(&noop_waker()))
            .expect("changed variant");
        let commands = coord.dispatch_active(&ctx, 1);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].url().path(), "/seg1.m4s");
        track.refresh = LiveRefresh::new(vec![], master, keys, &[live_manifest(2, 60, false)]);
        track
            .reconcile(&mut Context::from_waker(&noop_waker()))
            .expect("delayed refresh");
        coord.cancel.cancel();
        assert!(
            track
                .reconcile(&mut Context::from_waker(&noop_waker()))
                .is_none()
        );
        assert!(track.refresh.is_none());
    }
}
