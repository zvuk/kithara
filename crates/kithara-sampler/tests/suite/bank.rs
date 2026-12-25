use std::num::NonZeroUsize;

use kithara_audio::{AudioRead, mock::TestPcmReader};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_sampler::{AdmitError, Clip, Load, LoadError, Loader, Progress};
use kithara_signal::{AudioSpec, SignalError};
use kithara_test_utils::{
    CancelOnDrop, bufpool::pools, cancel_token, cancel_token_cancelled, kithara,
};

use super::support::{RAMP, RATE, count, hz, mono_clip, mono_pcm};

fn ramp(frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|f| f32::from(u16::try_from(f).expect("invariant: u16")))
        .collect()
}

fn reader(frames: usize) -> TestPcmReader {
    TestPcmReader::with_samples(AudioSpec::mono(hz(RATE)), ramp(frames))
}

fn at_frame(frame: usize) -> Duration {
    let spec = AudioSpec::mono(hz(RATE));
    spec.duration_for(u64::try_from(frame).expect("invariant: u64"))
        .expect("invariant: dur")
}

fn load_range(start: usize, frames: usize, budget: usize) -> Load {
    let b = Load::new(count(budget)).with_start(at_frame(start));
    b.with_frames(count(frames))
}

fn load_all(mut loader: Loader, rd: &mut TestPcmReader) -> Result<Clip, LoadError> {
    loop {
        match loader.step(rd)? {
            Progress::Ready(clip) => return Ok(clip),
            Progress::Pending(next) => loader = next,
        }
    }
}

fn expect_cancel(cancel: CancelToken) {
    let mut rd = reader(8);
    let ld = Load::new(count(8)).open(&mut rd, &pools(), cancel);
    assert!(matches!(
        ld.expect("invariant: open").step(&mut rd),
        Err(LoadError::Cancelled)
    ));
}

#[kithara::test]
fn resident_admission_and_slice_contracts() {
    let mut pcm = mono_pcm(&RAMP, hz(RATE));
    let clip = Clip::try_new(Arc::clone(&pcm)).expect("invariant: clip");
    assert!(Arc::ptr_eq(clip.pcm(), &pcm) && Arc::get_mut(&mut pcm).is_none());
    let mut refs = Arc::strong_count(&pcm);
    for (s, e) in [(0, 4), (2, 6), (4, 8)] {
        let sl = clip.slice(s..e).expect("invariant: slice");
        refs += 1;
        assert!(Arc::ptr_eq(sl.clip().pcm(), &pcm) && Arc::strong_count(&pcm) == refs);
        assert_eq!(sl.region(), s..e);
    }
    let empty = Clip::try_new(mono_pcm(&[], hz(RATE))).expect_err("invariant: empty");
    assert_eq!(empty, AdmitError::Empty);
    for (frame, sample) in [(3, f32::NAN), (0, f32::INFINITY)] {
        let mut p = mono_pcm(&RAMP, hz(RATE));
        Arc::get_mut(&mut p)
            .expect("invariant: u")
            .channel_mut(0)
            .expect("invariant: m")[frame] = sample;
        assert_eq!(
            Clip::try_new(p).expect_err("invariant: nf"),
            AdmitError::NonFinite { channel: 0, frame }
        );
    }
    let clip = mono_clip(&RAMP, hz(RATE));
    for (s, e) in [(5, 3), (0, 9)] {
        let err = clip.slice(s..e).expect_err("invariant: bad");
        assert_eq!((err.start(), err.end(), err.frames()), (s, e, 8));
    }
}

#[kithara::test]
fn loader_budget_range_cancel_and_reader_contracts(
    cancel_token: CancelToken,
    cancel_token_cancelled: CancelToken,
) {
    let tk = cancel_token;
    let open = |l: Load, rd: &mut TestPcmReader, c: CancelToken| {
        l.open(rd, &pools(), c).expect("invariant: open")
    };
    let mut rd = TestPcmReader::with_samples(AudioSpec::stereo(hz(RATE)), vec![0.0]);
    let ov = Load::new(NonZeroUsize::MAX).with_frames(NonZeroUsize::MAX);
    let err = ov.open(&mut rd, &pools(), tk.clone());
    assert!(matches!(
        err,
        Err(LoadError::Signal(SignalError::SampleCountOverflow { .. }))
    ));
    let mut rd = reader(8);
    let err = load_range(0, 2000, 1000).open(&mut rd, &pools(), tk.clone());
    assert!(matches!(err, Err(LoadError::Budget { budget: 1000 })));
    assert_eq!(rd.position(), Duration::ZERO);
    let mut rd = reader(3000);
    let ld = open(Load::new(count(1000)), &mut rd, tk.clone());
    assert!(matches!(
        ld.step(&mut rd),
        Err(LoadError::Budget { budget: 1000 })
    ));
    let mut rd = reader(5000);
    let full = load_all(open(Load::new(count(5000)), &mut rd, tk.clone()), &mut rd)
        .expect("invariant: full");
    assert_eq!(full.pcm().frames().get(), 5000);
    assert_eq!(full.pcm().channel(0).expect("invariant: m"), ramp(5000));
    let mut rd = reader(10_000);
    let sub = load_all(
        open(load_range(2400, 1200, 1200), &mut rd, tk.clone()),
        &mut rd,
    )
    .expect("invariant: range");
    assert_eq!(
        (sub.pcm().frames().get(), rd.position()),
        (1200, at_frame(3600))
    );
    assert_eq!(
        sub.pcm().channel(0).expect("invariant: m"),
        &ramp(10_000)[2400..3600]
    );
    expect_cancel(cancel_token_cancelled);
    let guard = CancelOnDrop::new();
    let tok = guard.token();
    drop(guard);
    expect_cancel(tok);
    let (mut first, mut second) = (reader(16), reader(16));
    let ld1 = open(load_range(2, 4, 4), &mut first, tk.clone());
    load_all(ld1, &mut first).expect("invariant: r1");
    assert_eq!(second.position(), Duration::ZERO);
    let got =
        load_all(open(Load::new(count(16)), &mut second, tk), &mut second).expect("invariant: r2");
    assert_eq!(got.pcm().channel(0).expect("invariant: m"), ramp(16));
}
