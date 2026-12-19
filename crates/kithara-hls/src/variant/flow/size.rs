use std::task::Poll;

use kithara_bufpool::HasPool;
use kithara_stream::{SourcePhase, needs_exact_byte_sizes};
use tracing::trace;

use super::probe::SizeDemand;
use crate::{
    segment::{PlannedFetch, SegmentContent},
    variant::HlsVariant,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExactByteDemand {
    Init,
    PrefixBefore(u32),
}

#[derive(Clone, Copy)]
pub(in crate::variant) struct ExactSeekDemand {
    pub(in crate::variant) segment: u32,
    pub(in crate::variant) anchor: u64,
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// RT-reachable: a lock-free, alloc-free store of the none sentinel.
    pub(in crate::variant) fn clear_exact_byte_seek(&self) {
        self.seek.exact_byte_seek.store(None);
    }

    pub(in crate::variant) fn clear_exact_seek(&self) {
        self.seek.exact_seek.clear();
    }

    /// Keeps the demand live until the reader moves.
    /// A committed body can revise an exact prefix size, so polls must refresh before consumption.
    pub(in crate::variant) fn complete_exact_seek_if_ready(&self) {
        let Some(entry) = self.seek.exact_seek.load() else {
            return;
        };
        let demand = ExactSeekDemand {
            segment: entry.segment,
            anchor: entry.anchor,
        };
        let Some(exact_anchor) = self.layout.try_published(|_| {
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

    fn exact_byte_demand_published(&self, byte: u64) -> Option<ExactByteDemand> {
        if self
            .range_failure(&(byte..byte.saturating_add(1)))
            .is_some()
        {
            return None;
        }
        if self.init_descriptor_at(byte).is_some() {
            return (!self.exact_init_complete()).then_some(ExactByteDemand::Init);
        }
        if self.metadata_complete() {
            return None;
        }
        if let Some((segment, seg_start, _)) = self
            .seek_alias_at(byte)
            .or_else(|| self.layout.find_at_offset(byte))
        {
            let local = byte.saturating_sub(seg_start);
            let in_segment_proven =
                byte == seg_start || self.plain_segment_contains_byte(segment, local);
            return if in_segment_proven {
                (!self.exact_prefix_before_complete_now(segment))
                    .then_some(ExactByteDemand::PrefixBefore(segment))
            } else {
                let through = segment.saturating_add(1);
                (!self.exact_prefix_before_complete_now(through))
                    .then_some(ExactByteDemand::PrefixBefore(through))
            };
        }
        let catalogue = self.segments();
        if catalogue.is_empty() {
            return (!self.exact_init_complete()).then_some(ExactByteDemand::Init);
        }
        Some(ExactByteDemand::PrefixBefore(catalogue.segment_end()))
    }

    pub(in crate::variant) fn exact_byte_metadata_phase(&self) -> Option<SourcePhase> {
        let byte = self.seek.exact_byte_seek.load()?;
        match self.poll_exact_byte_demand(byte) {
            Poll::Ready(None) => {
                let _ = self.seek.exact_byte_seek.clear_if(byte);
                None
            }
            Poll::Ready(Some(demand)) => {
                self.request_exact_prefix(demand);
                Some(SourcePhase::WaitingDemand)
            }
            Poll::Pending => Some(SourcePhase::WaitingDemand),
        }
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
            .try_published(|_| {
                let exact_anchor = self
                    .exact_prefix_complete_now(demand.segment)
                    .then(|| self.segment_byte_offset(demand.segment))
                    .flatten()?;
                Some(self.resolved_seek_anchor(demand.anchor) == Some(exact_anchor))
            })
            .unwrap_or(false)
    }

    /// Media-and-init completeness.
    /// [`Self::sizes_complete`] ignores the `EXT-X-MAP` init, whose size seeds the offset table.
    /// Non-exact inits shift every segment offset after commit.
    /// Seek short-circuits must fold in the init so they do not skip `SizeDemand::Init`.
    fn metadata_complete(&self) -> bool {
        self.sizes_complete() && self.exact_init_complete()
    }

    fn plain_segment_contains_byte(&self, segment: u32, local: u64) -> bool {
        let Some(next) = local.checked_add(1) else {
            return false;
        };
        self.segments()
            .segment(segment as usize)
            .is_some_and(|entry| {
                matches!(entry.content(), SegmentContent::Plain)
                    && entry.contains(&self.resources.scope, local..next)
            })
    }

    fn poll_exact_byte_demand(&self, byte: u64) -> Poll<Option<ExactByteDemand>> {
        self.layout
            .poll_published(|| self.exact_byte_demand_published(byte))
    }

    pub(in crate::variant) fn refresh_exact_byte_demand_published(&self) {
        let Some(byte) = self.seek.exact_byte_seek.load() else {
            return;
        };
        let demand = self
            .layout
            .published(|| self.exact_byte_demand_published(byte));
        match demand {
            None => {
                let _ = self.seek.exact_byte_seek.clear_if(byte);
            }
            Some(demand) => {
                if self.seek.exact_byte_seek.load() == Some(byte) {
                    self.request_exact_prefix(demand);
                }
            }
        }
    }

    fn request_exact_prefix(&self, demand: ExactByteDemand) {
        match demand {
            ExactByteDemand::Init => {
                if !self.exact_init_complete() {
                    self.request_exact_size(SizeDemand::Init);
                }
            }
            ExactByteDemand::PrefixBefore(segment) => self.request_exact_prefix_before(segment),
        }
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
        if !needs_exact_byte_sizes(self.profile.codec, self.profile.container) {
            self.clear_exact_byte_seek();
            return;
        }
        match self.poll_exact_byte_demand(byte) {
            Poll::Ready(None) => {
                self.clear_exact_byte_seek();
            }
            Poll::Ready(Some(demand)) => {
                trace!(
                    variant = self.variant,
                    byte, "register exact byte seek demand"
                );
                self.seek.exact_byte_seek.store(Some(byte));
                self.request_exact_prefix(demand);
            }
            Poll::Pending => {
                trace!(
                    variant = self.variant,
                    byte, "defer exact byte seek demand during layout publication"
                );
                self.seek.exact_byte_seek.store(Some(byte));
            }
        }
    }

    /// Skips registering an exact-size demand when ranges resolve by segment index.
    /// Also skips when served sizes and init are exact, avoiding an O(prefix) re-scan.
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

    pub(in crate::variant) fn size_demand_is_active(&self, demand: SizeDemand) -> bool {
        let seek_active = self
            .seek
            .exact_seek
            .load()
            .is_some_and(|entry| match demand {
                SizeDemand::Init => true,
                SizeDemand::Segment(idx) => idx <= entry.segment,
            });
        if seek_active {
            return true;
        }
        let Some(byte) = self.seek.exact_byte_seek.load() else {
            return false;
        };
        self.layout
            .try_published(|_| match self.exact_byte_demand_published(byte) {
                None => Some(false),
                Some(ExactByteDemand::Init) => Some(matches!(demand, SizeDemand::Init)),
                Some(ExactByteDemand::PrefixBefore(segment)) => Some(match demand {
                    SizeDemand::Init => true,
                    SizeDemand::Segment(idx) => idx < segment,
                }),
            })
            .unwrap_or(true)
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

    #[kithara::test(tokio)]
    #[case::reader_clears_first(true)]
    #[case::peer_refreshes_first(false)]
    async fn stale_placeholder_probes_never_starve_waiting_body_fetch(
        #[case] reader_clears_first: bool,
    ) {
        use std::collections::BTreeMap;

        use kithara_platform::sync::Mutex;
        use kithara_stream::{AudioCodec, ContainerFormat};

        use crate::variant::io::dispatch::DispatchTokens;

        let ctx = test_ctx(4);
        let variant = VariantParts {
            init: None,
            segments: (0..10)
                .map(|index| make_placeholder_seg(index, 256, &ctx.scope))
                .collect(),
            codec: Some(AudioCodec::Pcm),
            container: Some(ContainerFormat::Wav),
        }
        .into_variant(0, &ctx, crate::variant::PlaylistTail::Complete);
        variant.rebuild(&ctx, 0);

        variant.flow.reader.note_wait(1025);
        variant.set_exact_byte_seek_demand(1024);
        assert!(variant.apply_resolved_size(SizeDemand::Segment(0), 1024));

        if reader_clears_first {
            assert!(variant.exact_byte_metadata_phase().is_none());
        }

        let lookahead = Mutex::new(BTreeMap::new());
        let tokens = DispatchTokens {
            metadata: CancelToken::never(),
            fetch: CancelToken::never(),
            lookahead: &lookahead,
        };
        let cmds = variant.dispatch_from(&ctx, 1, || 1024, None, false, tokens);
        assert_eq!(cmds.len(), 1, "budget=1 must dispatch one command");
        assert!(
            variant.segment_downloading(1),
            "waiting segment 1 body fetch must not be starved by stale placeholder probes"
        );
    }

    #[kithara::test(tokio)]
    async fn pruning_stale_size_demand_never_drops_replacement_seek_inflight_key() {
        use kithara_stream::{AudioCodec, ContainerFormat};

        let ctx = test_ctx(4);
        let variant = VariantParts {
            init: None,
            segments: (0..10)
                .map(|index| make_placeholder_seg(index, 256, &ctx.scope))
                .collect(),
            codec: Some(AudioCodec::Pcm),
            container: Some(ContainerFormat::Wav),
        }
        .into_variant(0, &ctx, crate::variant::PlaylistTail::Complete);

        variant.enqueue_size_demand(SizeDemand::Segment(1));
        assert!(variant.pop_next_active_size_demand().is_none());

        variant.set_exact_byte_seek_demand(512);
        let popped = variant.pop_next_active_size_demand();
        assert_eq!(popped, Some(SizeDemand::Segment(0)));
        let second = variant.pop_next_active_size_demand();
        assert_eq!(second, Some(SizeDemand::Segment(1)));
        variant.enqueue_size_demand(SizeDemand::Segment(1));
        assert!(
            variant.pop_next_active_size_demand().is_none(),
            "active replacement seek key must remain inflight without duplicate dispatch"
        );
    }
}
