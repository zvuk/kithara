use std::ops::Range;

use kithara_bufpool::HasPool;
use kithara_net::NetError;
use kithara_stream::{SourceError, SourcePhase, StreamError, needs_exact_byte_sizes};

use crate::{error::HlsError, segment::PlannedFetch, variant::HlsVariant};

/// The terminal error a failed slot hands its reader: the typed fetch cause —
/// a refusal's HTTP status and `Retry-After` — where one settled, and the
/// untyped absence where none did.
fn terminal_error(cause: Option<NetError>) -> StreamError {
    StreamError::Source(cause.map_or_else(
        || SourceError::from(HlsError::SegmentUnavailable),
        SourceError::Net,
    ))
}

pub(in crate::variant) enum RangeGate {
    Eof,
    Metadata(SourcePhase),
    Pending,
    Ready,
}

/// Clamped end for a published byte range under seek-alias / EOF rules.
fn clamp_published_range_end(
    range_end: u64,
    total: u64,
    uses_seek_alias: bool,
    clamp_alias_to_eof: bool,
) -> u64 {
    if total > 0 && (!uses_seek_alias || clamp_alias_to_eof) {
        range_end.min(total)
    } else {
        range_end
    }
}

/// Local byte slice of `cursor..end` inside `[span_start, span_end)`, plus the advanced cursor.
fn coverage_slice(cursor: u64, end: u64, span_start: u64, span_end: u64) -> (Range<u64>, u64) {
    let slice_end = end.min(span_end);
    ((cursor - span_start)..(slice_end - span_start), slice_end)
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Reads the membership mirror rather than the queue lock, since this runs on the produce core
    /// inside `phase_at`, where a blocking lock would spin into `sched_yield` under planner
    /// contention in a real-time context.
    pub(in crate::variant) fn fetch_is_planned(&self, planned: PlannedFetch) -> bool {
        self.flow.queue.planned(planned)
    }

    fn init_has_demand(&self) -> bool {
        self.init_downloading() || self.fetch_is_planned(PlannedFetch::Init)
    }

    pub(crate) fn phase_at(&self, range: Range<u64>) -> SourcePhase {
        self.phase_at_with(range, || {})
    }

    fn phase_at_with(&self, range: Range<u64>, after_eof: impl FnOnce()) -> SourcePhase {
        match self.range_gate_with(&range, after_eof) {
            Some(RangeGate::Eof) => SourcePhase::Eof,
            Some(RangeGate::Metadata(phase)) => phase,
            Some(RangeGate::Ready) => SourcePhase::Ready,
            Some(RangeGate::Pending) => self.range_wait_phase(&range),
            None => SourcePhase::WaitingDemand,
        }
    }

    /// Seek-alias flag and whether an alias range may clamp to a known EOF total.
    fn published_alias_clamp(&self, range_start: u64) -> (bool, bool) {
        let uses_seek_alias = self.seek_alias_at(range_start).is_some();
        let clamp_alias_to_eof = uses_seek_alias
            && !needs_exact_byte_sizes(self.profile.codec, self.profile.container)
            && self.eof_ready();
        (uses_seek_alias, clamp_alias_to_eof)
    }

    pub(in crate::variant) fn range_gate(&self, range: &Range<u64>) -> Option<RangeGate> {
        self.range_gate_with(range, || {})
    }

    fn range_gate_with(&self, range: &Range<u64>, after_eof: impl FnOnce()) -> Option<RangeGate> {
        self.layout.try_published(|| {
            let uses_seek_alias = self.seek_alias_at(range.start).is_some();
            let total = self.total_bytes();
            let eof = !uses_seek_alias && self.eof_at_published(range.start, total);
            after_eof();
            if eof {
                return Some(RangeGate::Eof);
            }
            if let Some(phase) = self.exact_seek_metadata_phase() {
                return Some(RangeGate::Metadata(phase));
            }
            if let Some(phase) = self.exact_byte_metadata_phase() {
                return Some(RangeGate::Metadata(phase));
            }
            Some(if self.range_ready_published_with(range, || {}) {
                RangeGate::Ready
            } else {
                RangeGate::Pending
            })
        })
    }

    /// The terminal error covering `range`, once one settled: the typed fetch
    /// cause a refused request left on its slot — so an HTTP 401/403
    /// classifies at the loader instead of arriving as an untyped absence —
    /// or the untyped absence where a live tail or an unpublished init
    /// settled without one.
    pub(in crate::variant) fn range_failure(&self, range: &Range<u64>) -> Option<StreamError> {
        self.layout
            .try_published(|| self.range_failure_published(range))
    }

    fn range_failure_published(&self, range: &Range<u64>) -> Option<StreamError> {
        if self.layout.live_failed() && range.start >= self.total_bytes() {
            return Some(terminal_error(None));
        }
        if self.init_prefix_is_unsized() && self.init_failed() {
            return Some(terminal_error(self.init_fetch_cause()));
        }
        let total = self.total_bytes();
        let uses_seek_alias = self.seek_alias_at(range.start).is_some();
        let end = if !uses_seek_alias && total > 0 {
            range.end.min(total)
        } else {
            range.end
        };
        let mut cursor = range.start;
        if let Some(init_range) = self.init_descriptor_at(cursor) {
            if self.init_failed() {
                return Some(terminal_error(self.init_fetch_cause()));
            }
            cursor = init_range.end;
        }
        while cursor < end {
            let Some((seg_idx, seg_off, seg_size)) = self.find_at_offset(cursor) else {
                let catalogue = self.segments();
                let before_first = !self.init_prefix_is_unsized()
                    && catalogue.first_segment() > 0
                    && catalogue
                        .segment_byte_offset(catalogue.first_segment())
                        .is_some_and(|start| cursor < start);
                return before_first.then(|| terminal_error(None));
            };
            if self.segment_failed(seg_idx) {
                return Some(terminal_error(self.segment_fetch_cause(seg_idx)));
            }
            cursor = (seg_off + seg_size).max(cursor + 1);
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn range_ready(&self, range: &Range<u64>) -> bool {
        self.range_ready_with(range, || {})
    }

    /// Walks `[start, end)` over init and segments; `on_missing` sees each piece whose bytes are
    /// absent and returns whether to keep walking. Returns `true` only when the walk reaches `end`.
    fn walk_published(
        &self,
        start: u64,
        end: u64,
        mut on_missing: impl FnMut(PlannedFetch) -> bool,
    ) -> bool {
        let mut cursor = start;
        while let Some(init_range) = self.init_descriptor_at(cursor) {
            if cursor >= init_range.end {
                break;
            }
            let (local, slice_end) = coverage_slice(cursor, end, init_range.start, init_range.end);
            if !self.init_contains(local) && !on_missing(PlannedFetch::Init) {
                return false;
            }
            cursor = slice_end;
            if cursor >= end {
                return true;
            }
        }
        while cursor < end {
            let Some((seg_idx, seg_off, seg_size)) = self.find_at_offset(cursor) else {
                return false;
            };
            let (local, slice_end) = coverage_slice(cursor, end, seg_off, seg_off + seg_size);
            if !self.segment_contains(seg_idx, local) && !on_missing(PlannedFetch::Segment(seg_idx))
            {
                return false;
            }
            cursor = slice_end;
        }
        true
    }

    /// Treats an incomplete total as only a lower bound: treating it as EOF would admit a
    /// zero-width ready range before an unsized segment arrives.
    fn range_ready_published_with(&self, range: &Range<u64>, after_total: impl FnOnce()) -> bool {
        let total = self.total_bytes();
        after_total();
        let (uses_seek_alias, clamp_alias_to_eof) = self.published_alias_clamp(range.start);
        if !uses_seek_alias && total > 0 && range.start >= total && !self.eof_ready() {
            return false;
        }
        let end = clamp_published_range_end(range.end, total, uses_seek_alias, clamp_alias_to_eof);
        if range.start >= end {
            return true;
        }
        if self.init_prefix_is_unsized() {
            return false;
        }

        self.walk_published(range.start, end, |_| false)
    }

    #[cfg(test)]
    fn range_ready_with(&self, range: &Range<u64>, after_total: impl FnOnce()) -> bool {
        self.layout
            .try_published(|| Some(self.range_ready_published_with(range, after_total)))
            .unwrap_or(false)
    }

    fn range_wait_phase(&self, range: &Range<u64>) -> SourcePhase {
        self.range_wait_phase_with(range, |_| {})
    }

    fn range_wait_phase_published(
        &self,
        range: &Range<u64>,
        mut on_demand: impl FnMut(PlannedFetch),
    ) -> SourcePhase {
        let total = self.total_bytes();
        let (uses_seek_alias, clamp_alias_to_eof) = self.published_alias_clamp(range.start);
        if !uses_seek_alias && total > 0 && range.start >= total && !self.sizes_complete() {
            let head = self.download_head();
            return if self.segment_has_demand(head) {
                on_demand(PlannedFetch::Segment(head));
                SourcePhase::WaitingDemand
            } else {
                SourcePhase::Waiting
            };
        }

        let end = clamp_published_range_end(range.end, total, uses_seek_alias, clamp_alias_to_eof);
        if range.start >= end {
            return SourcePhase::Waiting;
        }
        if self.init_prefix_is_unsized() {
            return if self.init_has_demand() {
                on_demand(PlannedFetch::Init);
                SourcePhase::WaitingDemand
            } else {
                SourcePhase::Waiting
            };
        }
        let mut waiting_on_demand = false;
        let walked = self.walk_published(range.start, end, |fetch| {
            let demanded = match fetch {
                PlannedFetch::Init => self.init_has_demand(),
                PlannedFetch::Segment(seg_idx) => self.segment_has_demand(seg_idx),
            };
            if demanded {
                on_demand(fetch);
                waiting_on_demand = true;
            }
            demanded
        });
        if walked && waiting_on_demand {
            SourcePhase::WaitingDemand
        } else {
            SourcePhase::Waiting
        }
    }

    /// Wait phase of `range`; `on_demand` sees every planned or in-flight
    /// fetch the range still needs bytes from. The query itself is pure —
    /// only the wait filing in `wait_range` passes a writing visitor.
    pub(in crate::variant) fn range_wait_phase_with(
        &self,
        range: &Range<u64>,
        on_demand: impl FnMut(PlannedFetch),
    ) -> SourcePhase {
        self.layout
            .try_published(|| Some(self.range_wait_phase_published(range, on_demand)))
            .unwrap_or(SourcePhase::WaitingDemand)
    }

    delegate::delegate! {
        to self {
            #[cfg(test)]
            #[call(phase_at_with)]
            pub(crate) fn phase_at_after_eof(
                &self,
                range: Range<u64>,
                after_eof: impl FnOnce(),
            ) -> SourcePhase;
            #[cfg(test)]
            #[call(range_ready_with)]
            pub(crate) fn range_ready_after_total(
                &self,
                range: &Range<u64>,
                after_total: impl FnOnce(),
            ) -> bool;
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{clamp_published_range_end, coverage_slice};

    #[kithara::test]
    fn clamp_published_range_end_respects_alias_and_total() {
        assert_eq!(clamp_published_range_end(100, 50, false, false), 50);
        assert_eq!(clamp_published_range_end(100, 50, true, false), 100);
        assert_eq!(clamp_published_range_end(100, 50, true, true), 50);
        assert_eq!(clamp_published_range_end(100, 0, false, false), 100);
    }

    #[kithara::test]
    fn coverage_slice_maps_cursor_into_span_locals() {
        assert_eq!(coverage_slice(10, 40, 0, 25), (10..25, 25));
        assert_eq!(coverage_slice(30, 40, 20, 50), (10..20, 40));
    }
}
