use std::{
    io, mem,
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use kithara_encode::EncodeConfig;
use kithara_output::{LiveOutput, OutputGroup};
use kithara_platform::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use kithara_record::{
    LiveRecorder, LiveRecordingConfig, LiveRecordingError, LiveRecordingHandle,
    LiveRecordingReport, PartCommitted, PartCommittedCallback, PartSinkFactory, RecordingConfig,
    RecordingOutput, RecordingSink,
};
use kithara_signal::AudioSpec;
use kithara_test_fixtures::unit_fixtures::{record_labels, record_signed};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_worker::{Worker, WorkerConfig};

#[derive(Clone, Default)]
struct Parts(Arc<Mutex<Vec<Vec<u8>>>>);

impl Parts {
    fn take(&self) -> Vec<Vec<u8>> {
        mem::take(&mut *self.0.lock())
    }
}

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

fn write<O: LiveOutput>(output: &mut O, frames: &[f32]) {
    let (pairs, _) = frames.as_chunks::<2>();
    let left: Vec<_> = pairs.iter().map(|[left, _]| *left).collect();
    let right: Vec<_> = pairs.iter().map(|[_, right]| *right).collect();
    output.write_stereo(frames.len() / 2, &left, &right);
}

fn wav_samples(bytes: &[u8]) -> Vec<f32> {
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(&bytes[36..40], b"data");
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().expect("WAV data length"));
    assert_eq!(bytes.len(), 44 + data_len as usize);
    bytes[44..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|sample| f32::from_le_bytes(*sample))
        .collect()
}

fn wait_parts(handle: &LiveRecordingHandle, parts: u64) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while handle.status().parts < parts {
        assert!(
            Instant::now() < deadline,
            "live recorder did not commit {parts} parts"
        );
        thread::yield_now();
    }
}

fn wav_sample_rate(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[24..28].try_into().expect("WAV sample rate"))
}

enum LiveStep {
    Write(usize, usize),
    Cut,
    Reconfigure(u32),
}

fn stereo_recording(sample_rate: u32) -> RecordingConfig {
    RecordingConfig::builder()
        .encode(
            EncodeConfig::builder()
                .sample_rate(sample_rate)
                .channels(2)
                .build(),
        )
        .build()
}

fn wait_result(handle: &LiveRecordingHandle) -> Result<LiveRecordingReport, LiveRecordingError> {
    handle.finish().unwrap_or_else(|| wait_terminal(handle))
}

fn wait_terminal(handle: &LiveRecordingHandle) -> Result<LiveRecordingReport, LiveRecordingError> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(result) = handle.take_result() {
            return result;
        }
        assert!(Instant::now() < deadline, "live recorder did not finish");
        thread::yield_now();
    }
}

#[kithara::test(native)]
fn manual_cut_and_rotation_publish_exact_independent_parts(record_labels: Vec<f32>) {
    let rows = [
        (
            Some(NonZeroU64::new(4).expect("test rotation frames")),
            vec![
                LiveStep::Write(0, 6),
                LiveStep::Cut,
                LiveStep::Write(6, 12),
                LiveStep::Write(12, 18),
            ],
            9,
            vec![
                (record_labels[..6].to_vec(), 48_000),
                (record_labels[6..14].to_vec(), 48_000),
                (record_labels[14..18].to_vec(), 48_000),
            ],
        ),
        (
            None,
            vec![
                LiveStep::Write(0, 6),
                LiveStep::Reconfigure(44_100),
                LiveStep::Write(6, 12),
            ],
            6,
            vec![
                (record_labels[..6].to_vec(), 48_000),
                (record_labels[6..12].to_vec(), 44_100),
            ],
        ),
    ];
    for (rotation_frames, steps, frames, expected) in rows {
        let parts = Parts::default();
        let config = LiveRecordingConfig::builder(
            Worker::new(WorkerConfig::new()),
            pools(),
            TestFactory {
                parts: parts.clone(),
            },
        )
        .recording(stereo_recording(48_000))
        .buffer_frames(NonZeroUsize::new(32).expect("test buffer frames"))
        .tick_frames(NonZeroUsize::new(8).expect("test tick frames"))
        .maybe_rotation_frames(rotation_frames)
        .build();
        let (mut output, handle) = LiveRecorder::start(config).expect("start live recorder");

        for step in steps {
            match step {
                LiveStep::Write(start, end) => write(&mut output, &record_labels[start..end]),
                LiveStep::Cut => handle.cut(),
                LiveStep::Reconfigure(rate) => output.reconfigure(AudioSpec::stereo(
                    NonZeroU32::new(rate).expect("test sample rate"),
                )),
            }
        }
        let report = wait_result(&handle).expect("finish live recorder");

        assert_eq!(report.frames, frames);
        assert_eq!(
            report.parts,
            u64::try_from(expected.len()).expect("part count fits in u64")
        );
        let parts = parts.take();
        assert_eq!(parts.len(), expected.len());
        for (part, (samples, rate)) in parts.iter().zip(&expected) {
            assert_eq!(wav_samples(part), *samples);
            assert_eq!(wav_sample_rate(part), *rate);
        }
    }
}

#[derive(Clone)]
struct Lifecycle {
    aborted: Arc<AtomicBool>,
    gate: Arc<Mutex<()>>,
    opened: Arc<AtomicBool>,
}

struct LifecycleFactory {
    lifecycle: Lifecycle,
    fail_write: bool,
}

impl PartSinkFactory for LifecycleFactory {
    type Sink = LifecycleSink;

    fn open(&mut self, _part: u64) -> Result<Self::Sink, io::Error> {
        self.lifecycle.opened.store(true, Ordering::Release);
        let _held = self.lifecycle.gate.lock();
        Ok(LifecycleSink {
            fail_write: self.fail_write,
            lifecycle: self.lifecycle.clone(),
        })
    }
}

struct LifecycleSink {
    lifecycle: Lifecycle,
    fail_write: bool,
}

impl RecordingSink for LifecycleSink {
    type Error = io::Error;
    type Output = ();

    fn abort(&mut self) {
        self.lifecycle.aborted.store(true, Ordering::Release);
    }

    fn commit(&mut self, _final_len: u64) -> Result<Self::Output, Self::Error> {
        Ok(())
    }

    fn write_at(&mut self, _offset: u64, _bytes: &[u8]) -> Result<(), Self::Error> {
        if self.fail_write {
            return Err(io::Error::other("injected sink failure"));
        }
        Ok(())
    }
}

fn lifecycle() -> Lifecycle {
    Lifecycle {
        aborted: Arc::new(AtomicBool::new(false)),
        gate: Arc::new(Mutex::new(())),
        opened: Arc::new(AtomicBool::new(false)),
    }
}

fn wait_true(value: &AtomicBool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !value.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "{message}");
        thread::yield_now();
    }
}

#[kithara::test(native)]
fn dropping_the_handle_during_open_aborts_without_a_commit() {
    for keep_output in [true, false] {
        let worker = Worker::new(WorkerConfig::new());
        let lifecycle = lifecycle();
        let commits = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&commits);
        let callback: PartCommittedCallback = Arc::new(move |_| {
            observed.fetch_add(1, Ordering::Release);
        });
        let config = LiveRecordingConfig::builder(
            worker.clone(),
            pools(),
            LifecycleFactory {
                lifecycle: lifecycle.clone(),
                fail_write: false,
            },
        )
        .on_part_committed(callback)
        .build();
        let (mut output, handle) = LiveRecorder::start(config).expect("start live recorder");
        let held = lifecycle.gate.lock();
        output.write_stereo(1, &[0.25], &[-0.25]);
        wait_true(&lifecycle.opened, "recorder did not enter open");
        drop(handle);
        let retained = keep_output.then_some(output);
        drop(held);
        wait_true(&lifecycle.aborted, "cancelled recording did not abort");
        worker.shutdown();
        assert_eq!(commits.load(Ordering::Acquire), 0);
        drop(retained);
    }
}

#[kithara::test(native)]
fn bounded_overflow_aborts_the_open_part(record_signed: Vec<f32>) {
    let lifecycle = lifecycle();
    let config = LiveRecordingConfig::builder(
        Worker::new(WorkerConfig::new()),
        pools(),
        LifecycleFactory {
            lifecycle: lifecycle.clone(),
            fail_write: false,
        },
    )
    .buffer_frames(NonZeroUsize::MIN)
    .tick_frames(NonZeroUsize::MIN)
    .build();
    let (mut output, handle) = LiveRecorder::start(config).expect("start live recorder");

    write(&mut output, &record_signed[..2]);
    wait_true(&lifecycle.opened, "recorder did not open its first part");
    write(&mut output, &record_signed[2..6]);

    let result = wait_result(&handle);
    assert!(
        matches!(
            result,
            Err(LiveRecordingError::BufferOverflow { buffer_frames: 1 })
        ),
        "unexpected overflow result: {result:?}"
    );
    assert!(lifecycle.aborted.load(Ordering::Acquire));
}

struct OverflowOnOpen {
    rates: &'static [u32],
    output: Arc<Mutex<Option<RecordingOutput>>>,
    factory: TestFactory,
    queued: bool,
}

impl PartSinkFactory for OverflowOnOpen {
    type Sink = TestSink;

    fn open(&mut self, part: u64) -> Result<Self::Sink, io::Error> {
        let mut output = self.output.lock().take().expect("first accepted block");
        if self.queued {
            output.write_stereo(1, &[0.25], &[-0.25]);
        }
        for &rate in self.rates {
            output.reconfigure(AudioSpec::stereo(NonZeroU32::new(rate).expect("rate")));
        }
        output.write_stereo(2, &[0.2; 2], &[-0.2; 2]);
        drop(output);
        self.factory.open(part)
    }
}

fn overflow_during_open(
    rotation: Option<NonZeroU64>,
    rates: &'static [u32],
    queued: bool,
) -> LiveRecordingError {
    let parts = Parts::default();
    let slot = Arc::new(Mutex::new(None));
    let factory = OverflowOnOpen {
        rates,
        queued,
        output: Arc::clone(&slot),
        factory: TestFactory {
            parts: parts.clone(),
        },
    };
    let recording = stereo_recording(96_000);
    let initial_rate = recording.encode().sample_rate;
    let config = LiveRecordingConfig::builder(Worker::new(WorkerConfig::new()), pools(), factory)
        .recording(recording)
        .buffer_frames(NonZeroUsize::MIN)
        .tick_frames(NonZeroUsize::MIN)
        .generation_capacity(NonZeroUsize::MIN)
        .maybe_rotation_frames(rotation)
        .build();
    let (output, handle) = LiveRecorder::start(config).expect("start");
    slot.lock().insert(output).write_stereo(1, &[0.5], &[-0.5]);

    let error = wait_terminal(&handle).expect_err("intake overflow");
    let status = handle.status();
    assert_eq!((status.frames, status.parts), (1 + u64::from(queued), 1));
    assert_eq!(
        status.sample_rate,
        rates.first().copied().unwrap_or(initial_rate)
    );
    assert!(!status.is_recording);
    assert_eq!(
        status.overflowed,
        matches!(error, LiveRecordingError::BufferOverflow { .. })
    );
    assert!(handle.take_result().is_none());
    let parts = parts.take();
    assert_eq!(parts.len(), 1);
    assert_eq!(wav_sample_rate(&parts[0]), initial_rate);
    let expected = [0.5, -0.5, 0.25, -0.25];
    assert_eq!(
        wav_samples(&parts[0]),
        &expected[..if queued { 4 } else { 2 }]
    );
    error
}

#[kithara::test(native)]
fn overflow_during_open_preserves_the_completed_rotation() {
    assert!(matches!(
        overflow_during_open(Some(NonZeroU64::MIN), &[], false),
        LiveRecordingError::BufferOverflow { buffer_frames: 1 }
    ));
}

#[kithara::test(native)]
fn overflow_during_open_preserves_the_part_at_a_format_boundary() {
    for queued in [false, true] {
        assert!(matches!(
            overflow_during_open(None, &[44_100], queued),
            LiveRecordingError::BufferOverflow { buffer_frames: 1 }
        ));
    }
}

#[kithara::test(native)]
fn format_queue_overflow_commits_the_accepted_boundary_and_rejects_later_pcm() {
    for queued in [false, true] {
        assert!(matches!(
            overflow_during_open(None, &[44_100, 32_000], queued),
            LiveRecordingError::GenerationQueueOverflow { capacity: 1 }
        ));
    }
}

struct FrameProbe(Arc<AtomicUsize>);

impl LiveOutput for FrameProbe {
    fn reconfigure(&mut self, _spec: AudioSpec) {}

    fn write_stereo(&mut self, frames: usize, _left: &[f32], _right: &[f32]) {
        self.0.fetch_add(frames, Ordering::Relaxed);
    }
}

#[kithara::test(native)]
fn sink_failure_does_not_stop_a_sibling_output(record_signed: Vec<f32>) {
    let lifecycle = lifecycle();
    let config = LiveRecordingConfig::builder(
        Worker::new(WorkerConfig::new()),
        pools(),
        LifecycleFactory {
            lifecycle: lifecycle.clone(),
            fail_write: true,
        },
    )
    .recording(
        RecordingConfig::builder()
            .encode(
                EncodeConfig::builder()
                    .sample_rate(48_000)
                    .channels(2)
                    .packet_frames(1)
                    .build(),
            )
            .build(),
    )
    .buffer_frames(NonZeroUsize::new(8).expect("test buffer frames"))
    .tick_frames(NonZeroUsize::MIN)
    .build();
    let (output, handle) = LiveRecorder::start(config).expect("start live recorder");
    let sibling_frames = Arc::new(AtomicUsize::new(0));
    let mut outputs = OutputGroup::new();
    outputs.push(output);
    outputs.push(FrameProbe(Arc::clone(&sibling_frames)));

    write(&mut outputs, &record_signed[..2]);
    assert!(matches!(
        wait_result(&handle),
        Err(LiveRecordingError::Part { part: 1, .. })
    ));
    write(&mut outputs, &record_signed[2..4]);

    assert_eq!(sibling_frames.load(Ordering::Relaxed), 2);
    assert!(lifecycle.aborted.load(Ordering::Acquire));
}

fn live_config(
    parts: &Parts,
    on_commit: Option<PartCommittedCallback>,
) -> LiveRecordingConfig<TestFactory, TestPools> {
    LiveRecordingConfig::builder(
        Worker::new(WorkerConfig::new()),
        pools(),
        TestFactory {
            parts: parts.clone(),
        },
    )
    .recording(RecordingConfig::builder().build())
    .buffer_frames(NonZeroUsize::new(32).expect("buffer"))
    .tick_frames(NonZeroUsize::new(8).expect("tick"))
    .maybe_on_part_committed(on_commit)
    .build()
}

#[kithara::test(native)]
fn dropping_the_output_drains_a_cut_and_format_at_the_rotation_boundary(record_labels: Vec<f32>) {
    let parts = Parts::default();
    let config = LiveRecordingConfig::builder(
        Worker::new(WorkerConfig::new()),
        pools(),
        TestFactory {
            parts: parts.clone(),
        },
    )
    .recording(stereo_recording(96_000))
    .rotation_frames(NonZeroU64::new(3).expect("rotation"))
    .tick_frames(NonZeroUsize::new(2).expect("tick"))
    .buffer_frames(NonZeroUsize::new(6).expect("buffer"))
    .build();
    let (mut output, handle) = LiveRecorder::start(config).expect("start");
    write(&mut output, &record_labels[..6]);
    handle.cut();
    output.reconfigure(AudioSpec::stereo(NonZeroU32::new(44_100).expect("rate")));
    write(&mut output, &record_labels[6..12]);
    drop(output);

    let report = wait_terminal(&handle).expect("drain both parts");
    assert_eq!((report.frames, report.parts), (6, 2));
    assert!(handle.take_result().is_none());
    let parts = parts.take();
    assert_eq!(parts.len(), 2);
    assert_eq!(wav_sample_rate(&parts[0]), 96_000);
    assert_eq!(wav_sample_rate(&parts[1]), 44_100);
    assert_eq!(wav_samples(&parts[0]), &record_labels[..6]);
    assert_eq!(wav_samples(&parts[1]), &record_labels[6..12]);
}

#[kithara::test(native)]
fn short_channel_rejects_the_whole_block_before_finish() {
    let parts = Parts::default();
    let (mut output, handle) = LiveRecorder::start(live_config(&parts, None)).expect("start");
    output.write_stereo(2, &[0.2, 0.3], &[0.4]);
    assert!(matches!(
        wait_result(&handle),
        Err(LiveRecordingError::BufferOverflow { buffer_frames: 32 })
    ));
    let status = handle.status();
    assert!(status.overflowed);
    assert!(!status.is_recording);
    assert_eq!(status.frames, 0);
    assert!(parts.0.lock().is_empty());
    assert!(handle.take_result().is_none());
}

#[kithara::test(native)]
fn pre_gain_overload_latches_clip_until_cleared() {
    let parts = Parts::default();
    let (mut output, handle) = LiveRecorder::start(live_config(&parts, None)).expect("start");
    handle.set_pre_gain(2.0);
    assert_eq!(handle.pre_gain(), 2.0);
    write(&mut output, &[0.6, 0.6, 0.6, 0.6]);
    assert!(handle.status().clipped);
    handle.clear_clip();
    assert!(!handle.status().clipped);
    write(&mut output, &[0.2, 0.2, 0.2, 0.2]);
    assert!(!handle.status().clipped);
    assert_eq!(wait_result(&handle).expect("finish").parts, 1);
    let recorded = parts.take();
    assert_eq!(
        wav_samples(&recorded[0]),
        [1.2, 1.2, 1.2, 1.2, 0.4, 0.4, 0.4, 0.4]
    );
}

struct GatedFactory(Arc<Mutex<TestFactory>>);

impl PartSinkFactory for GatedFactory {
    type Sink = TestSink;

    fn open(&mut self, part: u64) -> Result<Self::Sink, io::Error> {
        self.0.lock().open(part)
    }
}

#[kithara::test(native)]
fn pending_cuts_keep_each_block_separate_through_output_drop(record_labels: Vec<f32>) {
    let parts = Parts::default();
    let commits = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&commits);
    let callback: PartCommittedCallback =
        Arc::new(move |part| observed.lock().push((part.part, part.frames)));
    let gate = Arc::new(Mutex::new(TestFactory {
        parts: parts.clone(),
    }));
    let config = LiveRecordingConfig::builder(
        Worker::new(WorkerConfig::new()),
        pools(),
        GatedFactory(Arc::clone(&gate)),
    )
    .buffer_frames(NonZeroUsize::new(6).expect("buffer"))
    .tick_frames(NonZeroUsize::new(6).expect("tick"))
    .on_part_committed(callback)
    .build();
    let (mut output, handle) = LiveRecorder::start(config).expect("start");
    let held = gate.lock();
    write(&mut output, &record_labels[..4]);
    handle.cut();
    write(&mut output, &record_labels[4..8]);
    handle.cut();
    write(&mut output, &record_labels[8..12]);
    drop(output);
    drop(held);
    let report = wait_terminal(&handle).expect("finish");
    assert_eq!((report.frames, report.parts), (6, 3));
    assert_eq!(commits.lock().as_slice(), &[(0, 2), (1, 2), (2, 2)]);
    let recorded = parts.take();
    assert_eq!(recorded.len(), 3);
    for (part, expected) in recorded.iter().zip(record_labels[..12].as_chunks::<4>().0) {
        assert_eq!(wav_samples(part), expected);
    }
    assert!(handle.take_result().is_none());
}

#[kithara::test(native)]
fn double_cut_during_continuous_tone_produces_seamless_parts_and_telemetry() {
    let input: Vec<f32> = (0_u8..24).map(f32::from).collect();
    let parts = Parts::default();
    let commits = Arc::new(Mutex::new(Vec::<PartCommitted>::new()));
    let observed = Arc::clone(&commits);
    let cb: PartCommittedCallback = Arc::new(move |c| observed.lock().push(c));
    let (mut output, handle) = LiveRecorder::start(live_config(&parts, Some(cb))).expect("start");

    write(&mut output, &input[..8]);
    handle.cut();
    handle.cut();
    write(&mut output, &input[8..16]);
    wait_parts(&handle, 1);
    write(&mut output, &input[16..24]);
    wait_parts(&handle, 2);

    let report = wait_result(&handle).expect("finish");
    let status = handle.status();
    assert_eq!((report.frames, report.parts, status.parts), (12, 3, 3));
    let recorded = parts.take();
    let decoded: Vec<f32> = recorded.iter().flat_map(|p| wav_samples(p)).collect();
    assert_eq!((recorded.len(), decoded), (3, input));
    let commits = mem::take(&mut *commits.lock());
    assert_eq!(commits.len(), 3);
    assert_eq!(
        status.bytes_written,
        commits.iter().map(|c| c.bytes).sum::<u64>()
    );
    for (commit, part) in commits.iter().zip(&recorded) {
        assert_eq!(commit.bytes, u64::try_from(part.len()).expect("len"));
    }
}
