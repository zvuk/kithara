use std::{io::Error as IoError, ops::Range, task::Poll};

use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;
use kithara_stream::{
    ByteMap, SegmentDescriptor, SourceError, StreamError, StreamResult, needs_exact_byte_sizes,
};
use kithara_test_utils::kithara;

use crate::variant::{HlsVariant, flow::seqlock::AliasSnapshot};

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn published_reader_segment(&self, byte: u64) -> Option<u32> {
        self.layout
            .published(|| self.demand_segment_at_offset(byte))
    }

    /// Segment that owns fetch demand for `byte_offset`.
    ///
    /// `find_at_offset` is intentionally media-only: bytes inside an fMP4 init
    /// prefix are not media bytes. The peer planner asks a different question:
    /// if the reader is parked in the active init prefix, the first retained segment is the
    /// fetch plan that must carry the init + first media bytes needed by a
    /// decoder recreate.
    pub(crate) fn demand_segment_at_offset(&self, byte_offset: u64) -> Option<u32> {
        if (self.init_descriptor_at(byte_offset).is_some()
            || (byte_offset == 0 && self.init_prefix_is_unsized()))
            && !self.segments().is_empty()
        {
            return Some(self.segments().first_segment());
        }
        self.find_at_offset(byte_offset).map(|(idx, _, _)| idx)
    }

    pub(crate) fn descriptor(&self, idx: usize) -> Option<SegmentDescriptor> {
        self.layout
            .try_published(|| self.descriptor_published(idx, self.seek.alias.load()))
    }

    #[kithara::probe(idx)]
    fn descriptor_published(
        &self,
        idx: usize,
        alias: Option<AliasSnapshot>,
    ) -> Option<SegmentDescriptor> {
        let catalogue = self.segments();
        let entry = catalogue.segment(idx)?.as_media()?;
        let seg_idx_u32 = u32::try_from(idx).ok()?;
        let byte_offset = match alias {
            Some(alias)
                if seg_idx_u32 == alias.segment
                    || (seg_idx_u32 > alias.segment
                        && !needs_exact_byte_sizes(self.profile.codec, self.profile.container)) =>
            {
                let catalogue = self.segments();
                let prefix = catalogue.segment_range(usize::try_from(alias.segment).ok()?..idx)?;
                prefix.iter().try_fold(alias.anchor, |offset, segment| {
                    offset.checked_add(segment.len())
                })?
            }
            _ => self.layout.natural_offset(idx)?,
        };
        let size = self.segment_size(idx)?;
        Some(
            SegmentDescriptor::builder()
                .byte_range(byte_offset..byte_offset + size)
                .decode_time(entry.decode_time())
                .duration(entry.duration())
                .segment_index(seg_idx_u32)
                .variant_index(self.variant)
                .build(),
        )
    }

    #[kithara::probe(variant = self.variant as u64, byte)]
    pub(crate) fn descriptor_after_byte(&self, byte: u64) -> Option<SegmentDescriptor> {
        self.layout
            .try_published(|| self.descriptor_after_byte_published(byte))
    }

    fn descriptor_after_byte_published(&self, byte: u64) -> Option<SegmentDescriptor> {
        if let Some((idx, offset, _)) = self.seek_alias_at(byte) {
            return self.descriptor(usize::try_from(idx).ok()? + usize::from(offset < byte));
        }
        let mut idx = self.layout.bisect_left(byte);
        self.segments().segment(idx)?;
        let off = self.layout.natural_offset(idx)?;
        if off < byte {
            idx += 1;
        }
        self.segments().segment(idx)?;
        self.descriptor(idx)
    }

    #[kithara::probe(variant = self.variant as u64, byte)]
    pub(crate) fn descriptor_at_byte(&self, byte: u64) -> Option<SegmentDescriptor> {
        self.layout
            .try_published(|| self.descriptor_at_byte_published(byte))
    }

    fn descriptor_at_byte_published(&self, byte: u64) -> Option<SegmentDescriptor> {
        let (idx, off, size) = self.find_at_offset(byte)?;
        let catalogue = self.segments();
        let entry = catalogue.segment(idx as usize)?.as_media()?;
        Some(
            SegmentDescriptor::builder()
                .byte_range(off..off + size)
                .decode_time(entry.decode_time())
                .duration(entry.duration())
                .segment_index(idx)
                .variant_index(self.variant)
                .build(),
        )
    }

    #[kithara::probe(variant = self.variant as u64)]
    pub(crate) fn descriptor_at_time(&self, t: Duration) -> Option<SegmentDescriptor> {
        self.layout
            .try_published(|| self.descriptor(self.index_at_time(t)?))
    }

    /// Header byte range for format-change resync; delegates to
    /// [`Self::header_byte_range`] under the `Source` trait's name.
    pub(crate) fn format_change_segment_range(&self) -> StreamResult<Range<u64>> {
        self.header_byte_range()
    }

    /// Byte range a demuxer reads to re-establish container state after a
    /// format change (variant flip or codec change).
    ///
    /// Fresh layouts expose retained headers; shifted or partial layouts cannot.
    pub(crate) fn header_byte_range(&self) -> StreamResult<Range<u64>> {
        let catalogue = self.segments();
        if !catalogue.header_is_addressable() {
            return Err(StreamError::Source(SourceError::FormatChangeNotApplicable));
        }
        if self.init().is_some() {
            return Ok(self.init_byte_range());
        }
        let first = catalogue.first_segment();
        let (segment, off) = catalogue
            .segment(first as usize)
            .zip(catalogue.segment_byte_offset(first))
            .ok_or_else(|| {
                StreamError::Source(SourceError::Other(Box::new(IoError::other(
                    "variant has no segments -- cannot derive header range",
                ))))
            })?;
        let size = segment.len();
        Ok(off..(off + size))
    }

    /// Addressable init prefix range for the byte at `byte_offset`. Returns
    /// `None` when the byte falls outside this variant's *virtually
    /// addressable* init range. Retirement preserves the init; reads/`contains` use its resource.
    /// [`Segment`] ([`Self::init_read_at`] / [`Self::init_contains`]).
    pub(crate) fn init_descriptor_at(&self, byte_offset: u64) -> Option<Range<u64>> {
        if !self.segments().header_is_addressable() || !self.has_init() {
            return None;
        }
        let range = self.init_byte_range();
        if range.is_empty() || !range.contains(&byte_offset) {
            return None;
        }
        Some(range)
    }
}

impl<S> ByteMap for HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn segment_at_index(&self, index: u32) -> Option<SegmentDescriptor> {
        self.layout.published(|| self.descriptor(index as usize))
    }

    fn segment_at_byte(&self, byte: u64) -> Option<SegmentDescriptor> {
        self.layout.published(|| self.descriptor_at_byte(byte))
    }

    fn segment_at_time(&self, time: Duration) -> Option<SegmentDescriptor> {
        self.layout.published(|| self.descriptor_at_time(time))
    }

    fn segment_after_byte(&self, byte: u64) -> Option<SegmentDescriptor> {
        self.layout.published(|| self.descriptor_after_byte(byte))
    }

    fn poll_segment_at_byte(&self, byte: u64) -> Poll<Option<SegmentDescriptor>> {
        self.layout.poll_published(|| self.descriptor_at_byte(byte))
    }

    fn poll_segment_at_time(&self, time: Duration) -> Poll<Option<SegmentDescriptor>> {
        self.layout.poll_published(|| self.descriptor_at_time(time))
    }

    delegate::delegate! {
        to self {
            #[call(init_byte_range)]
            fn init_segment_range(&self) -> Range<u64>;
            #[call(stream_len)]
            fn len(&self) -> Option<u64>;
            #[call(known_segment_count)]
            fn segment_count(&self) -> Option<u32>;
        }
    }
}
