use std::{
    io::Error as IoError,
    num::NonZeroUsize,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use futures::executor::block_on;
use kithara::{
    events::EventBus,
    platform::{sync::Arc, time::Duration},
    storage::WaitOutcome,
    stream::{
        Activity, ActivityWriter, ByteMap, PlayheadRead, PlayheadState, PlayheadWrite, ReadOutcome,
        Source, SourceError, SourcePhase, SourceProbe, Stream, StreamResult, StreamType,
    },
};

/// Constant-length byte-space probe for [`MemorySource`]: `Eof` at or past the
/// known total, `Ready` otherwise - mirroring the source's own `phase_at`.
/// `None` total never reaches `Eof`. `reported` mirrors the source's `len()`
/// answer, which can hide the actual total (`MemorySource::without_len`).
pub(crate) struct LenPhaseProbe {
    total: Option<u64>,
    reported: Option<u64>,
    position: Arc<AtomicU64>,
}

impl LenPhaseProbe {
    #[must_use]
    pub(crate) fn new(total: Option<u64>, reported: Option<u64>, position: Arc<AtomicU64>) -> Self {
        Self {
            total,
            reported,
            position,
        }
    }
}

impl SourceProbe for LenPhaseProbe {
    fn byte_map(&self) -> Option<Arc<dyn ByteMap>> {
        None
    }

    fn len(&self) -> Option<u64> {
        self.reported
    }

    fn phase(&self) -> SourcePhase {
        let pos = self.position.load(Ordering::Acquire);
        self.phase_at(pos..pos.saturating_add(1))
    }

    fn phase_at(&self, range: Range<u64>) -> SourcePhase {
        if self.total.is_some_and(|total| range.start >= total) {
            SourcePhase::Eof
        } else {
            SourcePhase::Ready
        }
    }

    fn position(&self) -> u64 {
        self.position.load(Ordering::Acquire)
    }

    fn set_position(&self, pos: u64) {
        self.position.store(pos, Ordering::Release);
    }
}

/// In-memory source for testing Source-based readers.
///
/// When `report_len` is `true` (default), `len()` returns `Some(data.len())`.
/// Set `report_len` to `false` to simulate sources without known length
/// (for example for testing `SeekFrom::End` error paths).
pub struct MemorySource {
    activity: Activity,
    activity_writer: Option<ActivityWriter>,
    playhead: Arc<PlayheadState>,
    position: Arc<AtomicU64>,
    data: Vec<u8>,
    report_len: bool,
}

impl MemorySource {
    #[must_use]
    pub fn new(data: Vec<u8>) -> Self {
        let activity_writer = ActivityWriter::new();
        Self {
            data,
            activity: activity_writer.reader(),
            activity_writer: Some(activity_writer),
            playhead: Arc::new(PlayheadState::new()),
            position: Arc::new(AtomicU64::new(0)),
            report_len: true,
        }
    }

    /// Create a source that reports unknown length (`len()` returns `None`).
    #[must_use]
    pub fn without_len(data: Vec<u8>) -> Self {
        Self {
            report_len: false,
            ..Self::new(data)
        }
    }
}

impl Source for MemorySource {
    fn activity(&self) -> Activity {
        self.activity.clone()
    }

    fn advance(&self, n: u64) {
        self.position.fetch_add(n, Ordering::AcqRel);
    }

    fn len(&self) -> Option<u64> {
        if self.report_len {
            Some(self.data.len() as u64)
        } else {
            None
        }
    }

    fn phase_at(&self, range: Range<u64>) -> SourcePhase {
        if range.start >= self.data.len() as u64 {
            SourcePhase::Eof
        } else {
            SourcePhase::Ready
        }
    }

    fn playhead_read(&self) -> Arc<dyn PlayheadRead> {
        Arc::clone(&self.playhead) as Arc<dyn PlayheadRead>
    }

    fn playhead_write(&self) -> Arc<dyn PlayheadWrite> {
        Arc::clone(&self.playhead) as Arc<dyn PlayheadWrite>
    }

    fn position(&self) -> u64 {
        self.position.load(Ordering::Acquire)
    }

    fn probe(&self) -> Arc<dyn SourceProbe> {
        Arc::new(LenPhaseProbe::new(
            Some(self.data.len() as u64),
            self.len(),
            Arc::clone(&self.position),
        ))
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> StreamResult<ReadOutcome> {
        let Ok(offset) = usize::try_from(offset) else {
            return Ok(ReadOutcome::Eof);
        };
        if offset >= self.data.len() {
            return Ok(ReadOutcome::Eof);
        }
        let available = self.data.len() - offset;
        let n = buf.len().min(available);
        let Some(count) = NonZeroUsize::new(n) else {
            return Ok(ReadOutcome::Eof);
        };
        buf[..n].copy_from_slice(&self.data[offset..offset + n]);
        Ok(ReadOutcome::Bytes(count))
    }

    fn set_position(&self, pos: u64) {
        self.position.store(pos, Ordering::Release);
    }

    fn take_activity_writer(&mut self) -> Option<ActivityWriter> {
        self.activity_writer.take()
    }

    fn wait_range(
        &mut self,
        range: Range<u64>,
        timeout: Option<Duration>,
        _cancel: Option<&kithara::stream::ReaderControl>,
    ) -> StreamResult<WaitOutcome> {
        let _ = timeout;
        if range.start >= self.data.len() as u64 {
            Ok(WaitOutcome::Eof)
        } else {
            Ok(WaitOutcome::Ready)
        }
    }
}

/// `StreamType` using `MemorySource` (known length).
pub struct MemStream;

impl StreamType for MemStream {
    type Config = MemStreamConfig;
    type Events = EventBus;
    type Source = MemorySource;

    async fn create(config: Self::Config) -> Result<Self::Source, SourceError> {
        config
            .source
            .ok_or_else(|| SourceError::other(IoError::other("no source")))
    }

    fn event_bus(config: &Self::Config) -> Option<Self::Events> {
        config.event_bus.clone()
    }
}

#[derive(Default)]
pub struct MemStreamConfig {
    pub source: Option<MemorySource>,
    pub event_bus: Option<EventBus>,
}

/// `StreamType` using `MemorySource` with unknown length.
pub struct UnknownLenStream;

impl StreamType for UnknownLenStream {
    type Config = UnknownLenStreamConfig;
    type Events = EventBus;
    type Source = MemorySource;

    async fn create(config: Self::Config) -> Result<Self::Source, SourceError> {
        config
            .source
            .ok_or_else(|| SourceError::other(IoError::other("no source")))
    }

    fn event_bus(config: &Self::Config) -> Option<Self::Events> {
        config.event_bus.clone()
    }
}

pub type UnknownLenStreamConfig = MemStreamConfig;

/// Create a `Stream` from a `MemorySource`.
///
/// # Panics
///
/// Panics if the configured source cannot be created.
#[must_use]
pub fn memory_stream(source: MemorySource) -> Stream<MemStream> {
    let config = MemStreamConfig {
        source: Some(source),
        event_bus: None,
    };
    block_on(Stream::new(config)).expect("memory stream config always contains a source")
}

/// Create a `Stream` from a `MemorySource` with unknown length.
///
/// # Panics
///
/// Panics if the configured source cannot be created.
#[must_use]
pub fn unknown_len_stream(source: MemorySource) -> Stream<UnknownLenStream> {
    let config = UnknownLenStreamConfig {
        source: Some(source),
        event_bus: None,
    };
    block_on(Stream::new(config)).expect("memory stream config always contains a source")
}
