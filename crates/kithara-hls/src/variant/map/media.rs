use std::ops::Range;

use kithara_bufpool::HasPool;
use kithara_net::NetError;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::{MediaInfo, StreamResult};

use super::offsets::Frame;
use crate::{
    segment::{MediaSegment, PlannedFetch, Segment},
    variant::HlsVariant,
};

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Contiguous cached timeline span available without more network, measured
    /// from the start of the active variant. Takes the maximum of the cached
    /// prefix from the window start and any contiguous cached run starting at
    /// the reader's current segment, gated on the `#EXT-X-MAP` init segment
    /// when present.
    pub(crate) fn cached_duration(&self, byte_offset: u64) -> Duration {
        let init_cached = self
            .resources
            .init
            .as_ref()
            .is_none_or(|init| self.segment_is_cached(init));
        if !init_cached {
            return Duration::ZERO;
        }
        let catalogue = self.segments();
        let from_start = self.contiguous_cached_end(&catalogue);
        let first = catalogue.first_segment() as usize;
        let from_reader = self
            .cached_reader_segment(&catalogue, byte_offset)
            .filter(|&seg| seg > first)
            .and_then(|seg| catalogue.segment_tail(seg))
            .map_or(Duration::ZERO, |tail| self.contiguous_cached_end(tail));
        from_start.max(from_reader)
    }

    fn cached_reader_segment(&self, catalogue: &Frame, byte_offset: u64) -> Option<usize> {
        self.demand_segment_at_offset(byte_offset)
            .map(|idx| idx as usize)
            .or_else(|| {
                let total = self.total_bytes();
                (total > 0 && byte_offset >= total && !catalogue.is_empty())
                    .then(|| (catalogue.segment_end() as usize).checked_sub(1))
                    .flatten()
            })
    }

    /// Committed on-disk length for media segment `seg_idx` when its resource
    /// is `Committed` with a known `final_len` — the skip-fetch guard's size
    /// source. `None` when the index is out of range.
    pub(in crate::variant) fn committed_final_len(&self, seg_idx: u32) -> Option<u64> {
        self.segments()
            .segment(seg_idx as usize)?
            .committed_len(&self.resources.scope)
    }

    fn contiguous_cached_end(&self, segments: &[Arc<Segment>]) -> Duration {
        let mut end = Duration::ZERO;
        for seg in segments {
            if !self.segment_is_cached(seg) {
                break;
            }
            if let Some(media) = seg.as_media() {
                end = media.decode_time().saturating_add(media.duration());
            }
        }
        end
    }

    /// Clamped segment index whose decode-time window contains `t`, or
    /// `None` when the variant has no segments.
    pub(in crate::variant) fn index_at_time(&self, t: Duration) -> Option<usize> {
        let catalogue = self.segments();
        if catalogue.is_empty() {
            return None;
        }
        let local = bisect_right_decode_time(&catalogue, t).saturating_sub(1);
        Some(catalogue.first_segment() as usize + local.min(catalogue.len() - 1))
    }

    pub(crate) fn media_info(&self) -> MediaInfo {
        let variant_u32 = u32::try_from(self.variant).unwrap_or(u32::MAX);
        MediaInfo::builder()
            .maybe_codec(self.profile.codec)
            .maybe_container(self.profile.container)
            .variant_index(variant_u32)
            .build()
    }

    /// Bisect the decode-time table for the segment whose window contains
    /// `t`, returning `(index, segment_start, segment_end)`. Replaces the
    /// former O(N) linear playlist duration scan on the hot seek path with
    /// the same `O(log N)` decode-time bisect the byte map already uses.
    /// `None` only when the variant has no segments.
    pub(crate) fn seek_point_at_time(&self, t: Duration) -> Option<(u32, Duration, Duration)> {
        let idx = self.index_at_time(t)?;
        let catalogue = self.segments();
        let seg = catalogue.segment(idx)?.as_media()?;
        let start = seg.decode_time();
        let end = start.saturating_add(seg.duration());
        Some((u32::try_from(idx).ok()?, start, end))
    }

    /// Whether every byte in `range` is already present on disk for media
    /// segment `seg_idx` — routed through the [`Segment`] cascade.
    pub(in crate::variant) fn segment_contains(&self, seg_idx: u32, range: Range<u64>) -> bool {
        self.segments()
            .segment(seg_idx as usize)
            .is_some_and(|seg| seg.size().is_exact() && seg.contains(&self.resources.scope, range))
    }

    pub(in crate::variant) fn segment_downloading(&self, seg_idx: u32) -> bool {
        self.segments()
            .segment(seg_idx as usize)
            .is_some_and(|s| s.state().is_downloading())
    }

    /// Whether media segment `seg_idx` settled terminally (`Failed`): the
    /// downloader exhausted its retry budget, so the segment will never
    /// load. Readers surface a terminal error on it.
    pub(in crate::variant) fn segment_failed(&self, seg_idx: u32) -> bool {
        self.segments()
            .segment(seg_idx as usize)
            .is_some_and(|s| s.state().is_failed())
    }

    /// The typed fetch cause segment `seg_idx` settled with, when it failed on
    /// one — a refused request names its HTTP status for the reader.
    pub(in crate::variant) fn segment_fetch_cause(&self, seg_idx: u32) -> Option<NetError> {
        self.segments()
            .segment(seg_idx as usize)
            .and_then(|s| s.state().failure_cause().cloned())
    }

    fn segment_is_cached(&self, seg: &Segment) -> bool {
        seg.state().is_loaded() || seg.committed_len(&self.resources.scope).is_some()
    }

    /// Whether media segment `seg_idx` is fully on disk.
    pub(in crate::variant) fn segment_loaded(&self, seg_idx: u32) -> bool {
        self.segments()
            .segment(seg_idx as usize)
            .is_some_and(|s| s.state().is_loaded())
    }

    /// Read `range` of media segment `seg_idx` into `dst` via the [`Segment`]
    /// cascade. `Ok(None)` when the segment is out of range or its bytes are
    /// not on disk yet.
    pub(in crate::variant) fn segment_read_at(
        &self,
        seg_idx: u32,
        range: Range<u64>,
        dst: &mut [u8],
    ) -> StreamResult<Option<usize>> {
        self.segments().segment(seg_idx as usize).map_or_else(
            || Ok(None),
            |seg| {
                if !seg.size().is_exact() {
                    return Ok(None);
                }
                let vouched = range.start < range.end
                    && seg.contains(&self.resources.scope, range.start..range.start + 1);
                let read = self.resources.read_at(seg, range, dst)?;
                if read.is_none() && vouched {
                    self.requeue_lost(PlannedFetch::Segment(seg_idx));
                }
                Ok(read)
            },
        )
    }

    /// Media size of segment `idx` — pure media only; the init prefix lives
    /// in its own `[0, init.size)` range.
    pub(in crate::variant) fn segment_size(&self, idx: usize) -> Option<u64> {
        Some(self.segments().segment(idx)?.read_len())
    }

    /// ABR stalled-escape gate: media segment `seg_idx` is the reader's
    /// current segment at a clean boundary (`reader_pos` sits exactly at the
    /// segment's start byte — nothing read past it), and its in-flight fetch
    /// has crossed the downloader's `soft_timeout` (`on_slow` fired) without
    /// settling. True ⇒ this variant cannot deliver the byte range the reader
    /// is parked on, so a pending switch is safe to commit off the boundary
    /// gate (no mid-segment splice).
    pub(crate) fn segment_stalled_at_boundary(&self, seg_idx: u32, reader_pos: u64) -> bool {
        self.segment_byte_offset(seg_idx) == Some(reader_pos)
            && self
                .segments()
                .segment(seg_idx as usize)
                .is_some_and(|s| s.state().is_slow() && s.state().is_downloading())
    }
}

fn bisect_right_decode_time(segments: &[Arc<Segment>], t: Duration) -> usize {
    let mut lo = 0_usize;
    let mut hi = segments.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let decode_time = segments[mid]
            .as_media()
            .map_or(Duration::ZERO, MediaSegment::decode_time);
        if decode_time <= t {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}
