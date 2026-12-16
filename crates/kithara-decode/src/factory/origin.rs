use std::{
    io::{Read, Seek, SeekFrom},
    sync::atomic::{AtomicBool, Ordering},
};

use kithara_platform::sync::Arc;
use kithara_stream::ReaderControl;

use crate::traits::BoxedSource;

/// Stays armed until the open commits. The wrapped source seeks back to the
/// contract origin on drop while the hold is armed, including after a backend
/// has taken the source.
pub(super) struct OriginHold {
    armed: Option<Arc<AtomicBool>>,
    control: Option<ReaderControl>,
}

impl OriginHold {
    #[cfg(feature = "symphonia")]
    pub(super) const fn inactive() -> Self {
        Self {
            armed: None,
            control: None,
        }
    }

    pub(super) fn restore_flag(&self) -> Option<Arc<AtomicBool>> {
        self.armed.clone()
    }

    pub(super) fn commit(self) {
        if let Some(armed) = &self.armed {
            armed.store(false, Ordering::Release);
        }
    }
}

impl Drop for OriginHold {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            control.clear_parser_restore();
        }
    }
}

/// Puts the cursor back to the contract origin when an open that did not
/// commit drops it, even once this reader has been cancelled.
struct OriginSource {
    inner: BoxedSource,
    origin: u64,
    armed: Arc<AtomicBool>,
    control: ReaderControl,
}

pub(super) fn ensure_reader_control(slot: &mut Option<ReaderControl>) -> ReaderControl {
    slot.get_or_insert_with(|| ReaderControl::new(None)).clone()
}

pub(super) fn hold_contract_origin(
    source: BoxedSource,
    origin: u64,
    control: &ReaderControl,
) -> (BoxedSource, OriginHold) {
    let armed = Arc::new(AtomicBool::new(true));
    let source = Box::new(OriginSource {
        inner: source,
        origin,
        armed: Arc::clone(&armed),
        control: control.clone(),
    });
    (
        source,
        OriginHold {
            armed: Some(armed),
            control: Some(control.clone()),
        },
    )
}

impl Read for OriginSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Seek for OriginSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl Drop for OriginSource {
    fn drop(&mut self) {
        if self.armed.load(Ordering::Acquire) {
            let _retired = RetiredSeek::open(&self.control);
            let _ = self.inner.seek(SeekFrom::Start(self.origin));
        }
    }
}

/// Lets the seeks made while it lives reach a reader that is already
/// cancelled, which refuses every other seek.
struct RetiredSeek<'a>(&'a ReaderControl);

impl<'a> RetiredSeek<'a> {
    fn open(control: &'a ReaderControl) -> Self {
        control.begin_retired_seek();
        Self(control)
    }
}

impl Drop for RetiredSeek<'_> {
    fn drop(&mut self) {
        self.0.end_retired_seek();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{
        io::{self, Cursor, Error, ErrorKind, Read, Seek, SeekFrom},
        sync::atomic::{AtomicU64, Ordering},
    };

    use kithara_platform::sync::{Arc, CondvarGate};
    use kithara_resampler::NoResamplerBackend;
    use kithara_stream::PendingReason;
    use kithara_test_utils::kithara;
    #[cfg(feature = "symphonia")]
    use symphonia::{
        core::formats::{FormatOptions, FormatReader},
        default::formats::WavReader,
    };

    use super::*;
    use crate::{
        DecoderConfig,
        test_pools::{TestPools, pools},
    };

    /// Bytes a stalling source serves before it stalls: a `RIFF` header,
    /// short of the `fmt ` chunk a format reader needs next.
    const SERVED: u64 = 12;

    /// A WAV header without its `fmt ` chunk.
    const WAV_HEADER: [u8; 12] = *b"RIFF\x24\x00\x00\x00WAVE";

    /// Serves the first bytes, then waits like a shared stream until its
    /// reader is cancelled. Like a shared stream, it refuses a seek from a
    /// cancelled reader while no retired seek is in progress, and it reports
    /// where its cursor ends up.
    struct StallingSource {
        cursor: Cursor<Vec<u8>>,
        control: ReaderControl,
        stalled: Arc<CondvarGate<bool>>,
        landed: Arc<AtomicU64>,
    }

    impl Read for StallingSource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.cursor.position() >= SERVED {
                *self.stalled.lock() = true;
                self.stalled.notify_all();
                while self.control.wait(self.control.revision()) {}
                return Err(Error::new(
                    ErrorKind::ConnectionAborted,
                    PendingReason::SessionRetired,
                ));
            }
            let room = usize::try_from(SERVED - self.cursor.position())
                .expect("the served bound fits usize");
            let len = buf.len().min(room);
            self.cursor.read(&mut buf[..len])
        }
    }

    impl Seek for StallingSource {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            if self.control.is_cancelled() && !self.control.retired_seek() {
                return Err(Error::new(ErrorKind::ConnectionAborted, "cancelled seek"));
            }
            let at = self.cursor.seek(pos)?;
            self.landed.store(at, Ordering::Release);
            Ok(at)
        }
    }

    impl Drop for StallingSource {
        fn drop(&mut self) {
            self.landed.store(self.cursor.position(), Ordering::Release);
        }
    }

    fn stalling_source(
        control: &ReaderControl,
        stalled: &Arc<CondvarGate<bool>>,
        landed: &Arc<AtomicU64>,
        bytes: Vec<u8>,
    ) -> StallingSource {
        StallingSource {
            cursor: Cursor::new(bytes),
            control: control.clone(),
            stalled: Arc::clone(stalled),
            landed: Arc::clone(landed),
        }
    }

    #[kithara::test(native)]
    #[kithara::hang_watchdog]
    fn the_origin_hold_seeks_back_after_its_reader_is_cancelled() {
        let control = ReaderControl::new(None);
        let stalled = Arc::new(CondvarGate::new(false));
        let landed = Arc::new(AtomicU64::new(u64::MAX));
        let mut source = stalling_source(&control, &stalled, &landed, vec![0; 64]);
        source.cursor.set_position(3);
        let (mut source, _hold) = hold_contract_origin(Box::new(source), 3, &control);
        assert_eq!(
            source
                .seek(SeekFrom::Start(20))
                .expect("seek before the cancel"),
            20
        );
        control.cancel();
        drop(source);
        assert_eq!(landed.load(Ordering::Acquire), 3);
        assert!(!control.retired_seek(), "the window closes with the seek");
    }

    #[cfg(feature = "symphonia")]
    #[kithara::test(native)]
    #[kithara::hang_watchdog]
    fn an_open_cancelled_while_the_format_reader_reads_its_header_restores_the_origin() {
        let control = ReaderControl::new(None);
        let stalled = Arc::new(CondvarGate::new(false));
        let landed = Arc::new(AtomicU64::new(u64::MAX));
        let source = Box::new(stalling_source(
            &control,
            &stalled,
            &landed,
            WAV_HEADER.to_vec(),
        ));
        let (source, hold) = hold_contract_origin(source, 0, &control);
        let canceller = kithara_platform::thread::spawn_named("kithara-cancel-open", {
            let control = control.clone();
            let stalled = Arc::clone(&stalled);
            move || {
                let mut entered = stalled.lock();
                while !*entered {
                    entered = stalled.wait(entered);
                }
                drop(entered);
                control.cancel();
            }
        });
        let mut config: DecoderConfig<NoResamplerBackend, TestPools> =
            DecoderConfig::builder().pools(pools()).build();
        config.reader_control = Some(control.clone());
        let opened = super::super::reader::open_reader(
            source,
            &mut config,
            None,
            crate::TrackMetadata::default(),
            hold.restore_flag(),
            |mss| {
                WavReader::try_new(mss, FormatOptions::default())
                    .map_err(crate::DecodeError::backend)
                    .map(|reader| Box::new(reader) as Box<dyn FormatReader>)
            },
        );
        canceller.join().expect("the canceller finishes");
        assert!(opened.is_err(), "a cancelled open fails");
        assert!(*stalled.lock(), "the open was cancelled mid-header");
        assert_eq!(
            landed.load(Ordering::Acquire),
            0,
            "a cancelled open leaves the cursor at the contract origin"
        );
        assert!(!control.retired_seek(), "the window closes with the seek");
    }
}
