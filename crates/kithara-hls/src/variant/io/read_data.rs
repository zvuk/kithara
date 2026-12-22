use std::{num::NonZeroUsize, ops::Range};

use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;
use kithara_storage::WaitOutcome;
use kithara_stream::{PendingReason, ReadOutcome, SourcePhase, StreamError, StreamResult};
use kithara_test_utils::kithara;
use tracing::trace;

use super::read::RangeGate;
use crate::{
    HlsError,
    segment::{PlannedFetch, Segment},
    variant::HlsVariant,
};

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// File the parked read on a fetch it needs bytes from, so the in-flight
    /// command's demand probe escalates it in the downloader queue.
    fn note_fetch_demand(&self, planned: PlannedFetch) {
        let catalogue = self.segments();
        let state = match planned {
            PlannedFetch::Init => self.resources.init.as_ref().map(Segment::state),
            PlannedFetch::Segment(idx) => catalogue
                .segment(idx as usize)
                .map(|segment| segment.state()),
        };
        if let Some(state) = state {
            state.note_reader_demand();
        }
    }

    /// Readiness poll of a session under construction. Parks like a wait but
    /// files no demand: the poll is not a read, and an incoming variant's
    /// fetches are owed already.
    pub(crate) fn poll_range(&self, range: Range<u64>) -> StreamResult<WaitOutcome> {
        self.wait_range_with(range, |_| {})
    }

    /// A fresh unsized `#EXT-X-MAP` still reserves offset zero, so serving media there would
    /// overwrite the required container header.
    #[kithara::hang_watchdog]
    pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> StreamResult<ReadOutcome> {
        let uses_seek_alias = self.seek_alias_at(offset).is_some();
        if !uses_seek_alias && self.eof_at(offset) {
            return Ok(ReadOutcome::Eof);
        }
        if self.exact_seek_metadata_phase().is_some() || self.exact_byte_metadata_phase().is_some()
        {
            trace!(
                variant = self.variant,
                offset, "read_at: gated by exact-size metadata demand"
            );
            return Ok(Self::wrap(0));
        }

        let buf_len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        let mut written: usize = 0;
        let mut cursor = offset;
        let read_end = offset.saturating_add(buf_len);

        while let Some(init_range) = self.init_descriptor_at(cursor) {
            hang_tick!();
            if cursor >= init_range.end {
                break;
            }
            let slice_end = read_end.min(init_range.end);
            let local_start = cursor - init_range.start;
            let local_end = slice_end - init_range.start;
            let take = usize::try_from(local_end - local_start).unwrap_or(usize::MAX);
            let dst = &mut buf[written..written + take];
            match self.init_read_at(local_start..local_end, dst)? {
                Some(n) => {
                    written += n;
                    cursor += n as u64;
                    if n < take {
                        return Ok(Self::wrap(written));
                    }
                    if cursor >= read_end {
                        return Ok(Self::wrap(written));
                    }
                }
                None => return Ok(Self::wrap(written)),
            }
        }

        if self.init_prefix_is_unsized() {
            return Ok(Self::wrap(written));
        }

        while cursor < read_end {
            hang_tick!();
            let Some((seg_idx, seg_off, seg_size)) = self.find_at_offset(cursor) else {
                return self.unmapped_read(cursor..read_end, written);
            };
            let seg_end = seg_off + seg_size;
            let slice_end = read_end.min(seg_end);
            let local_start = cursor - seg_off;
            let local_end = slice_end - seg_off;
            let take = usize::try_from(local_end - local_start).unwrap_or(usize::MAX);
            let dst = &mut buf[written..written + take];
            let Some(n) = self.segment_read_at(seg_idx, local_start..local_end, dst)? else {
                trace!(
                    variant = self.variant,
                    seg_idx,
                    cursor,
                    size_exact = self
                        .segments()
                        .segment(seg_idx as usize)
                        .is_some_and(|s| s.size().is_exact()),
                    loaded = self.segment_loaded(seg_idx),
                    "read_at: segment bytes unavailable"
                );
                break;
            };
            written += n;
            cursor += n as u64;
            if n < take {
                trace!(
                    variant = self.variant,
                    seg_idx, cursor, n, take, "read_at: short segment read"
                );
                break;
            }
        }

        Ok(Self::wrap(written))
    }

    /// Asked only when a wait finds no bytes, naming the slot state behind starvation.
    /// A `loaded=1` gap signals a state/storage split; zero flags signal dropped plan work.
    #[kithara::probe(
        variant = self.variant as u64,
        seg = u64::from(seg_idx),
        flags = u64::from(self.segment_loaded(seg_idx))
            | (u64::from(self.segment_downloading(seg_idx)) << 1)
            | (u64::from(self.segment_failed(seg_idx)) << 2)
            | (u64::from(self.fetch_is_planned(PlannedFetch::Segment(seg_idx))) << 3)
    )]
    pub(in crate::variant) fn segment_has_demand(&self, seg_idx: u32) -> bool {
        self.fetch_is_planned(PlannedFetch::Segment(seg_idx)) || self.segment_downloading(seg_idx)
    }

    fn unmapped_read(&self, range: Range<u64>, written: usize) -> StreamResult<ReadOutcome> {
        if written == 0
            && let Some(error) = self.range_failure(&range)
        {
            return Err(error);
        }
        Ok(Self::wrap(written))
    }

    pub(crate) fn wait_range(
        &self,
        range: Range<u64>,
        _timeout: Option<Duration>,
    ) -> StreamResult<WaitOutcome> {
        self.wait_range_with(range, |planned| self.note_fetch_demand(planned))
    }

    fn wait_range_with(
        &self,
        range: Range<u64>,
        on_demand: impl FnMut(PlannedFetch),
    ) -> StreamResult<WaitOutcome> {
        let gate = self.range_gate(&range);
        self.wait_range_from_gate(range, on_demand, gate)
    }

    #[kithara::hang_watchdog]
    fn wait_range_from_gate(
        &self,
        range: Range<u64>,
        on_demand: impl FnMut(PlannedFetch),
        gate: Option<RangeGate>,
    ) -> StreamResult<WaitOutcome> {
        let stable_pending = match gate {
            Some(RangeGate::Eof) => {
                self.flow.reader.clear_wait();
                return Ok(WaitOutcome::Eof);
            }
            Some(RangeGate::Ready) => {
                hang_reset!();
                self.flow.reader.clear_wait();
                return Ok(WaitOutcome::Ready);
            }
            Some(RangeGate::Metadata(_) | RangeGate::Pending) => true,
            None => false,
        };
        if stable_pending && let Some(error) = self.range_failure(&range) {
            self.flow.reader.clear_wait();
            return Err(error);
        }
        self.flow.reader.note_wait(range.end);
        let phase = self.range_wait_phase_with(&range, on_demand);
        if matches!(gate, Some(RangeGate::Pending)) && phase == SourcePhase::Ready {
            hang_reset!();
            self.flow.reader.clear_wait();
            return Ok(WaitOutcome::Ready);
        }
        trace!(
            variant = self.variant,
            start = range.start,
            end = range.end,
            ?phase,
            "wait_range: range not ready (budget exceeded)"
        );
        Err(StreamError::Source(HlsError::WaitBudgetExceeded.into()))
    }

    fn wrap(written: usize) -> ReadOutcome {
        NonZeroUsize::new(written).map_or(
            ReadOutcome::Pending(PendingReason::Retry),
            ReadOutcome::Bytes,
        )
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::{CancelToken, sync::Arc};
    use kithara_storage::WaitOutcome;
    use kithara_stream::{SourceError, SourcePhase, StreamError};
    use kithara_test_utils::kithara;

    use super::RangeGate;
    use crate::variant::{
        PlaylistTail, VariantParts,
        tests::{make_seg, test_ctx},
    };

    #[kithara::test(tokio)]
    #[case::byte_gate(false)]
    #[case::metadata_gate(true)]
    async fn completion_between_pending_gate_and_demand_probe_preserves_gate(
        #[case] metadata_pending: bool,
    ) {
        let ctx = test_ctx(1);
        let variant = VariantParts {
            init: None,
            segments: vec![make_seg(0, 100, &ctx.scope)],
            codec: None,
            container: None,
        }
        .into_variant(0, &ctx, PlaylistTail::Complete);
        variant.rebuild(&ctx, 0);
        let session = crate::stream::HlsSession::active(
            CancelToken::never(),
            ctx.signal.clone(),
            0,
            Arc::clone(&variant),
            0,
        );
        let mut command = session.dispatch(&ctx, 1).pop().expect("body fetch");
        let range = 0..100;
        let gate = variant.range_gate(&range);
        assert!(matches!(gate, Some(RangeGate::Pending)));
        let gate = if metadata_pending {
            Some(RangeGate::Metadata(SourcePhase::WaitingDemand))
        } else {
            gate
        };

        command.take_writer().expect("body writer")(&[7; 100]).expect("body bytes");
        command.take_on_complete().expect("completion handler")(100, None, None);

        assert_eq!(
            variant.range_wait_phase_with(&range, |_| {}),
            SourcePhase::Ready
        );
        let outcome = variant.wait_range_from_gate(range, |_| {}, gate);
        if metadata_pending {
            assert!(matches!(
                outcome,
                Err(StreamError::Source(SourceError::WaitBudgetExceeded))
            ));
        } else {
            assert!(matches!(outcome, Ok(WaitOutcome::Ready)));
        }
    }
}
