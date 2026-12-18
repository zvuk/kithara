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
mod controller {
    use std::path::PathBuf;
    #[cfg(not(target_arch = "wasm32"))]
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Seek, SeekFrom, Write},
        sync::mpsc::{self, Receiver, Sender},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[cfg(not(target_arch = "wasm32"))]
    use kithara::platform::{
        thread,
        time::{Duration, WallInstant},
        tokio::task,
    };
    #[cfg(not(target_arch = "wasm32"))]
    use kithara_record::{
        LiveRecorder, LiveRecordingConfig, LiveRecordingHandle, PartSinkFactory, RecordingConfig,
        RecordingSink,
    };

    use super::{RecordingPhase, format_elapsed};
    use crate::{
        master_outputs::{MasterOutputsHandle, MasterSlot},
        pools::AppHost,
    };

    const DEFAULT_SAMPLE_RATE: u32 = 48_000;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Phase {
        Idle,
        Recording,
        Stopping,
    }

    pub(crate) struct RecordingStopOutcome {
        pub(crate) committed_files: Vec<PathBuf>,
        pub(crate) error: Option<String>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) struct FilePartSink {
        file: Option<File>,
        tmp_path: PathBuf,
        final_path: PathBuf,
        committed_tx: Sender<PathBuf>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl RecordingSink for FilePartSink {
        type Error = io::Error;
        type Output = PathBuf;

        fn abort(&mut self) {
            self.file.take();
            let _ = fs::remove_file(&self.tmp_path);
        }

        fn commit(&mut self, final_len: u64) -> Result<Self::Output, Self::Error> {
            let mut file = self.file.take().ok_or_else(|| io::Error::other("closed"))?;
            file.set_len(final_len)?;
            file.flush()?;
            drop(file);
            fs::rename(&self.tmp_path, &self.final_path)?;
            let _ = self.committed_tx.send(self.final_path.clone());
            Ok(self.final_path.clone())
        }

        fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
            let file = self
                .file
                .as_mut()
                .ok_or_else(|| io::Error::other("closed"))?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(bytes)
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl Drop for FilePartSink {
        fn drop(&mut self) {
            if self.file.is_some() {
                self.abort();
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) struct FilePartSinkFactory {
        dir: PathBuf,
        prefix: String,
        unix_secs: u64,
        committed_tx: Sender<PathBuf>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl FilePartSinkFactory {
        pub(crate) fn new(dir: PathBuf, prefix: String, committed_tx: Sender<PathBuf>) -> Self {
            let unix_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            Self {
                dir,
                prefix,
                unix_secs,
                committed_tx,
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl PartSinkFactory for FilePartSinkFactory {
        type Sink = FilePartSink;

        fn open(&mut self, part: u64) -> Result<Self::Sink, io::Error> {
            fs::create_dir_all(&self.dir)?;
            let stem = format!("{}_{}", self.prefix, self.unix_secs);
            let final_path = if part <= 1 {
                self.dir.join(format!("{stem}.wav"))
            } else {
                self.dir.join(format!("{stem}-part{part:03}.wav"))
            };
            let mut tmp = final_path.as_os_str().to_os_string();
            tmp.push(".tmp");
            let tmp_path = PathBuf::from(tmp);
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&tmp_path)?;
            Ok(FilePartSink {
                file: Some(file),
                tmp_path,
                final_path,
                committed_tx: self.committed_tx.clone(),
            })
        }
    }

    pub(crate) struct RecordingStop {
        #[cfg(not(target_arch = "wasm32"))]
        handle: LiveRecordingHandle,
        #[cfg(not(target_arch = "wasm32"))]
        committed_rx: Receiver<PathBuf>,
    }

    impl RecordingStop {
        pub(crate) fn drain(self) -> RecordingStopOutcome {
            #[cfg(target_arch = "wasm32")]
            {
                RecordingStopOutcome {
                    committed_files: Vec::new(),
                    error: Some("live recording is unavailable on wasm".to_string()),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let deadline = WallInstant::now() + Duration::from_secs(5);
                let mut error = None;
                loop {
                    if let Some(result) = self.handle.finish() {
                        error = result.err().map(|failure| failure.to_string());
                        break;
                    }
                    if WallInstant::now() >= deadline {
                        error = Some("live recording did not finish".to_string());
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                RecordingStopOutcome {
                    committed_files: self.committed_rx.try_iter().collect(),
                    error,
                }
            }
        }

        pub(crate) async fn run(self) -> RecordingStopOutcome {
            #[cfg(target_arch = "wasm32")]
            {
                self.drain()
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                match task::spawn_blocking(move || self.drain()).await {
                    Ok(outcome) => outcome,
                    Err(error) => RecordingStopOutcome {
                        committed_files: Vec::new(),
                        error: Some(error.to_string()),
                    },
                }
            }
        }
    }

    pub(crate) struct RecordingController {
        dir: PathBuf,
        pre_gain: f32,
        last_error: Option<String>,
        committed_files: Vec<PathBuf>,
        phase: Phase,
        #[cfg(not(target_arch = "wasm32"))]
        pools: crate::pools::Pools,
        #[cfg(not(target_arch = "wasm32"))]
        worker: kithara::worker::Worker,
        #[cfg(not(target_arch = "wasm32"))]
        handle: Option<LiveRecordingHandle>,
        #[cfg(not(target_arch = "wasm32"))]
        committed_rx: Option<Receiver<PathBuf>>,
    }

    impl RecordingController {
        pub(crate) fn new(
            dir: PathBuf,
            pools: crate::pools::Pools,
            worker: kithara::worker::Worker,
        ) -> Self {
            #[cfg(target_arch = "wasm32")]
            let _ = (pools, worker);
            Self {
                dir,
                pre_gain: 1.0,
                last_error: None,
                committed_files: Vec::new(),
                phase: Phase::Idle,
                #[cfg(not(target_arch = "wasm32"))]
                pools,
                #[cfg(not(target_arch = "wasm32"))]
                worker,
                #[cfg(not(target_arch = "wasm32"))]
                handle: None,
                #[cfg(not(target_arch = "wasm32"))]
                committed_rx: None,
            }
        }

        pub(crate) fn default_dir() -> PathBuf {
            #[cfg(not(target_arch = "wasm32"))]
            {
                dirs_next::audio_dir()
                    .or_else(dirs_next::data_local_dir)
                    .unwrap_or_else(std::env::temp_dir)
                    .join("kithara-recordings")
            }
            #[cfg(target_arch = "wasm32")]
            {
                PathBuf::from("recordings")
            }
        }

        pub(crate) fn start(&mut self, host: &AppHost, master: &mut MasterOutputsHandle) -> bool {
            #[cfg(target_arch = "wasm32")]
            {
                let _ = (host, master, &self.dir);
                self.last_error = Some("live recording is unavailable on wasm".to_string());
                false
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                if self.phase != Phase::Idle {
                    return false;
                }
                let sample_rate = host
                    .output_sample_rate()
                    .measured
                    .filter(|rate| *rate > 0)
                    .unwrap_or(DEFAULT_SAMPLE_RATE);
                let (committed_tx, committed_rx) = mpsc::channel();
                let factory =
                    FilePartSinkFactory::new(self.dir.clone(), "kithara".to_string(), committed_tx);
                let mut encode = RecordingConfig::builder().build().encode().clone();
                encode.sample_rate = sample_rate;
                let config =
                    LiveRecordingConfig::builder(self.worker.clone(), self.pools.clone(), factory)
                        .recording(RecordingConfig::builder().encode(encode).build())
                        .build();
                let (output, handle) = match LiveRecorder::start(config) {
                    Ok(started) => started,
                    Err(error) => {
                        self.last_error = Some(error.to_string());
                        return false;
                    }
                };
                handle.set_pre_gain(self.pre_gain);
                if let Err(error) =
                    master.set_slot(host, MasterSlot::Recording, Some(Box::new(output)))
                {
                    let _ = handle.finish();
                    self.last_error = Some(error.to_string());
                    return false;
                }
                self.handle = Some(handle);
                self.committed_rx = Some(committed_rx);
                self.last_error = None;
                self.phase = Phase::Recording;
                true
            }
        }

        pub(crate) fn stop(&mut self, master: &mut MasterOutputsHandle) -> Option<RecordingStop> {
            #[cfg(target_arch = "wasm32")]
            {
                master.clear_slot(MasterSlot::Recording);
                None
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                if self.phase != Phase::Recording {
                    return None;
                }
                master.clear_slot(MasterSlot::Recording);
                master.drain_retired();
                let handle = self.handle.take()?;
                let committed_rx = self.committed_rx.take()?;
                self.phase = Phase::Stopping;
                Some(RecordingStop {
                    handle,
                    committed_rx,
                })
            }
        }

        pub(crate) fn cut(&mut self) {
            #[cfg(not(target_arch = "wasm32"))]
            if self.phase == Phase::Recording
                && let Some(handle) = self.handle.as_ref()
            {
                handle.cut();
            }
        }

        pub(crate) fn set_pre_gain(&mut self, linear: f32) {
            if linear.is_finite() {
                self.pre_gain = linear.max(0.0);
                #[cfg(not(target_arch = "wasm32"))]
                if self.phase == Phase::Recording
                    && let Some(handle) = self.handle.as_ref()
                {
                    handle.set_pre_gain(self.pre_gain);
                }
            }
        }

        pub(crate) fn clear_clip(&mut self) {
            #[cfg(not(target_arch = "wasm32"))]
            if self.phase == Phase::Recording
                && let Some(handle) = self.handle.as_ref()
            {
                handle.clear_clip();
            }
        }

        pub(crate) fn poll(&mut self) {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(committed_rx) = self.committed_rx.as_ref() {
                self.committed_files.extend(committed_rx.try_iter());
            }
        }

        pub(crate) fn complete_stop(&mut self, outcome: RecordingStopOutcome) {
            for path in outcome.committed_files {
                if !self.committed_files.contains(&path) {
                    self.committed_files.push(path);
                }
            }
            if outcome.error.is_some() {
                self.last_error = outcome.error;
            }
            if self.phase == Phase::Stopping {
                self.phase = Phase::Idle;
            }
        }

        pub(crate) fn shut_down(
            &mut self,
            master: &mut MasterOutputsHandle,
        ) -> Option<RecordingStop> {
            self.stop(master)
        }

        pub(crate) fn is_active(&self) -> bool {
            matches!(self.phase, Phase::Recording | Phase::Stopping)
        }

        pub(crate) fn snapshot(&self) -> RecordingPhase {
            let mut phase = RecordingPhase {
                is_recording: self.phase == Phase::Recording,
                pre_gain: self.pre_gain,
                last_error: self.last_error.clone(),
                committed_files: self.committed_files.clone(),
                ..RecordingPhase::default()
            };
            #[cfg(not(target_arch = "wasm32"))]
            if self.phase == Phase::Recording
                && let Some(handle) = self.handle.as_ref()
            {
                let status = handle.status();
                phase.elapsed = format_elapsed(status.frames, status.sample_rate);
                phase.bytes_written = status.bytes_written;
                phase.parts = status.parts;
                phase.clipped = status.clipped;
                phase.is_recording = status.is_recording;
            }
            phase
        }
    }
}

#[cfg(feature = "gui")]
pub(crate) use controller::{RecordingController, RecordingStopOutcome};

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

    #[cfg(all(feature = "gui", not(target_arch = "wasm32")))]
    #[kithara::test(native)]
    fn file_part_sink_factory_commits_sequential_wavs_on_cut_and_finish() {
        use std::{fs, sync::mpsc};

        use kithara::{
            output::LiveOutput,
            platform::{
                thread,
                time::{Duration, WallInstant},
            },
            worker::{Worker, WorkerConfig},
        };
        use kithara_record::{LiveRecorder, LiveRecordingConfig};

        assert_eq!(super::format_elapsed(0, 0), "00:00:00");
        assert_eq!(super::format_elapsed(48_000 * 3_661, 48_000), "01:01:01");
        let dir = tempfile::tempdir().expect("temp dir");
        let (tx, rx) = mpsc::channel();
        let factory = super::controller::FilePartSinkFactory::new(
            dir.path().to_path_buf(),
            "session".into(),
            tx,
        );
        let config = LiveRecordingConfig::builder(
            Worker::new(WorkerConfig::new()),
            pools::build(&pools::PoolsSection::default()).expect("app pools"),
            factory,
        )
        .build();
        let (mut output, handle) = LiveRecorder::start(config).expect("start");
        output.write_stereo(4, &[0.1, 0.2, 0.3, 0.4], &[-0.1, -0.2, -0.3, -0.4]);
        handle.cut();
        output.write_stereo(4, &[0.1, 0.2, 0.3, 0.4], &[-0.1, -0.2, -0.3, -0.4]);
        let deadline = WallInstant::now() + Duration::from_secs(5);
        let report = loop {
            if let Some(result) = handle.finish() {
                break result.expect("finish");
            }
            assert!(WallInstant::now() < deadline, "recorder did not finish");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(report.parts, 2);
        let committed: Vec<_> = rx.try_iter().collect();
        assert_eq!(committed.len(), 2);
        let stem = committed[0]
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("stem");
        assert_eq!(
            committed[1].file_name().and_then(|n| n.to_str()),
            Some(format!("{stem}-part002.wav").as_str())
        );
        for path in &committed {
            let bytes = fs::read(path).expect("read wav");
            assert_eq!((&bytes[0..4], &bytes[8..12]), (&b"RIFF"[..], &b"WAVE"[..]));
        }
    }
}
