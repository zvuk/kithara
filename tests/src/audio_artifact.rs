use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, BufWriter, Seek as _, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub use kithara::assets::{AssetReader, ReadSide};
use kithara::{
    assets::{
        AcquisitionResult, AssetResource, AssetScope, AssetSource, AssetStore, StorageBackend,
        WriteSide,
    },
    encode::EncodeConfig,
    record::{RecordingConfig, RecordingCore, RecordingSink, assets::AssetPartSink},
    warp::BeatGridSnapshot,
};
use serde::Serialize;
use serde_json::Value;

use crate::{
    artifact_timeline::{ArtifactTimeline, TimelineEvent},
    bufpool_ext::{TestPools, pools},
    underrun_ledger::UnderrunLedger,
    usdt_trace,
};

const ARTIFACT_DIR_ENV: &str = "KITHARA_AUDIO_ARTIFACT_DIR";
const STREAMING_BUF_BYTES: usize = 64 * 1024;

pub type AudioArtifactRecording = RecordingCore<AssetPartSink<TestPools>>;

struct StreamingFileSink {
    path: PathBuf,
    writer: Option<BufWriter<fs::File>>,
    pos: u64,
    len: u64,
}

impl StreamingFileSink {
    fn create(path: PathBuf) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        Ok(Self {
            path,
            writer: Some(BufWriter::with_capacity(STREAMING_BUF_BYTES, file)),
            pos: 0,
            len: 0,
        })
    }
}

impl RecordingSink for StreamingFileSink {
    type Error = io::Error;
    type Output = PathBuf;

    fn abort(&mut self) {
        self.writer.take();
        let _ = fs::remove_file(&self.path);
    }

    fn commit(&mut self, final_len: u64) -> Result<Self::Output, Self::Error> {
        let mut writer = self
            .writer
            .take()
            .ok_or_else(|| io::Error::other("streaming audio artifact sink is closed"))?;
        writer.flush()?;
        if self.len > final_len {
            writer.get_ref().set_len(final_len)?;
        }
        Ok(self.path.clone())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| io::Error::other("streaming audio artifact sink is closed"))?;
        if offset != self.pos {
            writer.flush()?;
            writer.seek(SeekFrom::Start(offset))?;
            self.pos = offset;
        }
        writer.write_all(bytes)?;
        let written = u64::try_from(bytes.len())
            .map_err(|_| io::Error::other("streaming audio artifact write overflow"))?;
        self.pos = self
            .pos
            .checked_add(written)
            .ok_or_else(|| io::Error::other("streaming audio artifact offset overflow"))?;
        self.len = self.len.max(self.pos);
        Ok(())
    }
}

enum EvidenceValue {
    Value(Value),
    Json(String),
}

pub struct AudioArtifactSet {
    channels: u16,
    sample_rate: u32,
    case: String,
    root: PathBuf,
    scope: AssetScope<TestPools>,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, get_mut)]
pub struct AudioArtifactTap {
    case: String,
    root: PathBuf,
    dir: PathBuf,
    sample_rate: u32,
    recording: Option<RecordingCore<StreamingFileSink>>,
    markers: Vec<Marker>,
    frames: u64,
    channels: u16,
    #[field(get_mut = timeline)]
    timeline: ArtifactTimeline,
    source_grids: BTreeMap<u64, BeatGridSnapshot>,
    evidence: BTreeMap<String, EvidenceValue>,
}

#[derive(Serialize)]
struct Marker {
    frame: u64,
    label: String,
}

#[derive(Serialize)]
struct ManifestHeader<'a> {
    case: &'a str,
    frames: u64,
    channels: u16,
    sample_rate: u32,
    markers: &'a [Marker],
    output: Option<&'a Path>,
    timeline: Option<&'a Path>,
    timeline_events: &'a [TimelineEvent],
    underruns: &'a UnderrunLedger,
    probes_truncated: bool,
}

#[derive(Serialize)]
struct IndexEntry<'a> {
    case: &'a str,
    sample_rate: u32,
    channels: u16,
    manifest: &'a Path,
    output: Option<&'a Path>,
    timeline: Option<&'a Path>,
}

fn append_index_entry(
    root: &Path,
    case: &str,
    sample_rate: u32,
    channels: u16,
    manifest: &Path,
    output: Option<&Path>,
    timeline: Option<&Path>,
) -> io::Result<()> {
    let entry = IndexEntry {
        case,
        sample_rate,
        channels,
        manifest,
        output,
        timeline,
    };
    let mut line = serde_json::to_vec(&entry).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("index.jsonl"))?;
    file.write_all(&line)
}

impl AudioArtifactTap {
    fn create_in(root: &Path, case: &str, sample_rate: u32, channels: u16) -> io::Result<Self> {
        validate_artifact_root(root, case, sample_rate, channels)?;
        fs::create_dir_all(root)?;
        let dir = tempfile::Builder::new()
            .prefix("capture-")
            .tempdir_in(root)?
            .keep();
        let sink = StreamingFileSink::create(dir.join("output.wav"))?;
        let config = RecordingConfig::builder()
            .encode(
                EncodeConfig::builder()
                    .sample_rate(sample_rate)
                    .channels(channels)
                    .build(),
            )
            .build();
        let recording = RecordingCore::new(&config, sink, None).map_err(io::Error::other)?;
        Ok(Self {
            case: case.to_owned(),
            root: root.to_path_buf(),
            dir,
            sample_rate,
            recording: Some(recording),
            markers: Vec::new(),
            frames: 0,
            channels,
            timeline: ArtifactTimeline::default(),
            source_grids: BTreeMap::new(),
            evidence: BTreeMap::new(),
        })
    }

    pub fn evidence(&mut self, key: &str, value: Value) {
        self.evidence
            .insert(key.to_owned(), EvidenceValue::Value(value));
    }

    pub fn evidence_raw_json(&mut self, key: &str, json: String) {
        self.evidence
            .insert(key.to_owned(), EvidenceValue::Json(json));
    }

    pub fn evidence_typed<T: Serialize>(&mut self, key: &str, value: &T) {
        match serde_json::to_string(value) {
            Ok(json) => {
                self.evidence
                    .insert(key.to_owned(), EvidenceValue::Json(json));
            }
            Err(error) => {
                eprintln!("KITHARA_AUDIO_ARTIFACT evidence `{key}` not serialized: {error}");
            }
        }
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.publish(true)
    }

    fn finish_output(
        recording: RecordingCore<StreamingFileSink>,
        strict: bool,
    ) -> io::Result<Option<PathBuf>> {
        let result = recording
            .finish()
            .map_err(io::Error::other)
            .and_then(|path| {
                if path.is_file() {
                    Ok(path)
                } else {
                    Err(io::Error::other("missing audio artifact after WAV commit"))
                }
            });
        match result {
            Ok(path) => Ok(Some(path)),
            Err(error) if strict => Err(error),
            Err(error) => {
                eprintln!("KITHARA_AUDIO_ARTIFACT output not published: {error}");
                Ok(None)
            }
        }
    }

    pub fn from_env(case: &str, sample_rate: u32, channels: u16) -> io::Result<Option<Self>> {
        let Some(root) = env::var_os(ARTIFACT_DIR_ENV).map(PathBuf::from) else {
            return Ok(None);
        };
        Self::create_in(&root, case, sample_rate, channels).map(Some)
    }

    /// Uses `KITHARA_AUDIO_ARTIFACT_DIR`, falling back to `fallback`.
    pub fn from_env_or(
        fallback: &Path,
        case: &str,
        sample_rate: u32,
        channels: u16,
    ) -> io::Result<Self> {
        if let Some(tap) = Self::from_env(case, sample_rate, channels)? {
            return Ok(tap);
        }
        Self::create_in(fallback, case, sample_rate, channels)
    }

    pub fn mark(&mut self, label: &str) {
        self.markers.push(Marker {
            frame: self.frames,
            label: label.to_owned(),
        });
        self.timeline
            .point("control", self.frames, "command", label);
    }

    fn publish(&mut self, strict: bool) -> io::Result<()> {
        let recording = self
            .recording
            .take()
            .ok_or_else(|| io::Error::other("audio artifact already finalized"))?;
        let output = Self::finish_output(recording, strict)?;
        let (probes, probes_truncated) = usdt_trace::recorded();
        let underruns = UnderrunLedger::from_probes(&probes);
        self.timeline.record_probes(&probes);
        self.timeline.record_underruns(&underruns);
        for (&track, grid) in &self.source_grids {
            self.timeline.record_source_grid(track, grid);
        }
        let timeline = if self.timeline.is_empty() {
            None
        } else {
            let path = self.dir.join("timeline.svg");
            match fs::write(&path, self.timeline.svg().as_bytes()) {
                Ok(()) => Some(path),
                Err(error) if strict => return Err(error),
                Err(error) => {
                    eprintln!("KITHARA_AUDIO_ARTIFACT timeline not published: {error}");
                    None
                }
            }
        };
        let manifest_path = self.dir.join("manifest.json");
        let bytes = self.serialize_manifest(
            output.as_deref(),
            timeline.as_deref(),
            &underruns,
            probes_truncated,
        )?;
        fs::write(&manifest_path, bytes)?;
        if let Err(error) = append_index_entry(
            &self.root,
            &self.case,
            self.sample_rate,
            self.channels,
            &manifest_path,
            output.as_deref(),
            timeline.as_deref(),
        ) {
            if strict {
                return Err(error);
            }
            eprintln!("KITHARA_AUDIO_ARTIFACT index not extended: {error}");
        }
        eprintln!(
            "KITHARA_AUDIO_ARTIFACT manifest: {}",
            manifest_path.display()
        );
        Ok(())
    }

    pub fn push(&mut self, pcm: &[f32]) {
        if let Some(recording) = self.recording.as_mut() {
            recording
                .push(pcm)
                .unwrap_or_else(|error| panic!("listening tap push: {error}"));
            self.frames += (pcm.len() / usize::from(self.channels)) as u64;
        }
    }

    pub fn retain_native(
        &mut self,
        label: &str,
        events: &[usdt_trace::ProbeEvent],
        overflowed: bool,
    ) -> io::Result<()> {
        let name = format!("{label}.jsonl");
        validate_artifact_name(&name)?;
        let path = self.dir.join(name);
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        let mut writer = BufWriter::with_capacity(STREAMING_BUF_BYTES, file);
        let digest = usdt_trace::write_jsonl(events, &mut writer)?;
        writer.flush()?;
        let path = path.canonicalize()?;
        self.evidence(
            label,
            serde_json::json!({
                "path": path,
                "sha256": digest,
                "events": events.len(),
                "overflowed": overflowed,
            }),
        );
        Ok(())
    }

    fn serialize_manifest(
        &self,
        output: Option<&Path>,
        timeline: Option<&Path>,
        underruns: &UnderrunLedger,
        probes_truncated: bool,
    ) -> io::Result<Vec<u8>> {
        let header = ManifestHeader {
            output,
            timeline,
            underruns,
            probes_truncated,
            case: &self.case,
            frames: self.frames,
            channels: self.channels,
            sample_rate: self.sample_rate,
            markers: &self.markers,
            timeline_events: self.timeline.events(),
        };
        let mut bytes = serde_json::to_vec(&header).map_err(io::Error::other)?;
        if bytes.pop() != Some(b'}') {
            return Err(io::Error::other(
                "serialized manifest header missing closing brace",
            ));
        }
        bytes.extend_from_slice(b",\"evidence\":{");
        for (index, (key, value)) in self.evidence.iter().enumerate() {
            if index > 0 {
                bytes.push(b',');
            }
            serde_json::to_writer(&mut bytes, key).map_err(io::Error::other)?;
            bytes.push(b':');
            match value {
                EvidenceValue::Value(val) => {
                    serde_json::to_writer(&mut bytes, val).map_err(io::Error::other)?;
                }
                EvidenceValue::Json(raw) => bytes.extend_from_slice(raw.as_bytes()),
            }
        }
        bytes.extend_from_slice(b"}}");
        Ok(bytes)
    }

    pub fn source_grid(&mut self, track: u64, grid: BeatGridSnapshot) {
        self.source_grids.insert(track, grid);
    }

    /// Per-track frame ranges of starved renders and stopped source frontiers.
    #[must_use]
    pub fn underrun_ledger(&self) -> UnderrunLedger {
        UnderrunLedger::from_probes(&usdt_trace::events())
    }
}

impl Drop for AudioArtifactTap {
    fn drop(&mut self) {
        if self.recording.is_some()
            && let Err(error) = self.publish(false)
        {
            eprintln!("KITHARA_AUDIO_ARTIFACT manifest not published: {error}");
        }
    }
}

#[must_use]
pub fn artifact_label() -> String {
    let name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '-'
            }
        })
        .collect()
}

fn validate_artifact_root(
    root: &Path,
    case: &str,
    sample_rate: u32,
    channels: u16,
) -> io::Result<()> {
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{ARTIFACT_DIR_ENV} must be an absolute path"),
        ));
    }
    if sample_rate == 0 || channels == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "audio artifact sample rate and channel count must be non-zero",
        ));
    }
    validate_label(case)
}

impl AudioArtifactSet {
    pub fn new(root: &Path, case: &str, sample_rate: u32, channels: u16) -> io::Result<Self> {
        validate_artifact_root(root, case, sample_rate, channels)?;
        fs::create_dir_all(root)?;
        let namespace = tempfile::Builder::new()
            .prefix("capture-")
            .tempdir_in(root)?
            .keep();
        let source = AssetSource::Local {
            path: namespace.join(case),
        };
        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Disk { root: namespace })
            .build();
        let scope = store.scope::<Self>(&source).map_err(io::Error::other)?;
        Ok(Self {
            channels,
            sample_rate,
            case: case.to_owned(),
            root: root.to_path_buf(),
            scope,
        })
    }

    pub fn append_index(
        &self,
        manifest: &Path,
        output: Option<&Path>,
        timeline: Option<&Path>,
    ) -> io::Result<()> {
        append_index_entry(
            &self.root,
            &self.case,
            self.sample_rate,
            self.channels,
            manifest,
            output,
            timeline,
        )
    }

    pub fn finish(recording: AudioArtifactRecording) -> io::Result<AssetReader<TestPools>> {
        recording.finish().map_err(io::Error::other)
    }

    pub fn from_env(case: &str, sample_rate: u32, channels: u16) -> io::Result<Option<Self>> {
        let Some(root) = env::var_os(ARTIFACT_DIR_ENV).map(PathBuf::from) else {
            return Ok(None);
        };
        Self::new(&root, case, sample_rate, channels).map(Some)
    }

    /// Uses `KITHARA_AUDIO_ARTIFACT_DIR`, falling back to `fallback`.
    pub fn from_env_or(
        fallback: &Path,
        case: &str,
        sample_rate: u32,
        channels: u16,
    ) -> io::Result<Self> {
        if let Some(set) = Self::from_env(case, sample_rate, channels)? {
            return Ok(set);
        }
        Self::new(fallback, case, sample_rate, channels)
    }

    fn key(&self, name: &str) -> io::Result<kithara::assets::ResourceKey> {
        self.scope
            .key(&AssetResource::Named {
                namespace: "artifacts".to_owned(),
                name: name.to_owned(),
            })
            .map_err(io::Error::other)
    }

    pub fn recording(
        &self,
        label: &str,
        expected_frames: Option<u64>,
    ) -> io::Result<AudioArtifactRecording> {
        validate_label(label)?;
        let key = self.key(&format!("{label}.wav"))?;
        let sink = AssetPartSink::acquire(self.scope.store(), &key).map_err(io::Error::other)?;
        let config = RecordingConfig::builder()
            .encode(
                EncodeConfig::builder()
                    .sample_rate(self.sample_rate)
                    .channels(self.channels)
                    .build(),
            )
            .build();
        RecordingCore::new(&config, sink, expected_frames).map_err(io::Error::other)
    }

    pub fn write_bytes(&self, name: &str, bytes: &[u8]) -> io::Result<AssetReader<TestPools>> {
        validate_artifact_name(name)?;
        let key = self.key(name)?;
        let writer = match self
            .scope
            .store()
            .acquire_resource(&key, None)
            .map_err(io::Error::other)?
        {
            AcquisitionResult::Pending(writer) => writer,
            AcquisitionResult::Ready(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "audio artifact manifest is already committed",
                ));
            }
            _ => return Err(io::Error::other("unexpected manifest acquisition phase")),
        };
        writer.write_at(0, bytes).map_err(io::Error::other)?;
        writer
            .commit(Some(
                u64::try_from(bytes.len()).map_err(|_| io::Error::other("manifest too large"))?,
            ))
            .map_err(io::Error::other)
    }

    pub fn write_manifest<T: Serialize>(&self, manifest: &T) -> io::Result<AssetReader<TestPools>> {
        let bytes = serde_json::to_vec(manifest).map_err(io::Error::other)?;
        self.write_bytes("manifest.json", &bytes)
    }
}

pub fn audio_artifact_path(reader: &AssetReader<TestPools>) -> io::Result<PathBuf> {
    let path = reader
        .path()
        .ok_or_else(|| io::Error::other("disk audio artifact has no path"))?;
    if !path.is_absolute() {
        return Err(io::Error::other("audio artifact path is not absolute"));
    }
    Ok(path.to_path_buf())
}

pub fn write_audio_artifact<T: Serialize>(
    case: &str,
    sample_rate: u32,
    channels: u16,
    audio: &[(&str, &[f32])],
    manifest: &T,
) -> io::Result<Option<PathBuf>> {
    let Some(set) = AudioArtifactSet::from_env(case, sample_rate, channels)? else {
        return Ok(None);
    };
    for (label, samples) in audio {
        if !samples.len().is_multiple_of(usize::from(channels)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "audio artifact samples must contain complete interleaved frames",
            ));
        }
        let frames = u64::try_from(samples.len() / usize::from(channels))
            .map_err(|_| io::Error::other("audio artifact frame count overflow"))?;
        let mut recording = set.recording(label, Some(frames))?;
        recording.push(samples).map_err(io::Error::other)?;
        let _ = AudioArtifactSet::finish(recording)?;
    }
    let manifest = set.write_manifest(manifest)?;
    let directory = audio_artifact_path(&manifest)?
        .parent()
        .ok_or_else(|| io::Error::other("audio artifact manifest has no parent"))?
        .to_path_buf();
    Ok(Some(directory))
}

fn validate_label(label: &str) -> io::Result<()> {
    if label.is_empty()
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("artifact label must contain only ASCII letters, digits, '-' or '_': {label}"),
        ));
    }
    Ok(())
}

fn validate_artifact_name(name: &str) -> io::Result<()> {
    let mut parts = name.split('.');
    let stem = parts.next().unwrap_or_default();
    let extension = parts.next().unwrap_or_default();
    if parts.next().is_some() || extension.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("artifact name must contain one extension: {name}"),
        ));
    }
    validate_label(stem)?;
    validate_label(extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[crate::kithara::test(native)]
    fn real_music_phase_finish_publishes_evidence_once() {
        let root = tempfile::tempdir().expect("artifact root");
        let mut tap = AudioArtifactTap::create_in(root.path(), "phase", 48_000, 2).expect("tap");
        let dir = tap.dir.clone();
        tap.push(&[0.25, 0.25]);
        let checks = serde_json::json!({"percussion_phase": {"annotations_present": true}});
        tap.evidence("queue321_final_checks", checks.clone());
        tap.finish().expect("publish WAV and phase report");
        let bytes = fs::read(dir.join("manifest.json")).expect("manifest");
        let manifest: Value = serde_json::from_slice(&bytes).expect("valid manifest");
        assert_eq!(manifest["evidence"]["queue321_final_checks"], checks);
        assert!(fs::metadata(dir.join("output.wav")).expect("WAV").len() > 0);
        let index = fs::read_to_string(root.path().join("index.jsonl")).expect("index");
        assert_eq!(index.lines().count(), 1);
    }

    #[crate::kithara::test(native)]
    fn real_music_phase_manifest_write_failure_blocks_publication() {
        let root = tempfile::tempdir().expect("artifact root");
        let mut tap = AudioArtifactTap::create_in(root.path(), "phase", 48_000, 2).expect("tap");
        tap.push(&[0.25, 0.25]);
        fs::create_dir(tap.dir.join("manifest.json")).expect("block manifest file");
        assert!(tap.finish().is_err());
    }

    #[crate::kithara::test(native)]
    fn real_music_phase_wav_finish_failure_blocks_publication() {
        let root = tempfile::tempdir().expect("artifact root");
        let mut tap = AudioArtifactTap::create_in(root.path(), "phase", 48_000, 2).expect("tap");
        let recording = tap.recording.as_mut().expect("active recording");
        assert!(recording.push(&[0.25]).is_err());
        assert!(tap.finish().is_err());
        assert!(!root.path().join("index.jsonl").exists());
    }

    #[crate::kithara::test(native)]
    fn drop_preserves_manifest_when_wav_and_timeline_fail() {
        let root = tempfile::tempdir().expect("artifact root");
        let dir = {
            let mut tap =
                AudioArtifactTap::create_in(root.path(), "drop_recover", 48_000, 2).expect("tap");
            tap.mark("start");
            tap.evidence("diag", serde_json::json!({"kept": true}));
            let recording = tap.recording.as_mut().expect("active recording");
            assert!(recording.push(&[0.25]).is_err());
            fs::create_dir(tap.dir.join("timeline.svg")).expect("block timeline file");
            tap.dir.clone()
        };
        let bytes = fs::read(dir.join("manifest.json")).expect("manifest preserved on drop");
        let manifest: Value = serde_json::from_slice(&bytes).expect("valid manifest");
        assert!(manifest["output"].is_null());
        assert!(manifest["timeline"].is_null());
        assert_eq!(
            manifest["evidence"]["diag"],
            serde_json::json!({"kept": true})
        );
        let index = fs::read_to_string(root.path().join("index.jsonl")).expect("index");
        assert_eq!(index.lines().count(), 1);
    }

    #[derive(Serialize)]
    struct TypedEvidence<'a> {
        deck: u64,
        label: &'a str,
    }

    #[crate::kithara::test(native)]
    fn streaming_tap_matches_asset_set_wav_and_writes_compact_typed_manifest() {
        let temp = tempfile::tempdir().expect("temporary artifact directory");
        let samples = [0.25_f32, -0.25, 0.5, -0.5, 0.125, -0.125];

        let set = AudioArtifactSet::new(temp.path(), "reference", 48_000, 2).expect("artifact set");
        let mut recording = set
            .recording("output", Some(3))
            .expect("reference recording");
        recording.push(&samples).expect("push reference samples");
        let reader = AudioArtifactSet::finish(recording).expect("finish reference");
        let len = usize::try_from(reader.len().expect("wav len")).expect("len fits usize");
        let mut expected_wav = vec![0_u8; len];
        assert_eq!(reader.read_at(0, &mut expected_wav).expect("read wav"), len);

        let tap_root = tempfile::tempdir().expect("tap root");
        {
            let mut tap =
                AudioArtifactTap::from_env_or(tap_root.path(), "streaming_case", 48_000, 2)
                    .expect("streaming tap");
            tap.mark("start");
            tap.push(&samples[..2]);
            tap.push(&samples[2..]);
            tap.evidence("plain", serde_json::json!({"ok": true}));
            tap.evidence_typed(
                "typed",
                &TypedEvidence {
                    deck: 7,
                    label: "alpha",
                },
            );
            tap.evidence_raw_json("raw", "[1,2,3]".to_owned());
        }

        let index_raw =
            fs::read_to_string(tap_root.path().join("index.jsonl")).expect("index.jsonl");
        let index_line: Value = serde_json::from_str(index_raw.lines().next().expect("index line"))
            .expect("valid index");
        let manifest_path = index_line["manifest"].as_str().expect("manifest path");
        let output_path = index_line["output"].as_str().expect("output path");

        assert_eq!(fs::read(output_path).expect("streamed wav"), expected_wav);
        let manifest_bytes = fs::read(manifest_path).expect("manifest bytes");
        assert!(
            !manifest_bytes.contains(&b'\n'),
            "manifest.json should be compact single-line JSON"
        );
        let manifest: Value =
            serde_json::from_slice(&manifest_bytes).expect("valid compact manifest");
        assert_eq!(manifest["case"], "streaming_case");
        assert_eq!(manifest["frames"], 3);
        assert_eq!(manifest["channels"], 2);
        assert_eq!(manifest["sample_rate"], 48_000);
        assert_eq!(
            manifest["evidence"]["plain"],
            serde_json::json!({"ok": true})
        );
        assert_eq!(
            manifest["evidence"]["typed"],
            serde_json::json!({"deck": 7, "label": "alpha"})
        );
        assert_eq!(manifest["evidence"]["raw"], serde_json::json!([1, 2, 3]));
    }

    #[crate::kithara::test(native)]
    fn retain_native_streams_jsonl_and_records_sha256_evidence() {
        use sha2::{Digest, Sha256};

        let trace = usdt_trace::scope();
        kithara_test_utils::tracing::info!(
            target: "kithara_sync_probe",
            probe = "retain_native_unit",
            seq = 7u64
        );
        let (events, overflowed) = usdt_trace::recorded();
        assert!(!overflowed);

        let tap_root = tempfile::tempdir().expect("tap root");
        {
            let mut tap =
                AudioArtifactTap::create_in(tap_root.path(), "retain_native_case", 48_000, 2)
                    .expect("streaming tap");
            let bad = tap
                .retain_native("bad/label", &events, overflowed)
                .expect_err("invalid artifact label must fail");
            assert_eq!(bad.kind(), io::ErrorKind::InvalidInput);
            tap.retain_native("native-tape", &events, overflowed)
                .expect("retain native tape");
            let duplicate = tap
                .retain_native("native-tape", &events, overflowed)
                .expect_err("duplicate native tape must fail");
            assert_eq!(duplicate.kind(), io::ErrorKind::AlreadyExists);
        }

        let index_raw =
            fs::read_to_string(tap_root.path().join("index.jsonl")).expect("index.jsonl");
        let index_line: Value = serde_json::from_str(index_raw.lines().next().expect("index line"))
            .expect("valid index");
        let manifest_path = index_line["manifest"].as_str().expect("manifest path");
        let manifest: Value =
            serde_json::from_slice(&fs::read(manifest_path).expect("manifest bytes"))
                .expect("valid manifest");
        let entry = &manifest["evidence"]["native-tape"];
        let tape_path = entry["path"].as_str().expect("native tape path");
        let recorded_sha = entry["sha256"].as_str().expect("native tape sha256");
        assert_eq!(entry["events"], events.len());
        assert_eq!(entry["overflowed"], false);

        let tape_bytes = fs::read(tape_path).expect("native tape bytes");
        assert_eq!(hex::encode(Sha256::digest(&tape_bytes)), recorded_sha);
        let tape_text = std::str::from_utf8(&tape_bytes).expect("utf-8 jsonl");
        let parsed: Vec<Value> = tape_text
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
            .collect();
        assert_eq!(parsed.len(), events.len());
        assert!(parsed.iter().any(|line| {
            line["probe"] == "retain_native_unit"
                && line["wall_ns"].is_number()
                && line["fields"].as_array().is_some_and(|fields| {
                    fields
                        .iter()
                        .any(|pair| pair == &serde_json::json!(["seq", 7]))
                })
        }));
        drop(trace);
    }
}
