use std::sync::atomic::Ordering;

use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;
use kithara_stream::{SourceSeekAnchor, StreamError, StreamResult, needs_exact_byte_sizes};
use kithara_test_utils::kithara;

use super::{seqlock::AliasSnapshot, size::ExactSeekDemand};
use crate::{HlsError, variant::HlsVariant};

#[derive(Clone, Copy)]
pub(crate) struct ResolvedSeekProjection {
    demand_generation: Option<u64>,
    alias_generation: u64,
    exact_anchor: u64,
}

impl ResolvedSeekProjection {
    pub(crate) const fn exact_anchor(self) -> u64 {
        self.exact_anchor
    }
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Called from `reset_layout_to_full_range` inside the Layout write
    /// lock: the tail retires atomically with the byte-space re-mint, so a
    /// settle can never park behind a tail whose space is already gone.
    pub(in crate::variant) fn clear_segment_aware_seek_tail(&self) {
        self.seek
            .segment_aware_tail
            .store(Self::NO_SEEK_TAIL, Ordering::Release);
    }

    /// Resolve the target and publish seek demand without changing the peer's fetch plan.
    pub(crate) fn prepare_seek_time_anchor(
        &self,
        position: Duration,
    ) -> StreamResult<Option<SourceSeekAnchor>> {
        let anchor = self
            .layout
            .with_metadata_update(|| self.prepare_seek_time_anchor_locked(position))?;
        self.complete_exact_seek_if_ready();
        Ok(anchor)
    }

    fn prepare_seek_time_anchor_locked(
        &self,
        position: Duration,
    ) -> StreamResult<Option<SourceSeekAnchor>> {
        let variant = self.variant;
        let Some((seg_idx_u32, segment_start, segment_end)) = self.seek_point_at_time(position)
        else {
            return Err(StreamError::Source(
                HlsError::SegmentNotFound(format!(
                    "seek point not found: variant={variant} target_ms={}",
                    position.as_millis()
                ))
                .into(),
            ));
        };
        let byte_offset = self.segment_byte_offset(seg_idx_u32).ok_or_else(|| {
            StreamError::Source(
                HlsError::SegmentNotFound(format!(
                    "seek offset not found: variant={variant} segment={seg_idx_u32}"
                ))
                .into(),
            )
        })?;
        let fetch_start = self.seek_readahead_start_segment(seg_idx_u32);
        let prefetch_anchor = self.segment_byte_offset(fetch_start).ok_or_else(|| {
            StreamError::Source(
                HlsError::SegmentNotFound(format!(
                    "seek prefetch offset not found: variant={variant} segment={fetch_start}"
                ))
                .into(),
            )
        })?;
        let anchor = SourceSeekAnchor::builder()
            .byte_offset(byte_offset)
            .segment_start(segment_start)
            .segment_end(segment_end)
            .segment_index(seg_idx_u32)
            .variant_index(variant)
            .build();
        self.set_prefetch_anchor(prefetch_anchor);
        self.set_seek_alias(byte_offset, seg_idx_u32);
        self.set_segment_aware_seek_tail(fetch_start);
        self.set_exact_seek_demand_locked(byte_offset, seg_idx_u32);
        self.flow.reader.clear_wait();
        Ok(Some(anchor))
    }

    /// Reset variant to a "fresh" single-variant layout: `byte_shift = 0`,
    /// `served_from = first_segment`, `served_until = segment_end`. Called from
    /// [`HlsCoord::reset_for_seek`] so a random seek collapses the
    /// cross-variant byte continuity layering — variants archived from
    /// earlier auto-switches no longer co-serve the byte address space,
    /// and the (single) active variant addresses its segments by their
    /// natural offsets. Subsequent ABR commits at boundary will re-build
    /// the layering as usual.
    pub(crate) fn reset_to_full_range(&self) {
        self.clear_seek_alias();
        self.clear_exact_seek();
        self.clear_exact_byte_seek();
        self.reset_layout_to_full_range();
    }

    /// Off-RT, lock-free store of the resolved exact anchor onto the matching base, tagged with the
    /// base generation so a stale resolver cannot attach to a newer alias.
    pub(in crate::variant) fn resolve_seek_alias(
        &self,
        demand: ExactSeekDemand,
        exact_anchor: u64,
    ) {
        self.seek
            .alias
            .resolve(demand.segment, demand.anchor, exact_anchor);
    }

    pub(crate) fn resolved_seek_anchor(&self, anchor: u64) -> Option<u64> {
        self.seek
            .alias
            .load()
            .filter(|alias| alias.anchor == anchor)
            .and_then(|alias| alias.exact_anchor)
    }

    pub(crate) fn resolved_seek_projection(&self, anchor: u64) -> Option<ResolvedSeekProjection> {
        let alias = self
            .seek
            .alias
            .load()
            .filter(|alias| alias.anchor == anchor)?;
        let demand_generation = self
            .seek
            .exact_seek
            .load()
            .filter(|demand| demand.segment == alias.segment && demand.anchor == alias.anchor)
            .map(|demand| demand.generation);
        Some(ResolvedSeekProjection {
            demand_generation,
            alias_generation: alias.generation,
            exact_anchor: alias.exact_anchor?,
        })
    }

    pub(crate) fn retire_seek_projection(&self, projection: ResolvedSeekProjection) {
        if !self
            .seek
            .alias
            .clear_if_generation(projection.alias_generation)
        {
            return;
        }
        if let Some(generation) = projection.demand_generation {
            let _ = self.seek.exact_seek.clear_if_generation(generation);
        }
    }

    /// RT-reachable lock-free clear; a concurrent retirement rebase preserves the absent state.
    pub(crate) fn retire_seek_projection_if_moved(&self, pos: u64) {
        if self.seek.alias.load().is_some_and(|alias| {
            !alias.covers_position(pos)
                && (needs_exact_byte_sizes(self.profile.codec, self.profile.container)
                    || pos < alias.anchor)
        }) {
            self.seek.alias.clear();
            self.clear_exact_seek();
        }
    }

    pub(in crate::variant) fn seek_alias_at(&self, byte: u64) -> Option<(u32, u64, u64)> {
        let alias = self.seek.alias.load()?;
        if byte < alias.anchor {
            return None;
        }
        if !needs_exact_byte_sizes(self.profile.codec, self.profile.container) {
            return self.segment_aware_seek_alias_at(alias, byte);
        }
        let size = self.segment_size(alias.segment as usize)?;
        let end = alias.anchor.saturating_add(size);
        (byte < end).then_some((alias.segment, alias.anchor, size))
    }

    pub(crate) fn seek_readahead_start_segment(&self, target_segment: u32) -> u32 {
        if needs_exact_byte_sizes(self.profile.codec, self.profile.container) {
            target_segment
        } else {
            target_segment.saturating_sub(1)
        }
        .max(self.catalogue().first_segment())
    }

    #[kithara::probe(byte, alias_segment = alias.segment)]
    fn segment_aware_seek_alias_at(
        &self,
        alias: AliasSnapshot,
        byte: u64,
    ) -> Option<(u32, u64, u64)> {
        let catalogue = self.catalogue();
        let local_start = alias.segment.checked_sub(catalogue.first_segment())? as usize;
        let mut offset = alias.anchor;
        for (idx, segment) in catalogue.entries().skip(local_start) {
            let size = segment.len();
            let end = offset.saturating_add(size);
            if byte < end {
                let idx = u32::try_from(idx).ok()?;
                return Some((idx, offset, size));
            }
            offset = end;
        }
        None
    }

    pub(in crate::variant) fn segment_aware_seek_tail_complete(&self) -> bool {
        if needs_exact_byte_sizes(self.profile.codec, self.profile.container) {
            return false;
        }
        let start = self.seek.segment_aware_tail.load(Ordering::Acquire);
        if start == Self::NO_SEEK_TAIL {
            return false;
        }
        let start = start as usize;
        let catalogue = self.catalogue();
        let Some(tail) = catalogue.segment_tail(start) else {
            return false;
        };
        !tail.is_empty() && tail.iter().all(|segment| segment.size().is_exact())
    }

    pub(in crate::variant) fn set_segment_aware_seek_tail(&self, segment: u32) {
        if !needs_exact_byte_sizes(self.profile.codec, self.profile.container) {
            self.seek
                .segment_aware_tail
                .store(segment, Ordering::Release);
        }
    }

    delegate::delegate! {
        to self.seek.alias {
            #[call(clear)]
            pub(in crate::variant) fn clear_seek_alias(&self);
            #[call(set)]
            pub(in crate::variant) fn set_seek_alias(&self, anchor: u64, segment: u32);
        }
        to self {
            /// Seek reset is layout-only. Active body fetches stay live: segment-aware
            /// decoders re-resolve media ranges by segment index, and canceling the
            /// in-flight target segment would put a streaming seek behind tail prefetch.
            #[call(reset_layout_to_full_range)]
            pub(crate) fn reset_for_seek(&self);
            #[expr($.and_then(|idx| u32::try_from(idx).ok()))]
            #[call(index_at_time)]
            pub(crate) fn segment_index_at_time(&self, t: Duration) -> Option<u32>;
        }
    }
}
