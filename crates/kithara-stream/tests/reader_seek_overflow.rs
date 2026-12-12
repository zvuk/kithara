#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::{
    io::{Error as IoError, Read, Seek, SeekFrom},
    num::NonZeroUsize,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use kithara_platform::{sync::Arc, time::Duration, tokio::runtime::Builder as RuntimeBuilder};
use kithara_storage::WaitOutcome;
use kithara_stream::{
    Activity, ActivityWriter, ByteMap, PlayheadRead, PlayheadState, PlayheadWrite, ReadOutcome,
    Source, SourcePhase, SourceProbe, Stream, StreamResult, StreamType,
};
use kithara_test_utils::kithara;

/// Minimal mock source with known length.
struct MockSource {
    activity: Activity,
    activity_writer: Option<ActivityWriter>,
    playhead: Arc<PlayheadState>,
    position: Arc<AtomicU64>,
    data: Vec<u8>,
    /// Reported length (may differ from actual data size).
    /// Simulates `expected_total_length` in HLS which is metadata-derived.
    reported_len: u64,
    reject_eof_wait: bool,
    fail_eof_wait: bool,
}

impl MockSource {
    fn new(len: usize) -> Self {
        let writer = ActivityWriter::new();
        Self {
            activity: writer.reader(),
            activity_writer: Some(writer),
            playhead: Arc::new(PlayheadState::new()),
            position: Arc::new(AtomicU64::new(0)),
            reported_len: u64::try_from(len).unwrap_or(u64::MAX),
            data: vec![0xaa; len],
            reject_eof_wait: false,
            fail_eof_wait: false,
        }
    }
}

impl Source for MockSource {
    fn activity(&self) -> Activity {
        self.activity.clone()
    }

    fn advance(&self, n: u64) {
        self.position.fetch_add(n, Ordering::AcqRel);
    }

    fn len(&self) -> Option<u64> {
        Some(self.reported_len)
    }

    fn phase_at(&self, range: Range<u64>) -> SourcePhase {
        if self.reject_eof_wait && range.start >= self.reported_len {
            return SourcePhase::Waiting;
        }
        SourcePhase::Ready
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
        Arc::new(ReadyProbe {
            len: self.reported_len,
            position: Arc::clone(&self.position),
        })
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> StreamResult<ReadOutcome> {
        let Ok(offset) = usize::try_from(offset) else {
            return Ok(ReadOutcome::Eof);
        };
        if offset >= self.data.len() {
            return Ok(ReadOutcome::Eof);
        }
        let available = &self.data[offset..];
        let n = buf.len().min(available.len());
        let Some(count) = NonZeroUsize::new(n) else {
            return Ok(ReadOutcome::Eof);
        };
        buf[..n].copy_from_slice(&available[..n]);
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
        _cancel: Option<&kithara_stream::ReaderControl>,
    ) -> StreamResult<WaitOutcome> {
        let _ = timeout;
        assert!(
            !self.reject_eof_wait || range.is_empty() || range.start < self.reported_len,
            "exact EOF must not wait on unavailable bytes"
        );
        if self.fail_eof_wait && range.start >= self.reported_len {
            return Err(kithara_stream::StreamError::Source(
                kithara_stream::SourceError::other(IoError::other("terminal source failure")),
            ));
        }
        Ok(WaitOutcome::Ready)
    }
}

/// Always-ready byte-space probe sharing `MockSource`'s cursor and length.
struct ReadyProbe {
    len: u64,
    position: Arc<AtomicU64>,
}

impl SourceProbe for ReadyProbe {
    fn byte_map(&self) -> Option<Arc<dyn ByteMap>> {
        None
    }

    fn len(&self) -> Option<u64> {
        Some(self.len)
    }

    fn phase(&self) -> SourcePhase {
        SourcePhase::Ready
    }

    fn phase_at(&self, _range: Range<u64>) -> SourcePhase {
        SourcePhase::Ready
    }

    fn position(&self) -> u64 {
        self.position.load(Ordering::Acquire)
    }

    fn set_position(&self, pos: u64) {
        self.position.store(pos, Ordering::Release);
    }
}

/// `StreamType` marker for `MockSource`.
struct MockStream;

impl StreamType for MockStream {
    type Config = MockStreamConfig;
    type Events = ();
    type Source = MockSource;

    async fn create(config: Self::Config) -> Result<Self::Source, kithara_stream::SourceError> {
        config
            .source
            .ok_or_else(|| kithara_stream::SourceError::other(IoError::other("no source")))
    }
}

#[derive(Default)]
struct MockStreamConfig {
    source: Option<MockSource>,
}

fn mock_stream(source: MockSource) -> Stream<MockStream> {
    let config = MockStreamConfig {
        source: Some(source),
    };
    RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime creation should succeed")
        .block_on(Stream::new(config))
        .expect("stream creation should succeed")
}

#[kithara::test]
fn seek_to_exact_known_end_does_not_prime_a_past_eof_range() {
    let mut source = MockSource::new(1000);
    source.reject_eof_wait = true;
    let mut stream = mock_stream(source);
    assert_eq!(stream.seek(SeekFrom::End(0)).expect("EOF seek"), 1000);
    assert_eq!(stream.position(), 1000);
}

#[kithara::test]
fn seek_to_exact_known_end_preserves_terminal_source_errors() {
    let mut source = MockSource::new(1000);
    source.reject_eof_wait = true;
    source.fail_eof_wait = true;
    let mut stream = mock_stream(source);
    let error = stream
        .seek(SeekFrom::End(0))
        .expect_err("terminal source failure must survive EOF seek");
    assert!(error.to_string().contains("terminal source failure"));
}

/// Corrupted seek deltas from production are rejected gracefully.
///
/// Symphonia sent huge positive `SeekFrom::Current(delta)` values because
/// `byte_len()` returned `None`. With `seek_time_anchor`, symphonia never
/// computes these deltas. With `probe_byte_len`, even the legacy path is
/// safe. This test verifies defense-in-depth: `Stream::seek()` bounds-checks
/// and returns Err for overflow deltas.
#[kithara::test]
#[case::epoch_10(595_033, 9_223_372_036_854_115_238i64)]
#[case::epoch_11(544_238, 9_223_372_036_854_233_317i64)]
fn seek_corrupted_delta_from_production_is_rejected(
    #[case] current_pos: u64,
    #[case] symphonia_delta: i64,
) {
    const STREAM_LEN: usize = 1_890_485;

    let source = MockSource::new(STREAM_LEN);
    let mut stream = mock_stream(source);
    stream
        .seek(SeekFrom::Start(current_pos))
        .expect("seek to current position should succeed");

    let result = stream.seek(SeekFrom::Current(symphonia_delta));

    assert!(
        result.is_err(),
        "corrupted delta must be rejected (seek past EOF), not silently accepted"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("seek past EOF"),
        "error should mention 'seek past EOF', got: {err}"
    );
}

/// Normal current-relative seeks with bounded deltas.
#[kithara::test]
#[case::backward(500_000, -100_000, 400_000)]
#[case::forward(100_000, 200_000, 300_000)]
fn seek_current_normal(#[case] start: u64, #[case] delta: i64, #[case] expected: u64) {
    let source = MockSource::new(1_000_000);
    let mut stream = mock_stream(source);

    stream
        .seek(SeekFrom::Start(start))
        .expect("initial seek should succeed");

    let result = stream.seek(SeekFrom::Current(delta));
    assert!(result.is_ok());
    assert_eq!(result.expect("seek should return new offset"), expected);
}

/// Genuine seek past EOF returns error (graceful, no crash).
#[kithara::test]
fn seek_past_eof_still_rejected() {
    let source = MockSource::new(1_000);
    let mut stream = mock_stream(source);

    let result = stream.seek(SeekFrom::Start(2_000));
    assert!(result.is_err(), "seek past EOF should return Err");
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("seek past EOF"),
        "error should mention 'seek past EOF', got: {err}"
    );
}

/// `SeekFrom::End` with negative delta works.
#[kithara::test]
fn seek_from_end_backward() {
    let source = MockSource::new(1_000_000);
    let mut stream = mock_stream(source);

    let result = stream.seek(SeekFrom::End(-100));
    assert!(result.is_ok());
    assert_eq!(result.expect("seek should return new offset"), 999_900);
}

/// Read after seek returns correct data.
#[kithara::test]
fn read_after_seek() {
    let source = MockSource::new(1_000);
    let mut stream = mock_stream(source);

    stream
        .seek(SeekFrom::Start(500))
        .expect("seek before read should succeed");
    let mut buf = [0u8; 16];
    let n = stream
        .read(&mut buf)
        .expect("read after seek should succeed");
    assert!(n > 0);
    assert_eq!(&buf[..n], &vec![0xaa; n][..]);
}
