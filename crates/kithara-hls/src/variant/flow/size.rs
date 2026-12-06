use kithara_bufpool::HasPool;
use kithara_stream::{SourcePhase, needs_exact_byte_sizes};
use tracing::trace;

use super::probe::SizeDemand;
use crate::{
    segment::{PlannedFetch, SegmentContent},
    variant::HlsVariant,
};

#[derive(Clone, Copy)]
pub(in crate::variant) struct ExactSeekDemand {
    pub(in crate::variant) segment: u32,
    pub(in crate::variant) anchor: u64,
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Media-and-init completeness. [`Self::sizes_complete`] is a MEDIA-only
    /// proxy (it ignores the `EXT-X-MAP` init); the exact-byte offset table
    /// seeds from the init size, so a non-exact init shifts every segment
    /// offset once it commits. Exact-byte seek short-circuits must fold the
    /// init in or a seek before the init resolves can skip the
    /// `SizeDemand::Init` request and land on stale bytes once the init
    /// commit shifts offsets.
    fn all_sizes_complete(&self) -> bool {
        self.layout
            .try_published(|| Some(self.metadata_complete()))
            .unwrap_or(false)
    }

    fn metadata_complete(&self) -> bool {
        self.sizes_complete() && self.exact_init_complete()
    }

    /// RT-reachable: a lock-free, alloc-free store of the none sentinel.
    pub(in crate::variant) fn clear_exact_byte_seek(&self) {
        self.seek.exact_byte_seek.store(None);
    }

    pub(in crate::variant) fn clear_exact_seek(&self) {
        self.seek.exact_seek.clear();
    }

    /// Keeps the demand live until the reader moves, since a committed body may revise an
    /// already-exact prefix size and every metadata poll must be able to refresh this projection
    /// before the first byte is consumed.
    pub(in crate::variant) fn complete_exact_seek_if_ready(&self) {
        let Some(entry) = self.seek.exact_seek.load() else {
            return;
        };
        let demand = ExactSeekDemand {
            segment: entry.segment,
            anchor: entry.anchor,
        };
        let Some(exact_anchor) = self.layout.try_published(|| {
            self.exact_prefix_complete_now(demand.segment)
                .then(|| self.segment_byte_offset(demand.segment))
                .flatten()
        }) else {
            return;
        };
        self.resolve_seek_alias(demand, exact_anchor);
    }

    fn enqueue_body_fetch_for_size(&self, demand: SizeDemand) {
        let planned = match demand {
            SizeDemand::Init => PlannedFetch::Init,
            SizeDemand::Segment(idx) => PlannedFetch::Segment(idx),
        };
        let mut queue = self.flow.queue.lock();
        if !queue.contains(&planned) {
            queue.push_front(planned);
        }
    }

    pub(in crate::variant) fn exact_byte_metadata_phase(&self) -> Option<SourcePhase> {
        let byte = self.seek.exact_byte_seek.load()?;
        if self.exact_byte_position_ready(byte) {
            self.clear_exact_byte_seek();
            return None;
        }
        self.request_exact_prefix_for_byte(byte);
        Some(SourcePhase::WaitingDemand)
    }

    fn exact_byte_position_ready(&self, byte: u64) -> bool {
        self.layout
            .try_published(|| {
                let ready = if self.range_has_failed(&(byte..byte.saturating_add(1))) {
                    true
                } else if self.init_descriptor_at(byte).is_some() {
                    self.exact_init_complete()
                } else if self.sizes_complete() && self.exact_init_complete() {
                    true
                } else {
                    self.find_at_offset(byte)
                        .is_some_and(|(segment, seg_start, _)| {
                            if byte == seg_start {
                                self.exact_prefix_before_complete_now(segment)
                            } else {
                                self.exact_prefix_complete_now(segment)
                            }
                        })
                };
                Some(ready)
            })
            .unwrap_or(false)
    }

    fn exact_init_complete(&self) -> bool {
        self.resources
            .init
            .as_ref()
            .is_none_or(|init| init.size().is_exact())
    }

    fn exact_prefix_before_complete_now(&self, segment: u32) -> bool {
        if !self.exact_init_complete() {
            return false;
        }
        let catalogue = self.segments();
        if catalogue.is_empty() {
            return false;
        }
        let Ok(end) = usize::try_from(segment.min(catalogue.segment_end())) else {
            return false;
        };
        catalogue
            .segment_range(catalogue.first_segment() as usize..end)
            .is_some_and(|prefix| prefix.iter().all(|segment| segment.size().is_exact()))
    }

    fn exact_prefix_complete_now(&self, segment: u32) -> bool {
        self.exact_prefix_before_complete_now(segment.saturating_add(1))
    }

    pub(in crate::variant) fn exact_seek_metadata_phase(&self) -> Option<SourcePhase> {
        self.seek.exact_seek.load()?;
        self.complete_exact_seek_if_ready();
        let entry = self.seek.exact_seek.load()?;
        let demand = ExactSeekDemand {
            segment: entry.segment,
            anchor: entry.anchor,
        };
        if self.exact_seek_projection_ready(demand) {
            return None;
        }
        self.request_exact_prefix_through(demand.segment);
        Some(SourcePhase::WaitingDemand)
    }

    fn exact_seek_projection_ready(&self, demand: ExactSeekDemand) -> bool {
        self.layout
            .try_published(|| {
                let exact_anchor = self
                    .exact_prefix_complete_now(demand.segment)
                    .then(|| self.segment_byte_offset(demand.segment))
                    .flatten()?;
                Some(self.resolved_seek_anchor(demand.anchor) == Some(exact_anchor))
            })
            .unwrap_or(false)
    }

    fn request_exact_prefix_before(&self, segment: u32) {
        if !self.exact_init_complete() {
            self.request_exact_size(SizeDemand::Init);
        }
        let catalogue = self.segments();
        let end = segment.min(catalogue.segment_end());
        for idx in (catalogue.first_segment()..end).filter(|idx| {
            catalogue
                .segment(*idx as usize)
                .is_some_and(|segment| !segment.size().is_exact())
        }) {
            self.request_exact_size(SizeDemand::Segment(idx));
        }
    }

    fn request_exact_prefix_for_byte(&self, byte: u64) {
        if self.init_descriptor_at(byte).is_some() {
            if !self.exact_init_complete() {
                self.request_exact_size(SizeDemand::Init);
            }
            return;
        }
        if let Some((segment, seg_start, _)) = self.find_at_offset(byte) {
            if byte == seg_start {
                self.request_exact_prefix_before(segment);
            } else {
                self.request_exact_prefix_through(segment);
            }
            return;
        }
        let last = self.segment_end().saturating_sub(1);
        if last > 0 || !self.segments().is_empty() {
            self.request_exact_prefix_through(last);
        }
    }

    fn request_exact_prefix_through(&self, segment: u32) {
        self.request_exact_prefix_before(segment.saturating_add(1));
    }

    fn request_exact_size(&self, demand: SizeDemand) {
        let catalogue = self.segments();
        let segment = match demand {
            SizeDemand::Init => self.resources.init.as_ref(),
            SizeDemand::Segment(index) => catalogue.segment(index as usize).map(AsRef::as_ref),
        };
        let Some(segment) = segment.filter(|segment| !segment.size().is_exact()) else {
            return;
        };
        let probe_allowed = matches!(segment.content(), SegmentContent::Plain);
        trace!(
            variant = self.variant,
            demand = ?demand,
            probe_allowed,
            "request exact size"
        );
        if probe_allowed {
            self.enqueue_size_demand(demand);
        } else {
            self.enqueue_body_fetch_for_size(demand);
        }
    }

    pub(in crate::variant) fn set_exact_byte_seek_demand(&self, byte: u64) {
        if !needs_exact_byte_sizes(self.profile.codec, self.profile.container)
            || self.all_sizes_complete()
        {
            self.clear_exact_byte_seek();
            return;
        }
        trace!(
            variant = self.variant,
            byte, "register exact byte seek demand"
        );
        self.seek.exact_byte_seek.store(Some(byte));
        self.request_exact_prefix_for_byte(byte);
    }

    /// Skips registering an exact-size demand when the container resolves ranges by segment index,
    /// or every served size and the init are already exact, avoiding an unnecessary O(prefix)
    /// re-scan.
    pub(in crate::variant) fn set_exact_seek_demand_locked(&self, anchor: u64, segment: u32) {
        if !needs_exact_byte_sizes(self.profile.codec, self.profile.container)
            || self.metadata_complete()
        {
            self.clear_exact_seek();
            return;
        }
        if self
            .seek
            .exact_seek
            .load()
            .is_some_and(|demand| demand.segment == segment)
        {
            self.request_exact_prefix_through(segment);
            self.complete_exact_seek_if_ready();
            return;
        }
        trace!(
            variant = self.variant,
            segment, anchor, "register exact seek demand"
        );
        self.seek.exact_seek.set(segment, anchor);
        self.request_exact_prefix_through(segment);
        self.complete_exact_seek_if_ready();
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::CancelToken;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::variant::{
        VariantParts,
        tests::{make_placeholder_init, make_placeholder_seg, test_ctx},
    };

    #[kithara::test(tokio)]
    #[case::init(SizeDemand::Init, PlannedFetch::Init)]
    #[case::media(SizeDemand::Segment(2), PlannedFetch::Segment(2))]
    async fn a_size_request_resolved_before_enqueue_never_fetches_the_body(
        #[case] demand: SizeDemand,
        #[case] body: PlannedFetch,
    ) {
        let ctx = test_ctx(4);
        let variant = VariantParts {
            init: Some(make_placeholder_init(64, &ctx.scope)),
            segments: (0..3)
                .map(|index| make_placeholder_seg(index, 256, &ctx.scope))
                .collect(),
            codec: None,
            container: None,
        }
        .into_variant(0, &ctx, crate::variant::PlaylistTail::Complete);

        assert!(variant.size_probe_allowed(demand));
        assert!(variant.apply_resolved_size(demand, 100));
        assert!(!variant.size_probe_allowed(demand));
        variant.request_exact_size(demand);

        let mut commands = Vec::new();
        let mut remaining = 4;
        variant.dispatch_size_demands(&ctx, &mut commands, &mut remaining, &CancelToken::never());
        assert!(commands.is_empty(), "the resolved size needs no probe");
        assert!(
            !variant.fetch_is_planned(body),
            "a resolved metadata request must not become a body fetch"
        );
    }
}
