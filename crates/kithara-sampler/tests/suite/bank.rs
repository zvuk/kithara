use std::num::NonZeroUsize;

use kithara_assets::{
    AcquisitionResult, AssetReader, AssetStore, ReadSide, StorageBackend, WriteSide,
};
use kithara_audio::{
    AudioControl, AudioRead, AudioReadError, PendingReason, ReadOutcome, SeekOutcome,
    mock::{MockReader, TestPcmReader},
};
use kithara_file::{FileConfig, FileSrc};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_sampler::{AdmitError, Clip, DfdError, DfdSlice, Load, LoadError, Progress};
use kithara_signal::{AudioSpec, SignalError};
use kithara_test_utils::{
    CancelOnDrop,
    bufpool::{TestPools, pools, pools_with_budget},
    cancel_token, cancel_token_cancelled, kithara,
};

use super::support::{RAMP, RATE, count, hz, mono_pcm};

fn at(frame: u64) -> Duration {
    AudioSpec::mono(hz(RATE))
        .duration_for(frame)
        .expect("fixture time")
}

#[kithara::test]
fn resident_admission_and_slice_contracts() -> Result<(), Box<dyn std::error::Error>> {
    let mut pcm = mono_pcm(&RAMP, hz(RATE));
    let clip = Clip::try_new(Arc::clone(&pcm))?;
    assert!(Arc::ptr_eq(clip.pcm(), &pcm) && Arc::get_mut(&mut pcm).is_none());
    let slices = [clip.slice(0..4)?, clip.slice(2..6)?, clip.slice(4..8)?];
    assert_eq!(Arc::strong_count(&pcm), 5);
    for (slice, start) in slices.iter().zip([0, 2, 4]) {
        assert!(Arc::ptr_eq(slice.clip().pcm(), &pcm));
        assert_eq!(slice.region(), start..start + 4);
    }
    let empty = Clip::try_new(mono_pcm(&[], hz(RATE))).expect_err("empty");
    assert_eq!(empty, AdmitError::Empty);
    for (frame, sample) in [(3, f32::NAN), (0, f32::INFINITY)] {
        let mut p = mono_pcm(&RAMP, hz(RATE));
        Arc::get_mut(&mut p).expect("unique").channel_mut(0)?[frame] = sample;
        let err = Clip::try_new(p).expect_err("invalid PCM");
        assert_eq!(err, AdmitError::NonFinite { channel: 0, frame });
    }
    for (s, e) in [(5, 3), (0, 9)] {
        let err = clip.slice(s..e).expect_err("invalid range");
        assert_eq!((err.start(), err.end(), err.frames()), (s, e, 8));
    }
    let max = usize::try_from(i64::MAX).unwrap_or(usize::MAX);
    let wide = DfdSlice::try_new(clip.clone(), 0, max, None)?;
    assert_eq!(wide.total_frames(), max);
    let rest = max.checked_add(1).map(|frames| (0, frames));
    for (start, total) in [(usize::MAX, 8)].into_iter().chain(rest) {
        let err = DfdSlice::try_new(clip.clone(), start, total, None);
        assert_eq!(err.expect_err("overflow"), DfdError::SourceOverflow);
    }
    Ok(())
}

#[kithara::test]
fn loader_budget_range_and_cancel(
    cancel_token: CancelToken,
    cancel_token_cancelled: CancelToken,
) -> Result<(), LoadError> {
    let region = pools();
    let mut rd = MockReader::misreported_duration(AudioSpec::stereo(hz(RATE)), 1, &[0; 4]);
    let open = |load: Load, rd: &mut TestPcmReader| load.open(rd, &region, cancel_token.clone());
    let overflow = Load::new(NonZeroUsize::MAX).open(&mut rd, &region, cancel_token.clone());
    assert!(matches!(
        overflow,
        Err(LoadError::Signal(SignalError::SampleCountOverflow { .. }))
    ));
    let samples: Vec<_> = (0..5000u16).map(f32::from).collect();
    let mut mono = TestPcmReader::with_samples(AudioSpec::mono(hz(RATE)), samples.clone());
    let short = Load::new(count(1000));
    let invalid = open(short.with_frames(count(2000)), &mut mono);
    let excess = open(short, &mut mono)?.step(&mut mono);
    assert!(matches!(invalid, Err(LoadError::Budget { budget: 1000 })));
    assert!(matches!(excess, Err(LoadError::Budget { budget: 1000 })));
    let sub = short.with_start(at(2401)).with_frames(count(1000));
    let Progress::Ready(clip) = open(sub, &mut mono)?.step(&mut mono)? else {
        panic!("ready")
    };
    assert_eq!(clip.pcm().channel(0)?, &samples[2401..3401]);
    assert_eq!(mono.position(), at(3401));
    let cancelled = short.open(&mut mono, &region, cancel_token_cancelled);
    assert!(matches!(cancelled, Err(LoadError::Cancelled)));
    assert_eq!(mono.position(), at(3401));
    let full = Load::new(count(5000));
    let Progress::Ready(clip) = open(full, &mut mono)?.step(&mut mono)? else {
        panic!("ready")
    };
    assert_eq!(clip.pcm().channel(0)?, samples);
    let guard = CancelOnDrop::new();
    let loader = short.open(&mut mono, &region, guard.token())?;
    drop(guard);
    assert!(matches!(loader.step(&mut mono), Err(LoadError::Cancelled)));
    let changed = open(short, &mut mono)?.step(&mut rd);
    assert!(matches!(changed, Err(LoadError::FormatChanged)));
    let partial = short.open(&mut rd, &region, cancel_token)?.step(&mut rd);
    assert!(matches!(
        partial,
        Err(LoadError::Signal(SignalError::IncompleteFrame { .. }))
    ));
    Ok(())
}

struct Cursor {
    bytes: AssetReader<TestPools>,
    pos: Option<u64>,
}

impl AudioControl for Cursor {
    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.pos = None;
        Ok(SeekOutcome::Pending {
            target,
            reason: kithara_stream::PendingReason::Retry,
        })
    }
}

impl AudioRead for Cursor {
    fn spec(&self) -> AudioSpec {
        AudioSpec::mono(hz(RATE))
    }

    fn position(&self) -> Duration {
        at(self.pos.unwrap_or_default())
    }

    fn read_planar<'a>(
        &mut self,
        out: &'a mut [&'a mut [f32]],
    ) -> Result<ReadOutcome, AudioReadError> {
        self.read(out[0])
    }

    fn read(&mut self, out: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
        let Some(pos) = self.pos else {
            self.pos = Some(0);
            return Ok(ReadOutcome::Pending {
                position: at(0),
                reason: PendingReason::Buffering,
            });
        };
        let mut byte = [0];
        assert_eq!(self.bytes.read_at(pos, &mut byte).expect("committed"), 1);
        out[0] = f32::from(byte[0]);
        self.pos = Some(pos + 1);
        Ok(ReadOutcome::Frames {
            position: self.position(),
            count: count(1),
            source_span: None,
        })
    }
}

#[kithara::test]
fn shared_resource_pending_preroll(
    cancel_token: CancelToken,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = AssetStore::builder(pools()).backend(StorageBackend::Memory);
    let store = store.build();
    let src = FileSrc::Remote("https://example.invalid/shared.pcm".parse()?);
    let file = FileConfig::for_src(src).store(store.clone()).build();
    let key = file.resource_key()?;
    let AcquisitionResult::Pending(writer) = store.acquire_resource(&key, None)? else {
        panic!("fresh key")
    };
    writer.write_at(0, &[1; 256])?;
    writer.write_at(256, &[2, 3, 4, 5])?;
    let bytes = writer.commit(Some(260))?;
    let mut deck = Cursor {
        bytes,
        pos: Some(0),
    };
    let AcquisitionResult::Ready(bytes) = store.acquire_resource(&key, None)? else {
        panic!("reuse")
    };
    let mut rd = Cursor {
        bytes,
        pos: Some(0),
    };
    let region = pools_with_budget(128);
    let load = Load::new(count(4)).with_frames(count(4));
    let load = load.with_start(at(256));
    let loader = load.open(&mut rd, &region, cancel_token)?;
    assert!(region.stats().allocated_bytes >= 4 * size_of::<f32>());
    let Progress::Pending(loader) = loader.step(&mut rd)? else {
        panic!("pending")
    };
    let mut first = [0.0];
    deck.read(&mut first)?;
    let Progress::Ready(clip) = loader.step(&mut rd)? else {
        panic!("ready")
    };
    assert_eq!(clip.pcm().channel(0)?, &[2.0, 3.0, 4.0, 5.0]);
    let pos = (first, deck.position(), rd.position());
    assert_eq!(pos, ([1.0], at(1), at(260)));
    Ok(())
}
