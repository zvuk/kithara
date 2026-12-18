#![cfg(not(target_arch = "wasm32"))]

//! MP3 recording through `RecordingCore` and a transactional in-memory sink.
//!
//! Fixture provenance: PCM is generated in this file as deterministic stereo
//! samples from frame index. No host fixture store is used.
//!
//! Axes: MPEG Layer III at 44_100 Hz, 2 channels, and 320_000 bps; ragged PCM
//! chunking; `SidecarFormat::Cue` versus `SidecarFormat::JsonChapters`;
//! clean finish, finalization failure, and drop before finish.
//!
//! Coverage: incremental `write_at` of MPEG frames, Xing/Info header rewrite
//! at finish, sidecar publication after audio commit, JSON chapter output,
//! frame-count mismatch, header-rewrite sink failure, commit sink failure,
//! and abort of an unfinished transaction.
//!
//! Numerical thresholds: 88_200 input frames (2 seconds at 44_100 Hz), a
//! reserved Info header of 1_044 bytes so incremental writes start at offset
//! 1_044, and a two-track mix sidecar.

use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use kithara_encode::{EncodeConfig, MixSidecarSpec, MixTrackEntry, SidecarFormat};
use kithara_record::{RecordingConfig, RecordingCore, RecordingError, RecordingSink};
use kithara_stream::{AudioCodec, ContainerFormat};
use kithara_test_utils::kithara;

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const BIT_RATE: u64 = 320_000;
const INPUT_FRAMES: usize = 88_200;
const INFO_HEADER_BYTES: u64 = 1_044;
const RAGGED_FRAME_SIZES: [usize; 8] = [1, 3, 17, 64, 509, 1_023, 2_048, 777];

struct MemorySink {
    bytes: Vec<u8>,
    writes: Arc<Mutex<Vec<(u64, usize)>>>,
    committed: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    fail_on_offset_zero_write: bool,
    fail_on_commit: bool,
    order_log: Option<Arc<Mutex<Vec<&'static str>>>>,
    commit_event: Option<&'static str>,
    write_event: Option<&'static str>,
}

struct SinkWatch {
    writes: Arc<Mutex<Vec<(u64, usize)>>>,
    committed: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
}

impl MemorySink {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            writes: Arc::new(Mutex::new(Vec::new())),
            committed: Arc::new(AtomicBool::new(false)),
            aborted: Arc::new(AtomicBool::new(false)),
            fail_on_offset_zero_write: false,
            fail_on_commit: false,
            order_log: None,
            commit_event: None,
            write_event: None,
        }
    }

    fn watch(&self) -> SinkWatch {
        SinkWatch {
            writes: Arc::clone(&self.writes),
            committed: Arc::clone(&self.committed),
            aborted: Arc::clone(&self.aborted),
        }
    }

    fn fail_on_offset_zero_write(mut self) -> Self {
        self.fail_on_offset_zero_write = true;
        self
    }

    fn fail_on_commit(mut self) -> Self {
        self.fail_on_commit = true;
        self
    }

    fn with_order_log(
        mut self,
        order_log: Arc<Mutex<Vec<&'static str>>>,
        write_event: Option<&'static str>,
        commit_event: Option<&'static str>,
    ) -> Self {
        self.order_log = Some(order_log);
        self.write_event = write_event;
        self.commit_event = commit_event;
        self
    }

    fn log(&self, event: Option<&'static str>) {
        if let (Some(log), Some(event)) = (&self.order_log, event) {
            log.lock().expect("order log").push(event);
        }
    }
}

impl Drop for MemorySink {
    fn drop(&mut self) {
        if !self.committed.load(Ordering::Acquire) {
            self.abort();
        }
    }
}

impl RecordingSink for MemorySink {
    type Error = io::Error;
    type Output = Vec<u8>;

    fn abort(&mut self) {
        self.aborted.store(true, Ordering::Release);
        self.bytes.clear();
    }

    fn commit(&mut self, final_len: u64) -> Result<Self::Output, Self::Error> {
        if self.fail_on_commit {
            return Err(io::Error::other("memory sink commit failed"));
        }
        let final_len = usize::try_from(final_len).map_err(io::Error::other)?;
        if final_len > self.bytes.len() {
            return Err(io::Error::other(
                "memory sink commit length exceeds written bytes",
            ));
        }
        self.bytes.truncate(final_len);
        self.committed.store(true, Ordering::Release);
        self.log(self.commit_event);
        Ok(self.bytes.clone())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        self.writes
            .lock()
            .expect("write log")
            .push((offset, bytes.len()));
        if self.fail_on_offset_zero_write && offset == 0 {
            return Err(io::Error::other("memory sink header rewrite failed"));
        }
        let offset = usize::try_from(offset).map_err(io::Error::other)?;
        let end = offset
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("memory sink length overflow"))?;
        self.bytes.resize(self.bytes.len().max(end), 0);
        self.bytes[offset..end].copy_from_slice(bytes);
        self.log(self.write_event);
        Ok(())
    }
}

impl SinkWatch {
    fn writes(&self) -> Vec<(u64, usize)> {
        self.writes.lock().expect("write log").clone()
    }

    fn committed(&self) -> bool {
        self.committed.load(Ordering::Acquire)
    }

    fn aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }
}

fn mp3_encode_config() -> EncodeConfig {
    EncodeConfig::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::MpegAudio)
        .sample_rate(SAMPLE_RATE)
        .channels(CHANNELS)
        .bit_rate(BIT_RATE)
        .build()
}

fn recording_config() -> RecordingConfig {
    RecordingConfig::builder()
        .encode(mp3_encode_config())
        .build()
}

fn stereo_pcm(frames: usize) -> Vec<f32> {
    let mut samples = Vec::with_capacity(frames * usize::from(CHANNELS));
    for frame in 0..frames {
        let left = ((frame % 97) as f32 / 97.0) * 0.5 - 0.25;
        let right = ((frame % 53) as f32 / 53.0) * 0.4 - 0.2;
        samples.push(left);
        samples.push(right);
    }
    samples
}

fn push_ragged(core: &mut RecordingCore<MemorySink>, samples: &[f32]) {
    let channels = usize::from(CHANNELS);
    let total_frames = samples.len() / channels;
    let mut frame = 0;
    let mut size_index = 0;
    while frame < total_frames {
        let take =
            RAGGED_FRAME_SIZES[size_index % RAGGED_FRAME_SIZES.len()].min(total_frames - frame);
        let start = frame * channels;
        let end = (frame + take) * channels;
        core.push(&samples[start..end])
            .expect("push ragged MP3 PCM");
        frame += take;
        size_index += 1;
    }
}

fn two_track_spec(format: SidecarFormat) -> MixSidecarSpec {
    MixSidecarSpec::builder()
        .format(format)
        .audio_file("mix.mp3".to_owned())
        .mix_title("Night Mix".to_owned())
        .mix_performer("Kithara".to_owned())
        .tracks(vec![
            MixTrackEntry::builder()
                .title("Opening".to_owned())
                .artist("Ada".to_owned())
                .session_frame(0)
                .build(),
            MixTrackEntry::builder()
                .title("Closing".to_owned())
                .artist("Bea".to_owned())
                .session_frame(44_100)
                .build(),
        ])
        .build()
}

fn open_core(sink: MemorySink, expected_frames: Option<u64>) -> RecordingCore<MemorySink> {
    RecordingCore::new(&recording_config(), sink, expected_frames).expect("open MP3 recording")
}

fn assert_incremental_mp3_writes(writes: &[(u64, usize)]) {
    assert!(
        !writes.is_empty(),
        "MP3 recording must write packets before finish"
    );
    let mut previous = INFO_HEADER_BYTES - 1;
    for &(offset, len) in writes {
        assert!(len > 0, "incremental MP3 write must carry bytes");
        assert!(
            offset >= INFO_HEADER_BYTES,
            "incremental MP3 writes stay after the reserved Info header"
        );
        assert!(
            offset > previous,
            "incremental MP3 write offsets must strictly increase"
        );
        previous = offset;
    }
}

fn assert_mp3_info_header(bytes: &[u8]) {
    assert!(bytes.len() > INFO_HEADER_BYTES as usize);
    assert_eq!(bytes[0], 0xff, "MPEG sync byte");
    assert_eq!(bytes[1] & 0xe0, 0xe0, "MPEG sync mask");
    assert!(
        bytes.windows(4).any(|window| window == b"Info"),
        "finished MP3 must contain the Info tag"
    );
    assert!(
        bytes.windows(9).any(|window| window == b"Lavc     "),
        "finished MP3 must contain the Lavc encoder string"
    );
}

fn sidecar_text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("sidecar is UTF-8")
}

#[kithara::test(native)]
fn recording_core_streams_mp3_incrementally_and_commits_sidecar_after_audio() {
    let order_log = Arc::new(Mutex::new(Vec::new()));
    let audio_sink =
        MemorySink::new().with_order_log(Arc::clone(&order_log), None, Some("audio_commit"));
    let audio_watch = audio_sink.watch();
    let sidecar_sink = MemorySink::new().with_order_log(
        Arc::clone(&order_log),
        Some("sidecar_write"),
        Some("sidecar_commit"),
    );
    let sidecar_watch = sidecar_sink.watch();
    let mut recording = open_core(audio_sink, None);
    push_ragged(&mut recording, &stereo_pcm(INPUT_FRAMES));

    assert_incremental_mp3_writes(&audio_watch.writes());
    assert!(!audio_watch.committed());
    assert!(!sidecar_watch.committed());

    let spec = two_track_spec(SidecarFormat::Cue);
    let (audio, sidecar) = recording
        .finish_with_sidecar(&spec, sidecar_sink)
        .expect("finish MP3 recording with cue sidecar");

    assert!(audio_watch.committed());
    assert!(!audio_watch.aborted());
    assert!(sidecar_watch.committed());
    assert!(!sidecar_watch.aborted());
    assert_eq!(
        *order_log.lock().expect("order log"),
        ["audio_commit", "sidecar_write", "sidecar_commit"]
    );
    assert_mp3_info_header(&audio);
    let cue = sidecar_text(&sidecar);
    assert!(cue.contains("Opening"));
    assert!(cue.contains("Closing"));
    assert!(cue.contains("Ada"));
    assert!(cue.contains("Bea"));
    assert!(cue.contains("REM ENCODER_DELAY_FRAMES"));
    assert!(cue.contains("INDEX 01"));
}

#[kithara::test(native)]
fn recording_core_emits_json_chapter_sidecar_on_clean_finish() {
    let audio_sink = MemorySink::new();
    let audio_watch = audio_sink.watch();
    let sidecar_sink = MemorySink::new();
    let sidecar_watch = sidecar_sink.watch();
    let mut recording = open_core(audio_sink, Some(INPUT_FRAMES as u64));
    push_ragged(&mut recording, &stereo_pcm(INPUT_FRAMES));

    let spec = two_track_spec(SidecarFormat::JsonChapters);
    let (_audio, sidecar) = recording
        .finish_with_sidecar(&spec, sidecar_sink)
        .expect("finish MP3 recording with JSON sidecar");

    assert!(audio_watch.committed());
    assert!(sidecar_watch.committed());
    let json = sidecar_text(&sidecar);
    assert!(json.starts_with("{\n"));
    assert!(json.contains("\"chapters\""));
    assert!(json.contains("\"encoder_delay_frames\""));
    assert!(json.contains("\"Opening\""));
    assert!(json.contains("\"Closing\""));
}

#[kithara::test(native)]
fn finalization_failure_leaves_audio_and_sidecar_uncommitted() {
    let samples = stereo_pcm(INPUT_FRAMES);

    let audio_sink = MemorySink::new();
    let audio_watch = audio_sink.watch();
    let sidecar_sink = MemorySink::new();
    let sidecar_watch = sidecar_sink.watch();
    let mut recording = open_core(audio_sink, Some((INPUT_FRAMES as u64) + 1));
    push_ragged(&mut recording, &samples);
    assert_incremental_mp3_writes(&audio_watch.writes());
    let mismatch = recording
        .finish_with_sidecar(&two_track_spec(SidecarFormat::Cue), sidecar_sink)
        .expect_err("frame count mismatch must fail finalization");
    assert!(matches!(
        mismatch,
        RecordingError::FrameCountMismatch { .. }
    ));
    assert!(audio_watch.aborted());
    assert!(!audio_watch.committed());
    assert!(sidecar_watch.aborted());
    assert!(sidecar_watch.writes().is_empty());
    assert!(!sidecar_watch.committed());

    let audio_sink = MemorySink::new().fail_on_offset_zero_write();
    let audio_watch = audio_sink.watch();
    let sidecar_sink = MemorySink::new();
    let sidecar_watch = sidecar_sink.watch();
    let mut recording = open_core(audio_sink, None);
    push_ragged(&mut recording, &samples);
    assert_incremental_mp3_writes(&audio_watch.writes());
    let header_error = recording
        .finish_with_sidecar(&two_track_spec(SidecarFormat::Cue), sidecar_sink)
        .expect_err("offset-zero header rewrite must fail finalization");
    assert!(matches!(header_error, RecordingError::Sink(_)));
    assert!(audio_watch.aborted());
    assert!(!audio_watch.committed());
    assert!(sidecar_watch.aborted());
    assert!(sidecar_watch.writes().is_empty());
    assert!(!sidecar_watch.committed());

    let audio_sink = MemorySink::new().fail_on_commit();
    let audio_watch = audio_sink.watch();
    let sidecar_sink = MemorySink::new();
    let sidecar_watch = sidecar_sink.watch();
    let mut recording = open_core(audio_sink, None);
    push_ragged(&mut recording, &samples);
    assert_incremental_mp3_writes(&audio_watch.writes());
    let commit_error = recording
        .finish_with_sidecar(&two_track_spec(SidecarFormat::Cue), sidecar_sink)
        .expect_err("audio commit failure must fail finalization");
    assert!(matches!(commit_error, RecordingError::Sink(_)));
    assert!(audio_watch.aborted());
    assert!(!audio_watch.committed());
    assert!(sidecar_watch.aborted());
    assert!(sidecar_watch.writes().is_empty());
    assert!(!sidecar_watch.committed());
}

#[kithara::test(native)]
fn dropping_mp3_recording_before_finish_aborts_uncommitted_sink() {
    let audio_sink = MemorySink::new();
    let audio_watch = audio_sink.watch();
    let mut recording = open_core(audio_sink, None);
    push_ragged(&mut recording, &stereo_pcm(INPUT_FRAMES));
    assert_incremental_mp3_writes(&audio_watch.writes());
    drop(recording);
    assert!(audio_watch.aborted());
    assert!(!audio_watch.committed());
}
