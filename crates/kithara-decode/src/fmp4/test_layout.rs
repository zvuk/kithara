use std::{
    io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom},
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use kithara_platform::{
    sync::{Arc, Mutex},
    time::Duration,
};
use kithara_stream::{ByteMap, PendingReason, SegmentDescriptor};
use kithara_test_utils::kithara;

#[derive(Clone)]
pub(crate) struct FakeSegmented {
    pub(crate) segments: Arc<Vec<SegmentDescriptor>>,
    init_range: Range<u64>,
    pub(crate) publishing: Arc<AtomicBool>,
    pub(crate) publication: Arc<Mutex<(Range<u32>, bool)>>,
}

impl FakeSegmented {
    pub(crate) fn new(init_range: Range<u64>, segments: Vec<SegmentDescriptor>) -> Self {
        let count = u32::try_from(segments.len()).expect("fixture count");
        Self {
            segments: Arc::new(segments),
            init_range,
            publishing: Arc::default(),
            publication: Arc::new(Mutex::new((0..count, true))),
        }
    }

    fn retained(&self) -> impl Iterator<Item = &SegmentDescriptor> + Clone {
        let window = self.publication.lock().0.clone();
        window.filter_map(|index| self.segments.get(index as usize))
    }

    /// The same segments described with a playlist duration of `extinf`
    /// each, so the running EXTINF sum drifts from the segments' own times.
    pub(crate) fn with_extinf(self, extinf: Duration) -> Self {
        let segments = self
            .segments
            .iter()
            .map(|desc| {
                let mut desc = desc.clone();
                desc.decode_time = extinf * desc.segment_index;
                desc.duration = extinf;
                desc
            })
            .collect();
        Self {
            segments: Arc::new(segments),
            ..self
        }
    }
}

impl ByteMap for FakeSegmented {
    fn init_segment_range(&self) -> Range<u64> {
        self.init_range.clone()
    }

    fn len(&self) -> Option<u64> {
        if !self.publication.lock().1 {
            return None;
        }
        self.segments.last().map(|segment| segment.byte_range.end)
    }

    fn poll_segment_at_byte(&self, byte: u64) -> Poll<Option<SegmentDescriptor>> {
        if self.publishing.load(Ordering::Acquire) {
            Poll::Pending
        } else {
            Poll::Ready(self.segment_at_byte(byte))
        }
    }

    fn segment_after_byte(&self, byte_offset: u64) -> Option<SegmentDescriptor> {
        self.retained()
            .find(|desc| desc.byte_range.start >= byte_offset)
            .cloned()
    }

    fn segment_at_byte(&self, byte: u64) -> Option<SegmentDescriptor> {
        self.retained()
            .find(|segment| segment.byte_range.contains(&byte))
            .cloned()
    }

    fn segment_at_index(&self, segment_index: u32) -> Option<SegmentDescriptor> {
        let window = self.publication.lock().0.clone();
        window
            .contains(&segment_index)
            .then(|| self.segments.get(segment_index as usize).cloned())
            .flatten()
    }

    fn segment_at_time(&self, t: Duration) -> Option<SegmentDescriptor> {
        let mut segments = self.retained();
        let last = segments.clone().last();
        segments
            .find(|desc| t < desc.decode_time.saturating_add(desc.duration))
            .or(last)
            .cloned()
    }

    fn segment_count(&self) -> Option<u32> {
        let publication = self.publication.lock();
        publication.1.then_some(publication.0.end)
    }
}

pub(crate) fn read_fixture(name: &str) -> Vec<u8> {
    let route = format!("/hls/{name}");
    let resource = kithara_test_fixtures::hls::long_plain()
        .get(&route)
        .unwrap_or_else(|| panic!("generated HLS fixture has no `{route}`"));
    std::fs::read(resource.path())
        .unwrap_or_else(|error| panic!("read {}: {error}", resource.path().display()))
}

#[derive(Clone, Copy)]
pub(crate) enum TestLayoutCodec {
    Aac,
    Flac,
}

impl TestLayoutCodec {
    fn init_fixture(self) -> &'static str {
        match self {
            Self::Aac => "init-slq-a1.mp4",
            Self::Flac => "init-slossless-a1.mp4",
        }
    }

    fn segment_fixture(self, index: usize) -> String {
        match self {
            Self::Aac => format!("segment-{index}-slq-a1.m4s"),
            Self::Flac => format!("segment-{index}-slossless-a1.m4s"),
        }
    }
}

/// Stitch a codec-specific init segment + media segments into one byte
/// buffer and build a `FakeSegmented` over the resulting layout.
pub(crate) fn build_test_layout(
    codec: TestLayoutCodec,
    num_segments: usize,
) -> (Vec<u8>, FakeSegmented) {
    let init = read_fixture(codec.init_fixture());
    let init_len = u64::try_from(init.len()).expect("BUG: init length fits u64");

    let segment_duration_secs = 6u64;

    let mut blob = init;
    let mut descs = Vec::new();
    let mut byte_cursor = init_len;
    for i in 1..=num_segments {
        let seg_bytes = read_fixture(&codec.segment_fixture(i));
        let len = u64::try_from(seg_bytes.len()).expect("BUG: segment length fits u64");
        let start = byte_cursor;
        let end = start + len;
        let seg_index = u32::try_from(i - 1).expect("BUG: segment index fits u32");
        descs.push(
            SegmentDescriptor::builder()
                .byte_range(start..end)
                .decode_time(Duration::from_secs(
                    u64::from(seg_index) * segment_duration_secs,
                ))
                .duration(Duration::from_secs(segment_duration_secs))
                .segment_index(seg_index)
                .variant_index(0)
                .build(),
        );
        blob.extend_from_slice(&seg_bytes);
        byte_cursor = end;
    }

    (blob, FakeSegmented::new(0..init_len, descs))
}

#[kithara::fixture]
pub(crate) fn aac_one() -> (Vec<u8>, FakeSegmented) {
    build_test_layout(TestLayoutCodec::Aac, 1)
}

#[kithara::fixture]
pub(crate) fn aac_three() -> (Vec<u8>, FakeSegmented) {
    build_test_layout(TestLayoutCodec::Aac, 3)
}

#[kithara::fixture]
pub(crate) fn aac_five() -> (Vec<u8>, FakeSegmented) {
    build_test_layout(TestLayoutCodec::Aac, 5)
}

#[kithara::fixture]
pub(crate) fn flac_three() -> (Vec<u8>, FakeSegmented) {
    build_test_layout(TestLayoutCodec::Flac, 3)
}

pub(crate) struct LiveWindowSource {
    pub(crate) inner: Cursor<Vec<u8>>,
    pub(crate) layout: Arc<FakeSegmented>,
    pub(crate) status: Result<PendingReason, ErrorKind>,
    pub(crate) withdraw_on_read: bool,
}

impl Read for LiveWindowSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(first) = self
            .layout
            .segment_after_byte(self.layout.init_segment_range().end)
            && self.inner.position() >= self.layout.init_segment_range().end
            && self.inner.position() < first.byte_range.start
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "retired prefix read",
            ));
        }
        let end = self.layout.segment_at_time(Duration::MAX).map_or_else(
            || self.layout.init_segment_range().end,
            |segment| segment.byte_range.end,
        );
        if self.inner.position() >= end && !self.layout.publication.lock().1 {
            return Err(match self.status {
                Ok(reason) => io::Error::new(ErrorKind::Interrupted, reason),
                Err(kind) => io::Error::new(kind, "live publication failed"),
            });
        }
        let n = self.inner.read(buf)?;
        if self.inner.position() > self.layout.init_segment_range().end
            && std::mem::take(&mut self.withdraw_on_read)
        {
            *self.layout.publication.lock() = (0..0, false);
        }
        Ok(n)
    }
}

impl Seek for LiveWindowSource {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.inner.seek(from)
    }
}
