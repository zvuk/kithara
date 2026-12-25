use std::ops::{ControlFlow, Range};

use kithara_bufpool::HasPool;
use kithara_net::NetError;
use kithara_stream::{SourceError, SourcePhase, StreamError, needs_exact_byte_sizes};

use crate::{
    error::HlsError,
    segment::PlannedFetch,
    variant::{HlsVariant, map::offsets::Published},
};

/// The terminal error a failed slot hands its reader.
/// Returns the typed fetch cause (HTTP status and `Retry-After`), or an untyped absence.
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

enum WalkEnd {
    Covered,
    Stopped,
    Unmapped(u64),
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
    fn chunk_present(&self, fetch: PlannedFetch, local: Range<u64>) -> bool {
        match fetch {
            PlannedFetch::Init => self.init_contains(local),
            PlannedFetch::Segment(seg_idx) => self.segment_contains(seg_idx, local),
        }
    }

    /// Reads the membership mirror instead of the queue lock.
    /// Runs inside `phase_at` on the produce core, where blocking locks spin into `sched_yield`.
    pub(in crate::variant) fn fetch_is_planned(&self, planned: PlannedFetch) -> bool {
        self.flow.queue.planned(planned)
    }

    fn init_has_demand(&self) -> bool {
        self.fetch_is_planned(PlannedFetch::Init) || self.init_downloading()
    }

    pub(crate) fn phase_at(&self, range: Range<u64>) -> SourcePhase {
        match self.range_gate(&range) {
            Some(RangeGate::Eof) => SourcePhase::Eof,
            Some(RangeGate::Metadata(phase)) => phase,
            Some(RangeGate::Ready) => SourcePhase::Ready,
            Some(RangeGate::Pending) => self.range_wait_phase(&range),
            None => SourcePhase::WaitingDemand,
        }
    }

    /// Seek-alias flag and whether an alias range can clamp to a known EOF total.
    fn published_alias_clamp(&self, range_start: u64) -> (bool, bool) {
        let uses_seek_alias = self.seek_alias_at(range_start).is_some();
        let clamp_alias_to_eof = uses_seek_alias
            && !needs_exact_byte_sizes(self.profile.codec, self.profile.container)
            && self.eof_ready();
        (uses_seek_alias, clamp_alias_to_eof)
    }

    /// The terminal error covering `range`, once settled.
    /// Uses the typed fetch cause so HTTP 401/403 classifies instead of looking absent.
    /// Falls back to an untyped absence for live tails or unpublished inits.
    pub(in crate::variant) fn range_failure(&self, range: &Range<u64>) -> Option<StreamError> {
        self.layout
            .try_published(|published| self.range_failure_published(range, published))
    }

    fn range_failure_published(
        &self,
        range: &Range<u64>,
        _published: &Published,
    ) -> Option<StreamError> {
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
        if range.start >= end {
            return (self.init_descriptor_at(range.start).is_some() && self.init_failed())
                .then(|| terminal_error(self.init_fetch_cause()));
        }
        let mut failure = None;
        match self.walk_published(range.start, end, |fetch, _local| {
            let failed = match fetch {
                PlannedFetch::Init => self.init_failed(),
                PlannedFetch::Segment(seg_idx) => self.segment_failed(seg_idx),
            };
            if failed {
                failure = Some(terminal_error(match fetch {
                    PlannedFetch::Init => self.init_fetch_cause(),
                    PlannedFetch::Segment(seg_idx) => self.segment_fetch_cause(seg_idx),
                }));
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }) {
            WalkEnd::Stopped => failure,
            WalkEnd::Unmapped(cursor) => {
                let catalogue = self.segments();
                let before_first = !self.init_prefix_is_unsized()
                    && catalogue.first_segment() > 0
                    && catalogue
                        .segment_byte_offset(catalogue.first_segment())
                        .is_some_and(|start| cursor < start);
                before_first.then(|| terminal_error(None))
            }
            WalkEnd::Covered => None,
        }
    }

    pub(in crate::variant) fn range_gate(&self, range: &Range<u64>) -> Option<RangeGate> {
        self.layout.try_published(|published| {
            let uses_seek_alias = self.seek_alias_at(range.start).is_some();
            let total = self.total_bytes();
            let eof = !uses_seek_alias && self.eof_at_published(range.start, total, published);
            if eof {
                return Some(RangeGate::Eof);
            }
            if let Some(phase) = self.exact_seek_metadata_phase() {
                return Some(RangeGate::Metadata(phase));
            }
            if let Some(phase) = self.exact_byte_metadata_phase() {
                return Some(RangeGate::Metadata(phase));
            }
            Some(if self.range_ready_published(range, published) {
                RangeGate::Ready
            } else {
                RangeGate::Pending
            })
        })
    }

    /// Treats an incomplete total as only a lower bound: treating it as EOF would admit a
    /// zero-width ready range before an unsized segment arrives.
    fn range_ready_published(&self, range: &Range<u64>, _published: &Published) -> bool {
        let total = self.total_bytes();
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

        matches!(
            self.walk_published(range.start, end, |fetch, local| {
                if self.chunk_present(fetch, local) {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            }),
            WalkEnd::Covered
        )
    }

    fn range_wait_phase(&self, range: &Range<u64>) -> SourcePhase {
        self.range_wait_phase_with(range, |_| {})
    }

    fn range_wait_phase_published(
        &self,
        range: &Range<u64>,
        mut on_demand: impl FnMut(PlannedFetch),
        _published: &Published,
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
        let walked = self.walk_published(range.start, end, |fetch, local| {
            if self.chunk_present(fetch, local) {
                return ControlFlow::Continue(());
            }
            let demanded = match fetch {
                PlannedFetch::Init => self.init_has_demand(),
                PlannedFetch::Segment(seg_idx) => self.segment_has_demand(seg_idx),
            };
            if demanded {
                on_demand(fetch);
                waiting_on_demand = true;
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        });
        if matches!(walked, WalkEnd::Stopped | WalkEnd::Unmapped(_)) {
            SourcePhase::Waiting
        } else if waiting_on_demand {
            SourcePhase::WaitingDemand
        } else {
            SourcePhase::Ready
        }
    }

    /// Wait phase of `range`; `on_demand` sees every planned or in-flight
    /// fetch the range still needs bytes from. The query itself is pure -
    /// only the wait filing in `wait_range` passes a writing visitor.
    pub(in crate::variant) fn range_wait_phase_with(
        &self,
        range: &Range<u64>,
        on_demand: impl FnMut(PlannedFetch),
    ) -> SourcePhase {
        self.layout
            .try_published(|published| {
                Some(self.range_wait_phase_published(range, on_demand, published))
            })
            .unwrap_or(SourcePhase::WaitingDemand)
    }

    /// Walks `[start, end)` over published init and segments.
    /// `visit` sees each overlapping piece and can stop the walk.
    fn walk_published(
        &self,
        start: u64,
        end: u64,
        mut visit: impl FnMut(PlannedFetch, Range<u64>) -> ControlFlow<()>,
    ) -> WalkEnd {
        if start >= end {
            return WalkEnd::Covered;
        }
        let mut cursor = start;
        while let Some(init_range) = self.init_descriptor_at(cursor) {
            if cursor >= init_range.end {
                break;
            }
            let (local, slice_end) = coverage_slice(cursor, end, init_range.start, init_range.end);
            if visit(PlannedFetch::Init, local).is_break() {
                return WalkEnd::Stopped;
            }
            cursor = slice_end;
            if cursor >= end {
                return WalkEnd::Covered;
            }
        }
        while cursor < end {
            let Some((seg_idx, seg_off, seg_size)) = self.find_at_offset(cursor) else {
                return WalkEnd::Unmapped(cursor);
            };
            let (local, slice_end) = coverage_slice(cursor, end, seg_off, seg_off + seg_size);
            if visit(PlannedFetch::Segment(seg_idx), local).is_break() {
                return WalkEnd::Stopped;
            }
            cursor = slice_end;
        }
        WalkEnd::Covered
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
