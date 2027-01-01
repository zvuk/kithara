#![cfg(not(target_arch = "wasm32"))]

use std::{io, num::NonZeroUsize};

use kithara_output::LiveOutput;
use kithara_platform::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use kithara_test_utils::{bufpool::pools, kithara};
use kithara_worker::{Worker, WorkerConfig};

use super::{LiveRecorder, LiveRecordingHandle, RecordingOutput};
use crate::{LiveRecordingConfig, PartSinkFactory, RecordingConfig, RecordingSink};

#[derive(Clone, Default)]
struct Parts(Arc<Mutex<Vec<Vec<u8>>>>);

struct TestFactory {
    parts: Parts,
}

impl PartSinkFactory for TestFactory {
    type Sink = TestSink;

    fn open(&mut self, _part: u64) -> Result<Self::Sink, io::Error> {
        Ok(TestSink {
            bytes: Vec::new(),
            parts: self.parts.clone(),
        })
    }
}

struct TestSink {
    parts: Parts,
    bytes: Vec<u8>,
}

impl RecordingSink for TestSink {
    type Error = io::Error;
    type Output = ();

    fn abort(&mut self) {
        self.bytes.clear();
    }

    fn commit(&mut self, final_len: u64) -> Result<Self::Output, Self::Error> {
        let final_len = usize::try_from(final_len).map_err(io::Error::other)?;
        self.bytes.truncate(final_len);
        self.parts.0.lock().push(self.bytes.clone());
        Ok(())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        let offset = usize::try_from(offset).map_err(io::Error::other)?;
        let end = offset
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("test sink length overflow"))?;
        self.bytes.resize(self.bytes.len().max(end), 0);
        self.bytes[offset..end].copy_from_slice(bytes);
        Ok(())
    }
}

fn start() -> (RecordingOutput, LiveRecordingHandle, Parts) {
    let parts = Parts::default();
    let config = LiveRecordingConfig::builder(
        Worker::new(WorkerConfig::new()),
        pools(),
        TestFactory {
            parts: parts.clone(),
        },
    )
    .recording(RecordingConfig::builder().build())
    .buffer_frames(NonZeroUsize::new(32).expect("buffer"))
    .tick_frames(NonZeroUsize::new(8).expect("tick"))
    .build();
    let (output, handle) = LiveRecorder::start(config).expect("start live recorder");
    (output, handle, parts)
}

fn wav_samples(bytes: &[u8]) -> Vec<f32> {
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(&bytes[36..40], b"data");
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().expect("WAV data length"));
    let data_len = usize::try_from(data_len).expect("WAV data length fits");
    assert_eq!(bytes.len(), 44 + data_len);
    bytes[44..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|sample| f32::from_le_bytes(*sample))
        .collect()
}

fn finish(handle: &LiveRecordingHandle) {
    if let Some(result) = handle.finish() {
        result.expect("finish live recorder");
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(result) = handle.take_result() {
            result.expect("finish live recorder");
            return;
        }
        assert!(Instant::now() < deadline, "live recorder did not finish");
        thread::yield_now();
    }
}

fn bounded_peaks(samples: &[f32]) -> [f32; 2] {
    let (pairs, _) = samples.as_chunks::<2>();
    pairs.iter().fold([0.0_f32; 2], |peaks, [left, right]| {
        [
            peaks[0].max(left.abs().min(1.0)),
            peaks[1].max(right.abs().min(1.0)),
        ]
    })
}

#[kithara::test(native)]
fn post_gain_peaks_follow_unequal_channels_gain_and_full_scale() {
    let (mut output, handle, parts) = start();
    assert_eq!(handle.status().peaks, [0.0; 2]);

    output.write_stereo(2, &[0.25, -0.5], &[0.75, 0.125]);
    assert_eq!(handle.status().peaks, [0.5, 0.75]);
    assert!(!handle.status().clipped);

    handle.set_pre_gain(2.0);
    output.write_stereo(2, &[0.2, -0.1], &[0.3, -0.4]);
    assert_eq!(handle.status().peaks, [0.4, 0.8]);
    assert!(!handle.status().clipped);

    handle.set_pre_gain(0.5);
    output.write_stereo(1, &[0.8], &[-0.6]);
    assert_eq!(handle.status().peaks, [0.4, 0.3]);

    handle.set_pre_gain(1.0);
    output.write_stereo(1, &[1.0], &[-1.0]);
    assert_eq!(handle.status().peaks, [1.0, 1.0]);
    assert!(handle.status().clipped);

    handle.set_pre_gain(2.0);
    output.write_stereo(1, &[0.75], &[-0.25]);
    assert_eq!(handle.status().peaks, [1.0, 0.5]);
    assert!(handle.status().clipped);

    finish(&handle);
    let recorded = parts.0.lock().concat();
    let pcm = wav_samples(&recorded);
    assert_eq!(
        pcm,
        [
            0.25, 0.75, -0.5, 0.125, 0.4, 0.6, -0.2, -0.8, 0.4, -0.3, 1.0, -1.0, 1.5, -0.5
        ]
    );
    assert_eq!(bounded_peaks(&pcm[..4]), [0.5, 0.75]);
    assert_eq!(bounded_peaks(&pcm[4..8]), [0.4, 0.8]);
    assert_eq!(bounded_peaks(&pcm[8..10]), [0.4, 0.3]);
    assert_eq!(bounded_peaks(&pcm[10..12]), [1.0, 1.0]);
    assert_eq!(bounded_peaks(&pcm[12..]), [1.0, 0.5]);
    assert_eq!(handle.status().peaks, [1.0, 0.5]);
}
