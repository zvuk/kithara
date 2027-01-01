use std::path::PathBuf;

pub use kithara_record::assets::{AssetPartSink, AssetPartSinkError};

#[derive(Clone, Debug, PartialEq)]
pub struct RecordingPhase {
    pub is_recording: bool,
    pub elapsed: String,
    pub bytes_written: u64,
    pub parts: u64,
    pub pre_gain: f32,
    pub clipped: bool,
    /// Last post-gain stereo peaks, bounded to full scale.
    pub peaks: [f32; 2],
    pub last_error: Option<String>,
    pub committed_files: Vec<PathBuf>,
}

impl Default for RecordingPhase {
    fn default() -> Self {
        Self {
            is_recording: false,
            elapsed: "00:00:00".to_string(),
            bytes_written: 0,
            parts: 0,
            pre_gain: 1.0,
            clipped: false,
            peaks: [0.0, 0.0],
            last_error: None,
            committed_files: Vec::new(),
        }
    }
}

#[must_use]
pub fn format_elapsed(frames: u64, sample_rate: u32) -> String {
    if sample_rate == 0 {
        return "00:00:00".to_string();
    }
    let s = frames / u64::from(sample_rate);
    format!("{:02}:{:02}:{:02}", s / 3_600, (s / 60) % 60, s % 60)
}

#[cfg(feature = "gui")]
pub(crate) use controller::RecordingController;

#[cfg(feature = "gui")]
pub(crate) struct RecordingStopOutcome {
    pub(crate) committed_files: Vec<PathBuf>,
    pub(crate) error: Option<String>,
}

#[cfg(all(feature = "gui", not(target_arch = "wasm32")))]
mod controller {
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Seek, SeekFrom, Write},
        path::PathBuf,
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc::{self, Receiver, Sender},
        },
    };

    use kithara::platform::{
        thread,
        time::{Duration, SystemTime, WallInstant},
        tokio::task,
    };
    use kithara_record::{
        LiveRecorder, LiveRecordingConfig, LiveRecordingHandle, PartSinkFactory, RecordingConfig,
        RecordingSink,
    };

    use super::{RecordingPhase, RecordingStopOutcome, format_elapsed};
    use crate::{
        master_outputs::{MasterOutputsHandle, MasterSlot},
        pools::{AppHost, Pools},
    };

    static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

    pub(crate) struct FilePartSink(Option<File>, PathBuf, PathBuf, Sender<PathBuf>);

    impl RecordingSink for FilePartSink {
        type Error = io::Error;
        type Output = PathBuf;

        fn abort(&mut self) {
            self.0.take();
            let _ = fs::remove_file(&self.1);
        }

        fn commit(&mut self, final_len: u64) -> Result<Self::Output, Self::Error> {
            let f = self.0.take().ok_or_else(|| io::Error::other("closed"))?;
            let res = (|| {
                f.set_len(final_len)?;
                f.sync_all()?;
                drop(f);
                fs::hard_link(&self.1, &self.2)
            })();
            let _ = fs::remove_file(&self.1);
            res?;
            let _ = self.3.send(self.2.clone());
            Ok(self.2.clone())
        }

        fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
            let f = self.0.as_mut().ok_or_else(|| io::Error::other("closed"))?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(bytes)
        }
    }

    impl Drop for FilePartSink {
        fn drop(&mut self) {
            if self.0.is_some() {
                self.abort();
            }
        }
    }

    pub(crate) struct FilePartSinkFactory(
        pub(crate) PathBuf,
        pub(crate) String,
        pub(crate) Sender<PathBuf>,
    );

    impl PartSinkFactory for FilePartSinkFactory {
        type Sink = FilePartSink;

        fn open(&mut self, part: u64) -> Result<Self::Sink, io::Error> {
            fs::create_dir_all(&self.0)?;
            let dst = self.0.join(if part <= 1 {
                format!("{}.wav", self.1)
            } else {
                format!("{}-part{part:03}.wav", self.1)
            });
            let mut tmp = dst.as_os_str().to_os_string();
            tmp.push(".tmp");
            let tmp = PathBuf::from(tmp);
            let file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
            Ok(FilePartSink(Some(file), tmp, dst, self.2.clone()))
        }
    }

    pub(crate) struct RecordingStop(LiveRecordingHandle, Receiver<PathBuf>);

    impl RecordingStop {
        pub(crate) fn drain(self) -> RecordingStopOutcome {
            let deadline = WallInstant::now() + Duration::from_secs(5);
            let error = loop {
                if let Some(res) = self.0.finish() {
                    break res.err().map(|e| e.to_string());
                }
                if WallInstant::now() >= deadline {
                    break Some("live recording did not finish".into());
                }
                thread::sleep(Duration::from_millis(5));
            };
            RecordingStopOutcome {
                error,
                committed_files: self.1.try_iter().collect(),
            }
        }

        pub(crate) async fn run(self) -> RecordingStopOutcome {
            task::spawn_blocking(move || self.drain())
                .await
                .unwrap_or_else(|e| RecordingStopOutcome {
                    committed_files: Vec::new(),
                    error: Some(e.to_string()),
                })
        }
    }

    enum State {
        Idle,
        Recording(LiveRecordingHandle, Receiver<PathBuf>),
        Stopping,
    }

    pub(crate) struct RecordingController {
        dir: PathBuf,
        rotation_frames: Option<std::num::NonZeroU64>,
        pools: Pools,
        worker: kithara::worker::Worker,
        pre_gain: f32,
        last_error: Option<String>,
        committed_files: Vec<PathBuf>,
        state: State,
    }

    impl RecordingController {
        pub(crate) fn new(
            pools: Pools,
            worker: kithara::worker::Worker,
            split_frames: u64,
        ) -> Self {
            let dir = dirs_next::audio_dir()
                .or_else(dirs_next::data_local_dir)
                .unwrap_or_else(std::env::temp_dir)
                .join("kithara-recordings");
            Self {
                dir,
                rotation_frames: std::num::NonZeroU64::new(split_frames),
                pools,
                worker,
                pre_gain: 1.0,
                last_error: None,
                committed_files: Vec::new(),
                state: State::Idle,
            }
        }

        pub(crate) fn clear_clip(&mut self) {
            if let State::Recording(h, _) = &self.state {
                h.clear_clip();
            }
        }

        pub(crate) fn complete_stop(&mut self, outcome: RecordingStopOutcome) {
            for p in outcome.committed_files {
                if !self.committed_files.contains(&p) {
                    self.committed_files.push(p);
                }
            }
            if outcome.error.is_some() {
                self.last_error = outcome.error;
            }
            if matches!(self.state, State::Stopping) {
                self.state = State::Idle;
            }
        }

        pub(crate) fn cut(&mut self) {
            if let State::Recording(h, _) = &self.state {
                h.cut();
            }
        }

        pub(crate) fn is_active(&self) -> bool {
            !matches!(self.state, State::Idle)
        }

        pub(crate) fn poll(&mut self, master: &mut MasterOutputsHandle) {
            if let State::Recording(h, rx) = &self.state {
                self.committed_files.extend(rx.try_iter());
                if let Some(res) = h.take_result() {
                    master.clear_slot(MasterSlot::Recording);
                    if let Err(e) = res {
                        self.last_error = Some(e.to_string());
                    }
                    self.state = State::Idle;
                }
            }
        }

        pub(crate) fn set_pre_gain(&mut self, linear: f32) {
            if linear.is_finite() {
                self.pre_gain = linear.max(0.0);
                if let State::Recording(h, _) = &self.state {
                    h.set_pre_gain(self.pre_gain);
                }
            }
        }

        pub(crate) fn snapshot(&self) -> RecordingPhase {
            let mut phase = RecordingPhase {
                pre_gain: self.pre_gain,
                last_error: self.last_error.clone(),
                committed_files: self.committed_files.clone(),
                ..RecordingPhase::default()
            };
            if let State::Recording(h, _) = &self.state {
                let s = h.status();
                phase.elapsed = format_elapsed(s.frames, s.sample_rate);
                phase.peaks = s.peaks;
                (
                    phase.bytes_written,
                    phase.parts,
                    phase.clipped,
                    phase.is_recording,
                ) = (s.bytes_written, s.parts, s.clipped, s.is_recording);
            }
            phase
        }

        pub(crate) fn start(&mut self, host: &AppHost, master: &mut MasterOutputsHandle) -> bool {
            if !matches!(self.state, State::Idle) {
                return false;
            }
            let (tx, rx) = mpsc::channel();
            let mut enc = RecordingConfig::builder().build().encode().clone();
            enc.sample_rate = host
                .output_sample_rate()
                .measured
                .filter(|&r| r > 0)
                .unwrap_or(48_000);
            let ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
            let f = FilePartSinkFactory(self.dir.clone(), format!("kithara_{ms}_{seq}"), tx);
            let cfg = LiveRecordingConfig::builder(self.worker.clone(), self.pools.clone(), f)
                .maybe_rotation_frames(self.rotation_frames)
                .recording(RecordingConfig::builder().encode(enc).build())
                .build();
            let (out, h) = match LiveRecorder::start(cfg) {
                Ok(p) => p,
                Err(e) => {
                    self.last_error = Some(e.to_string());
                    return false;
                }
            };
            h.set_pre_gain(self.pre_gain);
            if let Err(e) = master.set_slot(host, MasterSlot::Recording, Some(Box::new(out))) {
                let _ = h.finish();
                self.last_error = Some(e.to_string());
                return false;
            }
            (self.last_error, self.state) = (None, State::Recording(h, rx));
            true
        }

        pub(crate) fn stop(&mut self, master: &mut MasterOutputsHandle) -> Option<RecordingStop> {
            match std::mem::replace(&mut self.state, State::Idle) {
                State::Recording(h, rx) => {
                    self.state = State::Stopping;
                    master.clear_slot(MasterSlot::Recording);
                    master.drain_retired();
                    Some(RecordingStop(h, rx))
                }
                other => {
                    self.state = other;
                    None
                }
            }
        }
    }
}

#[cfg(all(feature = "gui", target_arch = "wasm32"))]
mod controller {
    use super::{RecordingPhase, RecordingStopOutcome};
    use crate::{
        master_outputs::{MasterOutputsHandle, MasterSlot},
        pools::{AppHost, Pools},
    };

    pub(crate) enum RecordingStop {}

    impl RecordingStop {
        pub(crate) fn drain(self) -> RecordingStopOutcome {
            match self {}
        }

        pub(crate) async fn run(self) -> RecordingStopOutcome {
            match self {}
        }
    }

    pub(crate) struct RecordingController {
        pre_gain: f32,
        last_error: Option<String>,
    }

    impl RecordingController {
        pub(crate) fn new(
            _pools: Pools,
            _worker: kithara::worker::Worker,
            _split_frames: u64,
        ) -> Self {
            Self {
                pre_gain: 1.0,
                last_error: None,
            }
        }

        pub(crate) fn clear_clip(&mut self) {}

        pub(crate) fn complete_stop(&mut self, _outcome: RecordingStopOutcome) {}

        pub(crate) fn cut(&mut self) {}

        pub(crate) fn is_active(&self) -> bool {
            false
        }

        pub(crate) fn poll(&mut self, _master: &mut MasterOutputsHandle) {}

        pub(crate) fn set_pre_gain(&mut self, linear: f32) {
            if linear.is_finite() {
                self.pre_gain = linear.max(0.0);
            }
        }

        pub(crate) fn snapshot(&self) -> RecordingPhase {
            RecordingPhase {
                pre_gain: self.pre_gain,
                last_error: self.last_error.clone(),
                ..RecordingPhase::default()
            }
        }

        pub(crate) fn start(&mut self, _host: &AppHost, _master: &mut MasterOutputsHandle) -> bool {
            self.last_error = Some("live recording is unavailable on wasm".into());
            false
        }

        pub(crate) fn stop(&mut self, master: &mut MasterOutputsHandle) -> Option<RecordingStop> {
            master.clear_slot(MasterSlot::Recording);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_assets::{AssetResource, AssetSource, AssetStore, ReadSide, StorageBackend};
    use kithara_encode::EncodeConfig;
    use kithara_record::{RecordingConfig, RecordingCore};
    use kithara_test_fixtures::play_fixtures::recording as recording_pcm;
    use kithara_test_utils::kithara;

    use super::AssetPartSink;
    use crate::pools;

    struct RecordingArtifact;

    #[kithara::test]
    fn recording_core_commits_a_readable_wav_to_memory_assets(recording_pcm: Vec<f32>) {
        let pool = pools::build(&pools::PoolsSection::default())
            .unwrap_or_else(|error| panic!("app pools: {error}"));
        let store = AssetStore::builder(pool)
            .backend(StorageBackend::Memory)
            .build();
        let source = AssetSource::Local {
            path: std::env::temp_dir().join("kithara-recording-core-test"),
        };
        let key = store
            .scope::<RecordingArtifact>(&source)
            .and_then(|scope| {
                scope.key(&AssetResource::Named {
                    namespace: "recordings".to_owned(),
                    name: "master.wav".to_owned(),
                })
            })
            .unwrap_or_else(|error| panic!("recording asset key: {error}"));
        let sink = AssetPartSink::acquire(&store, &key)
            .unwrap_or_else(|error| panic!("recording sink: {error}"));
        let config = RecordingConfig::builder()
            .encode(
                EncodeConfig::builder()
                    .sample_rate(48_000)
                    .channels(2)
                    .build(),
            )
            .build();
        let mut recording = RecordingCore::new(&config, sink, Some(2))
            .unwrap_or_else(|error| panic!("recording session: {error}"));

        recording
            .push(&recording_pcm)
            .unwrap_or_else(|error| panic!("record PCM: {error}"));
        let _reader = recording
            .finish()
            .unwrap_or_else(|error| panic!("finish recording: {error}"));

        let reader = store
            .open_resource(&key, None)
            .unwrap_or_else(|error| panic!("reopen committed recording: {error}"));
        let len = reader.len().expect("committed WAV length");
        let mut bytes = vec![0_u8; usize::try_from(len).expect("test WAV length fits usize")];
        let read = reader
            .read_at(0, &mut bytes)
            .unwrap_or_else(|error| panic!("read committed recording: {error}"));

        assert_eq!(read, 60);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 3);
        assert_eq!(&bytes[44..48], &0.25_f32.to_le_bytes());
    }

    #[kithara::test(native, cfg(all(feature = "gui", not(target_arch = "wasm32"))))]
    fn file_part_sink_factory_commits_collision_safe_sequential_wavs() {
        use std::{fs, sync::mpsc};

        use ::kithara::{
            output::LiveOutput,
            platform::{
                thread,
                time::{Duration, WallInstant},
            },
            worker::{Worker, WorkerConfig},
        };
        use kithara_record::{LiveRecorder, LiveRecordingConfig};

        use super::{controller::FilePartSinkFactory, format_elapsed};

        const CUTS: u8 = 2;
        const CLIPPING_GAIN: f32 = 2.5;

        assert_eq!(format_elapsed(0, 0), "00:00:00");
        assert_eq!(format_elapsed(48_000 * 3_661, 48_000), "01:01:01");
        assert_eq!(format_elapsed(48_000 * 75, 48_000), "00:01:15");
        let (dir, (tx, rx)) = (tempfile::tempdir().expect("temp"), mpsc::channel());
        let pools = pools::build(&pools::PoolsSection::default()).expect("pools");
        let deadline = WallInstant::now() + Duration::from_secs(5);
        for (seq, cuts) in [CUTS, 0].into_iter().enumerate() {
            let f = FilePartSinkFactory(dir.path().into(), format!("session_{seq}"), tx.clone());
            let cfg =
                LiveRecordingConfig::builder(Worker::new(WorkerConfig::new()), pools.clone(), f)
                    .build();
            let (mut out, h) = LiveRecorder::start(cfg).expect("start");
            let samples = [0.1, 0.2, 0.3, 0.4];
            h.set_pre_gain(CLIPPING_GAIN);
            out.write_stereo(4, &samples, &[-0.1, -0.2, -0.3, -0.4]);
            assert_eq!(h.status().peaks, [1.0, 1.0]);
            assert!(h.status().clipped);
            h.clear_clip();
            h.set_pre_gain(1.0);
            for _ in 0..cuts {
                h.cut();
                out.write_stereo(4, &samples, &[-0.1, -0.2, -0.3, -0.4]);
            }
            assert!(!h.status().clipped);
            while h.finish().is_none() {
                assert!(WallInstant::now() < deadline, "timeout");
                thread::sleep(Duration::from_millis(5));
            }
        }
        let c: Vec<_> = rx.try_iter().collect();
        let stem = c[0].file_stem().and_then(|s| s.to_str()).expect("stem");
        assert_eq!(c.len(), 4);
        assert_eq!(
            c[1].file_name().and_then(|n| n.to_str()),
            Some(format!("{stem}-part002.wav").as_str())
        );
        assert_eq!(
            c[2].file_name().and_then(|n| n.to_str()),
            Some(format!("{stem}-part003.wav").as_str())
        );
        assert_ne!(c[0], c[3]);
        assert!(c.iter().all(|p| {
            let b = fs::read(p).expect("wav");
            b.len() == 44 + 4 * 2 * 4 && &b[0..4] == b"RIFF" && &b[8..12] == b"WAVE"
        }));
    }
}
