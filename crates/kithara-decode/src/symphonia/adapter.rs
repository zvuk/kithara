use std::{
    io::{self, Error, ErrorKind, Read, Seek, SeekFrom},
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use kithara_platform::sync::Arc;
use kithara_stream::{NotReadyCause, PendingReason, ReaderControl, StreamPending};
use symphonia_core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};

#[derive(Default, derive_more::Deref)]
pub(crate) struct ParserCursor {
    pub(super) pending_seek: AtomicU64,
    rebuilding: AtomicBool,
    #[deref]
    position: AtomicU64,
}

impl ParserCursor {
    pub(super) fn new(position: u64) -> Self {
        Self {
            position: AtomicU64::new(position),
            ..Self::default()
        }
    }

    #[cfg(feature = "symphonia")]
    pub(super) fn rebuild<T>(&self, rebuild: impl FnOnce() -> T) -> T {
        self.rebuilding.store(true, Ordering::Release);
        let result = rebuild();
        self.rebuilding.store(false, Ordering::Release);
        result
    }
}

/// Adapter that wraps a Read + Seek source as a Symphonia [`MediaSource`].
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub(crate) struct ReadSeekAdapter<R> {
    /// Dynamic byte length. Updated externally through `Arc<AtomicU64>`.
    /// 0 means unknown (returns None from `byte_len()`).
    byte_len: Arc<AtomicU64>,
    /// Live read-cursor position, updated on every `Read::read` and
    /// `Seek::seek`. The decoder reads it after `format_reader.seek()` to get
    /// the next packet's byte offset. The pipeline passes that target to
    /// `Stream::seek` instead of recomputing `frame * bytes_per_frame`.
    byte_pos: Arc<ParserCursor>,
    /// Controls whether seek operations are allowed.
    /// Used to temporarily disable seeking during fMP4 reader initialization
    /// (prevents `IsoMp4Reader` from seeking to end looking for moov atom).
    seek_enabled: Arc<AtomicBool>,
    inner: R,
    origin: u64,
    refill_limit: usize,
    range: Option<Range<u64>>,
    read_error: Option<Error>,
    #[field(with, option_set_some, vis = "pub(crate)")]
    control: Option<ReaderControl>,
}

impl<R: Seek> ReadSeekAdapter<R> {
    pub(crate) fn new(
        mut inner: R,
        shared_handle: Option<Arc<AtomicU64>>,
        seek_enabled: bool,
    ) -> io::Result<Self> {
        let has_shared_handle = shared_handle.is_some();
        let byte_len = shared_handle.unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
        let seek_enabled = Arc::new(AtomicBool::new(seek_enabled));
        if !has_shared_handle && let Some(len) = Self::probe_byte_len(&mut inner)? {
            byte_len.store(len, Ordering::Release);
        }
        let initial_pos = inner.stream_position().unwrap_or(0);
        Ok(Self {
            byte_len,
            seek_enabled,
            inner,
            origin: initial_pos,
            refill_limit: MediaSourceStreamOptions::default().buffer_len,
            byte_pos: Arc::new(ParserCursor::new(initial_pos)),
            range: None,
            read_error: None,
            control: None,
        })
    }

    pub(crate) fn byte_len_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.byte_len)
    }

    pub(crate) fn byte_pos_handle(&self) -> Arc<ParserCursor> {
        Arc::clone(&self.byte_pos)
    }

    fn probe_byte_len(reader: &mut R) -> io::Result<Option<u64>> {
        let Ok(current) = reader.stream_position() else {
            return Ok(None);
        };
        let Ok(end) = reader.seek(SeekFrom::End(0)) else {
            Self::restore_entry(reader, current)?;
            return Ok(None);
        };
        reader.seek(SeekFrom::Start(current))?;
        Ok(Some(end))
    }

    fn restore_entry(reader: &mut R, entry: u64) -> io::Result<()> {
        if reader
            .stream_position()
            .is_ok_and(|position| position == entry)
        {
            return Ok(());
        }
        reader.seek(SeekFrom::Start(entry)).map(|_| ())
    }

    #[cfg(feature = "symphonia")]
    pub(crate) fn resolve_byte_len(&mut self) -> io::Result<()> {
        if self.byte_len.load(Ordering::Acquire) == 0
            && let Some(len) = Self::probe_byte_len(&mut self.inner)?
        {
            self.byte_len.store(len, Ordering::Release);
        }
        Ok(())
    }

    pub(crate) fn seek_enabled_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.seek_enabled)
    }

    pub(crate) fn with_range(mut self, range: Range<u64>) -> io::Result<Self> {
        if range.start > range.end {
            return Err(Error::new(ErrorKind::InvalidInput, "invalid input range"));
        }
        self.inner.seek(SeekFrom::Start(range.start))?;
        self.read_error = None;
        self.byte_pos.store(range.start, Ordering::Release);
        self.range = Some(range);
        Ok(self)
    }
}

impl<R: Read + Seek + Send + Sync + 'static> From<ReadSeekAdapter<R>>
    for MediaSourceStream<'static>
{
    fn from(adapter: ReadSeekAdapter<R>) -> Self {
        let options = MediaSourceStreamOptions {
            buffer_len: adapter.refill_limit,
        };
        Self::new(Box::new(adapter), options)
    }
}

impl<R> ReadSeekAdapter<R> {
    fn clear_pending(&self) {
        if let Some(control) = &self.control {
            control.clear_pending();
        }
    }
}

impl<R: Read> Read for ReadSeekAdapter<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let direct_demand = buf.len() > self.refill_limit;
        let available = self.range.as_ref().map_or(buf.len(), |range| {
            usize::try_from(
                range
                    .end
                    .saturating_sub(self.byte_pos.load(Ordering::Acquire)),
            )
            .unwrap_or(usize::MAX)
            .min(buf.len())
        });
        let buf = &mut buf[..available];
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(error) = self.read_error.take() {
            return Err(error);
        }
        let mut read = 0;
        while read < buf.len() {
            if self
                .control
                .as_ref()
                .is_some_and(ReaderControl::is_cancelled)
            {
                return Err(Error::new(
                    ErrorKind::ConnectionAborted,
                    PendingReason::SessionRetired,
                ));
            }
            let readiness = self
                .control
                .as_ref()
                .map(|control| (control, control.revision()));
            if self.byte_pos.pending_seek.load(Ordering::Acquire) != 0
                && !self.byte_pos.rebuilding.load(Ordering::Acquire)
            {
                if read == 0 {
                    return Err(ErrorKind::WouldBlock.into());
                }
                break;
            }
            match self.inner.read(&mut buf[read..]) {
                Ok(0) => {
                    self.clear_pending();
                    break;
                }
                Ok(len) => {
                    read += len;
                    self.clear_pending();
                    if !direct_demand {
                        break;
                    }
                }
                Err(error) => {
                    if resume_pending_read(readiness, &error)? {
                        continue;
                    }
                    self.clear_pending();
                    if read == 0 {
                        return Err(error);
                    }
                    self.read_error = Some(error);
                    break;
                }
            }
        }
        if read > 0 {
            self.byte_pos.fetch_add(read as u64, Ordering::Release);
        }
        Ok(read)
    }
}

fn resume_pending_read(
    readiness: Option<(&ReaderControl, u64)>,
    error: &Error,
) -> io::Result<bool> {
    if let Some((control, revision)) = readiness {
        if let Some(reason) = pending_input(error) {
            control.set_pending(reason);
            if !control.wait(revision) {
                return Err(Error::new(
                    ErrorKind::ConnectionAborted,
                    PendingReason::SessionRetired,
                ));
            }
            return Ok(true);
        }
        if error.kind() == ErrorKind::Interrupted
            && error
                .get_ref()
                .is_none_or(|inner| !inner.is::<PendingReason>())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn pending_input(error: &Error) -> Option<PendingReason> {
    if !matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) {
        return None;
    }
    let reason = error.get_ref().and_then(|inner| {
        inner
            .downcast_ref::<StreamPending>()
            .map(StreamPending::reason)
            .or_else(|| inner.downcast_ref::<PendingReason>().copied())
    });
    match reason {
        Some(reason @ (PendingReason::NotReady(_) | PendingReason::Retry)) => Some(reason),
        None if error.kind() == ErrorKind::WouldBlock => {
            Some(PendingReason::NotReady(NotReadyCause::SourcePending))
        }
        _ => None,
    }
}

impl<R: Seek> Seek for ReadSeekAdapter<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let range = self.range.as_ref();
        let origin = range.map_or(self.origin, |range| range.start);
        let validate = |target: Option<u64>| {
            target
                .filter(|pos| *pos >= origin && range.is_none_or(|range| *pos <= range.end))
                .ok_or(ErrorKind::InvalidInput)
        };
        let new_pos = match pos {
            SeekFrom::Current(_) | SeekFrom::End(_) if range.is_none() && origin == 0 => {
                self.inner.seek(pos)
            }
            SeekFrom::Current(offset) => {
                let current = self.inner.stream_position()?;
                validate(current.checked_add_signed(offset))?;
                if offset == 0 {
                    Ok(current)
                } else {
                    self.inner.seek(pos)
                }
            }
            SeekFrom::Start(offset) => self
                .inner
                .seek(SeekFrom::Start(validate(origin.checked_add(offset))?)),
            SeekFrom::End(offset) => {
                let end = range.map_or_else(|| self.byte_len.load(Ordering::Acquire), |r| r.end);
                if end == 0 && range.is_none() {
                    return Err(ErrorKind::Unsupported.into());
                }
                self.inner
                    .seek(SeekFrom::Start(validate(end.checked_add_signed(offset))?))
            }
        }?;
        let logical = new_pos.checked_sub(origin).ok_or(ErrorKind::InvalidInput)?;
        if !matches!(pos, SeekFrom::Current(0)) {
            self.read_error = None;
        }
        self.byte_pos.store(new_pos, Ordering::Release);
        Ok(logical)
    }
}

impl<R: Read + Seek + Send + Sync> MediaSource for ReadSeekAdapter<R> {
    fn byte_len(&self) -> Option<u64> {
        if let Some(range) = &self.range {
            return Some(range.end - range.start);
        }
        let len = self.byte_len.load(Ordering::Acquire);
        len.checked_sub(self.origin).filter(|_| len > 0)
    }

    fn is_seekable(&self) -> bool {
        self.seek_enabled.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, sync::mpsc};

    use kithara_stream::PendingReason;
    use kithara_test_utils::kithara;
    use symphonia_core::io::MediaSource;

    use super::*;

    #[kithara::test]
    #[case::current_before_origin((8, 8, 8, SeekFrom::Current(-1), None))]
    #[case::end_before_origin((8, 8, 8, SeekFrom::End(-9), None))]
    #[case::advanced_backward((8, 8, 12, SeekFrom::Current(-1), Some(11)))]
    #[case::advanced_query((8, 8, 12, SeekFrom::Current(0), Some(12)))]
    #[case::advanced_forward((8, 8, 12, SeekFrom::Current(1), Some(13)))]
    #[case::rewound_rejection((8, 13, 12, SeekFrom::Current(-5), None))]
    #[case::zero_backward((0, 0, 12, SeekFrom::Current(-1), Some(11)))]
    #[case::zero_query((0, 0, 12, SeekFrom::Current(0), Some(12)))]
    #[case::zero_forward((0, 0, 12, SeekFrom::Current(1), Some(13)))]
    fn relative_seeks(#[case] data: (u64, u64, u64, SeekFrom, Option<u64>)) {
        let (origin, cached, inner, seek, expected) = data;
        let mut source = Cursor::new(vec![0; 16]);
        source.set_position(origin);
        let mut adapter = ReadSeekAdapter::new(source, None, true).expect("source length");
        adapter.inner.set_position(inner);
        adapter.byte_pos.store(cached, Ordering::Release);
        adapter.read_error = Some(ErrorKind::WouldBlock.into());
        let actual = adapter.seek(seek).map_err(|error| error.kind());
        let expected = expected.ok_or(ErrorKind::InvalidInput);
        assert_eq!(actual, expected.map(|pos| pos - origin));
        let (physical, published) = expected.map_or((inner, cached), |pos| (pos, pos));
        assert_eq!(adapter.inner.position(), physical);
        assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), published);
        let pending = expected.is_err() || matches!(seek, SeekFrom::Current(0));
        assert_eq!(adapter.read_error.is_some(), pending);
    }

    struct PrefixErrorSource {
        cursor: Cursor<Vec<u8>>,
        error: Option<Error>,
        pending_read: Option<mpsc::Sender<Result<usize, ErrorKind>>>,
    }

    impl Read for PrefixErrorSource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.cursor.position() == 3
                && let Some(error) = self.error.take()
            {
                if let Some(pending_read) = &self.pending_read {
                    pending_read
                        .send(Err(error.kind()))
                        .expect("report pending input");
                }
                return Err(error);
            }
            let len = buf.len().min(3);
            self.cursor.read(&mut buf[..len])
        }
    }

    impl Seek for PrefixErrorSource {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.cursor.seek(position)
        }
    }

    fn prefix_error_adapter(
        controlled: bool,
        terminal: bool,
    ) -> ReadSeekAdapter<PrefixErrorSource> {
        let error = if terminal {
            Error::new(ErrorKind::UnexpectedEof, Error::from_raw_os_error(5))
        } else {
            Error::new(ErrorKind::WouldBlock, PendingReason::Retry)
        };
        let source = PrefixErrorSource {
            cursor: Cursor::new(vec![1, 2, 3, 4, 5, 6]),
            error: Some(error),
            pending_read: None,
        };
        let adapter = ReadSeekAdapter::new(source, None, true).expect("source length");
        if controlled {
            adapter.with_control(ReaderControl::new(None))
        } else {
            adapter
        }
    }

    #[kithara::test(native)]
    fn seek_interrupts_a_pending_read_without_retiring_the_adapter() {
        let mut adapter = prefix_error_adapter(true, false);
        adapter.seek(SeekFrom::Start(3)).unwrap();
        let (tx, rx) = mpsc::channel();
        adapter.inner.pending_read = Some(tx);
        let cursor = adapter.byte_pos_handle();
        let control = adapter.control.clone().unwrap();
        std::thread::scope(|scope| {
            let read = scope.spawn(|| adapter.read(&mut [0]));
            assert_eq!(rx.recv().unwrap(), Err(ErrorKind::WouldBlock));
            cursor.pending_seek.store(1, Ordering::Release);
            control.notify();
            assert_eq!(
                read.join().unwrap().unwrap_err().kind(),
                ErrorKind::WouldBlock
            );
        });
        cursor.pending_seek.store(0, Ordering::Release);
        adapter.seek(SeekFrom::Start(0)).unwrap();
        assert_eq!(adapter.read(&mut [0; 3]).unwrap(), 3);
    }

    #[kithara::test(native, cfg(feature = "symphonia"))]
    fn superseding_seek_preserves_rebuild_input_and_the_latest_generation() {
        let mut adapter = prefix_error_adapter(true, false);
        adapter.seek(SeekFrom::Start(3)).unwrap();
        let (tx, rx) = mpsc::channel();
        adapter.inner.pending_read = Some(tx);
        let cursor = adapter.byte_pos_handle();
        let control = adapter.control.clone().unwrap();
        std::thread::scope(|scope| {
            let read = scope.spawn(|| cursor.rebuild(|| adapter.read(&mut [0; 3])));
            assert_eq!(rx.recv().unwrap(), Err(ErrorKind::WouldBlock));
            cursor.pending_seek.store(2, Ordering::Release);
            control.notify();
            assert_eq!(read.join().unwrap().unwrap(), 3);
        });
        assert_eq!(cursor.pending_seek.load(Ordering::Acquire), 2);
        assert_eq!(
            adapter.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    #[kithara::test(native)]
    fn available_prefix_returns_before_waiting_for_future_input() {
        let (observed_tx, observed_rx) = mpsc::channel();
        let mut adapter = prefix_error_adapter(true, false);
        adapter.inner.pending_read = Some(observed_tx.clone());
        let control = adapter.control.as_ref().expect("input control").clone();
        let worker = std::thread::spawn(move || {
            let mut bytes = [0; 6];
            let result = adapter.read(&mut bytes);
            observed_tx
                .send(result.as_ref().copied().map_err(Error::kind))
                .expect("report returned prefix");
            (adapter, bytes, result)
        });

        let first = observed_rx.recv();
        control.cancel();
        let (adapter, bytes, result) = worker.join().expect("prefix reader joins");

        assert_eq!(
            first.expect("read progress observed"),
            Ok(3),
            "ready prefix must return before pending input is requested"
        );
        assert_eq!(result.expect("available prefix"), 3);
        assert_eq!(&bytes[..3], &[1, 2, 3]);
        assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 3);
    }

    fn assert_direct_read(range: Option<Range<u64>>) {
        let request_bytes = MediaSourceStreamOptions::default().buffer_len + 17;
        let source_bytes = (0..request_bytes + 128)
            .map(|index| u8::try_from(index % 251).expect("fixture byte"))
            .collect::<Vec<_>>();
        let expected = range.clone().unwrap_or(0..request_bytes as u64);
        let source = PrefixErrorSource {
            cursor: Cursor::new(source_bytes.clone()),
            error: None,
            pending_read: None,
        };
        let mut adapter = ReadSeekAdapter::new(source, None, true).expect("source length");
        if let Some(range) = range {
            adapter = adapter.with_range(range).expect("encoded source range");
        }
        let mut bytes = vec![0xa5; request_bytes];
        let start = usize::try_from(expected.start).expect("range start");
        let end = usize::try_from(expected.end).expect("range end");
        assert_eq!(
            adapter.read(&mut bytes).expect("direct native demand"),
            end - start,
            "direct demand must complete every short tail and clipped range"
        );
        assert_eq!(&bytes[..end - start], &source_bytes[start..end]);
        assert!(bytes[end - start..].iter().all(|byte| *byte == 0xa5));
        assert_eq!(
            adapter.byte_pos_handle().load(Ordering::Acquire),
            expected.end
        );
    }

    #[kithara::test]
    fn direct_reads_complete_short_tails() {
        assert_direct_read(None);
    }

    #[kithara::test]
    fn direct_reads_complete_clipped_ranges() {
        assert_direct_read(Some(5..4_096));
    }

    #[kithara::test]
    fn short_reads_preserve_the_consumed_prefix_and_exact_deferred_error() {
        for (controlled, terminal) in [(false, false), (false, true), (true, true)] {
            for reposition in [false, true] {
                let mut adapter = prefix_error_adapter(controlled, terminal);
                let expected_error = adapter.inner.error.as_ref().expect("source error");
                let expected_kind = expected_error.kind();
                let expected_identity =
                    std::ptr::from_ref(expected_error.get_ref().expect("owned error"));
                let mut bytes = [0; 6];
                assert_eq!(adapter.read(&mut bytes).expect("consumed prefix"), 3);
                assert_eq!(&bytes[..3], &[1, 2, 3]);
                assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 3);
                assert_eq!(adapter.read(&mut []).expect("empty read"), 0);
                assert!(adapter.seek(SeekFrom::Current(-4)).is_err());
                assert_eq!(adapter.stream_position().expect("observed position"), 3);
                if reposition {
                    assert_eq!(adapter.seek(SeekFrom::Start(0)).expect("reposition"), 0);
                    assert_eq!(adapter.read(&mut bytes).expect("repositioned prefix"), 3);
                    assert_eq!(&bytes[..3], &[1, 2, 3]);
                    assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 3);
                }
                let error = adapter
                    .read(&mut bytes)
                    .expect_err("source error after prefix");
                assert_eq!(error.kind(), expected_kind);
                assert!(std::ptr::eq(
                    expected_identity,
                    error.get_ref().expect("same owned error")
                ));
                if !terminal {
                    assert_eq!(
                        error
                            .get_ref()
                            .and_then(|error| error.downcast_ref::<PendingReason>()),
                        Some(&PendingReason::Retry)
                    );
                }
                assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 3);
                assert_eq!(adapter.read(&mut bytes).expect("remaining bytes"), 3);
                assert_eq!(&bytes[..3], &[4, 5, 6]);
                assert_eq!(adapter.read(&mut bytes).expect("physical EOF"), 0);
            }
            let mut adapter = prefix_error_adapter(controlled, terminal);
            let expected_error = adapter.inner.error.as_ref().expect("source error");
            let expected_kind = expected_error.kind();
            let expected_identity =
                std::ptr::from_ref(expected_error.get_ref().expect("owned error"));
            adapter.seek(SeekFrom::Start(3)).expect("error position");
            let mut bytes = [0; 6];
            let error = adapter.read(&mut bytes).expect_err("error before progress");
            assert_eq!(error.kind(), expected_kind);
            assert!(std::ptr::eq(
                expected_identity,
                error.get_ref().expect("same owned error")
            ));
            assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 3);
            assert_eq!(adapter.read(&mut bytes).expect("released source"), 3);
            assert_eq!(&bytes[..3], &[4, 5, 6]);
        }
    }

    #[kithara::test]
    fn direct_reads_preserve_deferred_errors_and_seek_boundaries() {
        for (controlled, terminal) in [(false, false), (false, true), (true, true)] {
            for reposition in [false, true] {
                let mut adapter = prefix_error_adapter(controlled, terminal);
                let expected_error = adapter.inner.error.as_ref().expect("source error");
                let expected_kind = expected_error.kind();
                let expected_identity =
                    std::ptr::from_ref(expected_error.get_ref().expect("owned error"));
                let mut bytes = vec![0; MediaSourceStreamOptions::default().buffer_len + 1];
                assert_eq!(adapter.read(&mut bytes).expect("consumed prefix"), 3);
                assert_eq!(&bytes[..3], &[1, 2, 3]);
                assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 3);
                assert_eq!(adapter.read(&mut []).expect("empty read"), 0);
                assert!(adapter.seek(SeekFrom::Current(-4)).is_err());
                assert_eq!(adapter.stream_position().expect("observed position"), 3);
                if reposition {
                    assert_eq!(adapter.seek(SeekFrom::Start(0)).expect("reposition"), 0);
                    assert_eq!(adapter.read(&mut bytes).expect("repositioned bytes"), 6);
                    assert_eq!(&bytes[..6], &[1, 2, 3, 4, 5, 6]);
                    assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 6);
                } else {
                    let error = adapter.read(&mut bytes).expect_err("deferred source error");
                    assert_eq!(error.kind(), expected_kind);
                    assert!(std::ptr::eq(
                        expected_identity,
                        error.get_ref().expect("same owned error")
                    ));
                    if !terminal {
                        assert_eq!(
                            error
                                .get_ref()
                                .and_then(|error| error.downcast_ref::<PendingReason>()),
                            Some(&PendingReason::Retry)
                        );
                    }
                    assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 3);
                    assert_eq!(adapter.read(&mut bytes).expect("remaining bytes"), 3);
                    assert_eq!(&bytes[..3], &[4, 5, 6]);
                    assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 6);
                }
                assert_eq!(adapter.read(&mut bytes).expect("physical EOF"), 0);
            }
        }
    }

    #[kithara::test]
    fn cancelled_input_is_terminal_while_transient_interruptions_still_resume() {
        let control = ReaderControl::new(None);
        let mut adapter = ReadSeekAdapter::new(Cursor::new(vec![1, 2]), None, true)
            .expect("source length")
            .with_control(control.clone());
        control.cancel();
        let error = adapter.read(&mut [0; 1]).expect_err("cancelled reader");
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
        assert_eq!(
            error
                .get_ref()
                .and_then(|source| source.downcast_ref::<PendingReason>()),
            Some(&PendingReason::SessionRetired)
        );
        assert_eq!(adapter.byte_pos_handle().load(Ordering::Acquire), 0);
        let interrupted = Error::new(ErrorKind::Interrupted, "temporary signal");
        let active = ReaderControl::new(None);
        assert!(
            resume_pending_read(Some((&active, active.revision())), &interrupted)
                .expect("ordinary interruption resumes")
        );
        let pending = Error::new(ErrorKind::WouldBlock, PendingReason::Retry);
        assert_eq!(
            resume_pending_read(Some((&control, control.revision())), &pending)
                .expect_err("retired pending read")
                .kind(),
            ErrorKind::ConnectionAborted
        );
    }

    #[kithara::test]
    fn ranged_input_keeps_seek_and_read_evidence_in_source_coordinates() {
        let mut adapter = ReadSeekAdapter::new(Cursor::new(vec![9, 8, 1, 2, 3, 7]), None, true)
            .expect("source length")
            .with_range(2..5)
            .expect("bounded encoded payload");
        assert_eq!(adapter.byte_len(), Some(3));
        let position = adapter.byte_pos_handle();
        let mut bytes = [0; 8];
        assert_eq!(adapter.read(&mut bytes).expect("read payload"), 3);
        assert_eq!(&bytes[..3], &[1, 2, 3]);
        assert_eq!(position.load(Ordering::Acquire), 5);
        assert_eq!(adapter.read(&mut bytes).expect("payload EOF"), 0);
        assert_eq!(adapter.seek(SeekFrom::Start(1)).expect("logical seek"), 1);
        assert_eq!(position.load(Ordering::Acquire), 3);
        assert_eq!(adapter.read(&mut bytes).expect("read suffix"), 2);
        assert_eq!(&bytes[..2], &[2, 3]);
        assert!(adapter.seek(SeekFrom::End(1)).is_err());
    }

    #[kithara::test]
    fn test_read_seek_adapter_byte_len() {
        let data = vec![0u8; 5000];
        let cursor = Cursor::new(data);
        let adapter = ReadSeekAdapter::new(cursor, None, false).expect("source length");

        assert_eq!(adapter.byte_len(), Some(5000));
        assert!(!adapter.is_seekable());
    }

    #[kithara::test(cfg(feature = "symphonia"))]
    fn seek_enabled_handle_turns_seeking_on() {
        let adapter =
            ReadSeekAdapter::new(Cursor::new(vec![0u8; 5000]), None, false).expect("source length");

        adapter.seek_enabled_handle().store(true, Ordering::Release);
        assert!(adapter.is_seekable());
    }

    #[kithara::test]
    fn test_read_seek_adapter_dynamic_update() {
        let data = vec![0u8; 1000];
        let cursor = Cursor::new(data);
        let adapter = ReadSeekAdapter::new(cursor, None, false).expect("source length");
        let handle = adapter.byte_len_handle();

        handle.store(0, Ordering::Release);
        assert_eq!(adapter.byte_len(), None);

        handle.store(2000, Ordering::Release);
        assert_eq!(adapter.byte_len(), Some(2000));
    }

    #[kithara::test]
    fn read_clears_stale_pending_on_eof_and_terminal_error() {
        let control = ReaderControl::new(None);
        let mut eof_adapter = ReadSeekAdapter::new(Cursor::new(Vec::<u8>::new()), None, true)
            .expect("source length")
            .with_control(control.clone());
        control.set_pending(PendingReason::Retry);
        assert_eq!(eof_adapter.read(&mut [0; 4]).expect("eof read"), 0);
        assert_eq!(control.pending_reason(), None);

        let mut error_adapter = prefix_error_adapter(true, true);
        let error_control = error_adapter
            .control
            .as_ref()
            .expect("input control")
            .clone();
        error_adapter
            .seek(SeekFrom::Start(3))
            .expect("error position");
        error_control.set_pending(PendingReason::Retry);
        let error = error_adapter
            .read(&mut [0; 4])
            .expect_err("terminal read error");
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
        assert_eq!(error_control.pending_reason(), None);
    }

    #[kithara::test]
    fn published_unknown_length_stays_owned_by_the_stream() {
        let length = Arc::new(AtomicU64::new(0));
        let adapter =
            ReadSeekAdapter::new(Cursor::new(vec![0u8; 1_000]), Some(length.clone()), false)
                .expect("source length");
        assert_eq!(adapter.byte_len(), None);
        assert_eq!(length.load(Ordering::Acquire), 0);
        length.store(2_000, Ordering::Release);
        assert_eq!(adapter.byte_len(), Some(2_000));
    }

    #[derive(Clone, Copy)]
    enum EndSeek {
        Refused,
        Moved,
        Stranded,
    }

    struct EndSeekSource {
        cursor: Cursor<Vec<u8>>,
        end_seek: EndSeek,
    }

    impl Read for EndSeekSource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.cursor.read(buf)
        }
    }

    impl Seek for EndSeekSource {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            match (position, self.end_seek) {
                (SeekFrom::End(_), EndSeek::Refused) => Err(Error::other("end seek refused")),
                (SeekFrom::End(offset), _) => {
                    self.cursor.seek(SeekFrom::End(offset))?;
                    Err(Error::other("end seek moved and failed"))
                }
                (SeekFrom::Start(_), EndSeek::Stranded) => Err(Error::other("cursor stranded")),
                _ => self.cursor.seek(position),
            }
        }
    }

    fn end_seek_source(end_seek: EndSeek, at: u64) -> EndSeekSource {
        let mut cursor = Cursor::new(vec![0; 16]);
        cursor.set_position(at);
        EndSeekSource { cursor, end_seek }
    }

    #[kithara::test]
    fn an_end_seek_refused_without_moving_leaves_the_cursor_and_the_length_unknown() {
        let adapter =
            ReadSeekAdapter::new(end_seek_source(EndSeek::Refused, 4), None, true).expect("open");
        assert_eq!(adapter.byte_len(), None);
        assert_eq!(adapter.origin, 4);
        assert_eq!(adapter.inner.cursor.position(), 4);
    }

    #[kithara::test]
    fn an_end_seek_that_moved_before_failing_puts_the_cursor_back() {
        let adapter =
            ReadSeekAdapter::new(end_seek_source(EndSeek::Moved, 4), None, true).expect("open");
        assert_eq!(adapter.byte_len(), None);
        assert_eq!(adapter.origin, 4);
        assert_eq!(adapter.inner.cursor.position(), 4);
    }

    #[kithara::test]
    fn an_end_seek_that_moved_and_cannot_be_undone_rejects_the_open() {
        assert!(
            ReadSeekAdapter::new(end_seek_source(EndSeek::Stranded, 4), None, true).is_err(),
            "a cursor left away from the entry position must not become the origin"
        );
    }

    #[kithara::test(cfg(feature = "symphonia"))]
    fn a_late_length_probe_puts_a_moved_cursor_back_or_fails() {
        let length = || Arc::new(AtomicU64::new(0));
        let mut adapter =
            ReadSeekAdapter::new(end_seek_source(EndSeek::Moved, 4), Some(length()), true)
                .expect("a shared length skips the probe");
        adapter.inner.cursor.set_position(6);
        adapter
            .resolve_byte_len()
            .expect("an unknown length is not an error");
        assert_eq!(adapter.inner.cursor.position(), 6);
        assert_eq!(adapter.byte_len(), None);

        let mut stranded =
            ReadSeekAdapter::new(end_seek_source(EndSeek::Stranded, 4), Some(length()), true)
                .expect("a shared length skips the probe");
        assert!(stranded.resolve_byte_len().is_err());
    }
}
