use std::{collections::BTreeSet, num::NonZeroU64};

use kithara_blob::CoverageRead;
use kithara_key::KeyResume;
use kithara_platform::sync::Arc;
use kithara_signal::FrameCoverage;
use kithara_waveform::WaveformResume;
use rangemap::RangeSet;

use super::{EnergyResume, LoudnessResume};
use crate::{
    BlobError,
    blob::{
        MAX_PREALLOC, Reader, Writer,
        frame::{read_frame, write_frame},
    },
};

/// Which analyzers a resume record carries state for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResumeShape {
    pub(crate) beat: bool,
    pub(crate) energy: bool,
    pub(crate) key: bool,
    pub(crate) loudness: bool,
    pub(crate) waveform: bool,
}

#[derive(Clone, derive_more::Debug)]
pub(crate) struct AnalysisResume {
    shape: ResumeShape,
    #[debug("{:?}", self.bytes.len())]
    bytes: Arc<[u8]>,
    chunk_frames: NonZeroU64,
}

impl AnalysisResume {
    pub(crate) fn capture(
        chunk_frames: NonZeroU64,
        waveform: Option<&[u8]>,
        beat: Option<&[u8]>,
        key: Option<&[u8]>,
        energy: Option<&[u8]>,
        loudness: Option<&[u8]>,
    ) -> Self {
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        writer.write_u64(chunk_frames.get());
        write_section(&mut writer, waveform);
        write_section(&mut writer, beat);
        write_section(&mut writer, key);
        write_section(&mut writer, energy);
        write_section(&mut writer, loudness);
        Self {
            chunk_frames,
            bytes: Arc::from(bytes),
            shape: ResumeShape {
                beat: beat.is_some(),
                energy: energy.is_some(),
                key: key.is_some(),
                loudness: loudness.is_some(),
                waveform: waveform.is_some(),
            },
        }
    }

    pub(crate) fn decode(&self) -> Result<ResumeState, BlobError> {
        decode_resume(&self.bytes)
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, BlobError> {
        let body = read_frame(bytes, *b"KAR\0")?;
        let state = decode_resume(&body)?;
        let bytes: Arc<[u8]> = Arc::from(body);
        Ok(Self {
            bytes,
            chunk_frames: state.chunk_frames,
            shape: ResumeShape {
                beat: state.beat.is_some(),
                energy: state.energy.is_some(),
                key: state.key.is_some(),
                loudness: state.loudness.is_some(),
                waveform: state.waveform.is_some(),
            },
        })
    }

    pub(super) const fn meta(&self) -> (NonZeroU64, ResumeShape) {
        (self.chunk_frames, self.shape)
    }

    pub(crate) fn write_to(&self, out: &mut Vec<u8>) -> Result<(), BlobError> {
        write_frame(out, *b"KAR\0", &self.bytes)
    }
}

impl TryFrom<&[u8]> for AnalysisResume {
    type Error = BlobError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Self::decode_bytes(bytes)
    }
}

pub(crate) struct ResumeState {
    pub(crate) chunk_frames: NonZeroU64,
    pub(crate) beat: Option<BeatResume>,
    pub(crate) energy: Option<EnergyResume>,
    pub(crate) key: Option<KeyResume>,
    pub(crate) loudness: Option<LoudnessResume>,
    pub(crate) waveform: Option<WaveformResume>,
}

pub(crate) struct BeatResume {
    pub(crate) origin: Option<u64>,
    pub(crate) short: BTreeSet<usize>,
    pub(crate) taken: RangeSet<u64>,
    pub(crate) runs: Vec<BeatRunResume>,
    pub(crate) windows: Vec<(usize, RawBeatsResume)>,
}

pub(crate) struct BeatRunResume {
    pub(crate) mono: Box<[f32]>,
    pub(crate) end: u64,
    pub(crate) start: u64,
}

pub(crate) struct RawBeatsResume {
    pub(crate) beats: Vec<BeatMarkResume>,
    pub(crate) downbeats: Vec<BeatMarkResume>,
}

#[derive(Clone, Copy)]
pub(crate) struct BeatMarkResume {
    pub(crate) at: f32,
    pub(crate) confidence: f32,
}

impl BeatResume {
    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let origin = reader.read_bool()?.then(|| reader.read_u64()).transpose()?;
        let runs = Self::read_runs(reader)?;
        let taken = reader.read_coverage()?;
        let windows = Self::read_windows(reader)?;
        let short = Self::read_short(reader)?;
        let resume = Self {
            origin,
            short,
            taken,
            runs,
            windows,
        };
        resume.validate()?;
        Ok(resume)
    }

    fn read_runs(reader: &mut Reader<'_>) -> Result<Vec<BeatRunResume>, BlobError> {
        let run_count = reader.read_count(24)?;
        let mut runs: Vec<BeatRunResume> = Vec::with_capacity(run_count.min(MAX_PREALLOC));
        let mut previous_end = None;
        for _ in 0..run_count {
            let run = BeatRunResume::decode(reader)?;
            if previous_end.is_some_and(|previous| previous >= run.start) {
                return Err(BlobError::Corrupt);
            }
            previous_end = Some(run.end);
            runs.push(run);
        }
        Ok(runs)
    }

    fn read_short(reader: &mut Reader<'_>) -> Result<BTreeSet<usize>, BlobError> {
        let short_count = reader.read_count(8)?;
        let mut short = BTreeSet::new();
        let mut previous = None;
        for _ in 0..short_count {
            let raw = reader.read_ordered(previous)?;
            let index = usize::try_from(raw).map_err(|_| BlobError::Corrupt)?;
            previous = Some(raw);
            short.insert(index);
        }
        Ok(short)
    }

    fn read_windows(reader: &mut Reader<'_>) -> Result<Vec<(usize, RawBeatsResume)>, BlobError> {
        let window_count = reader.read_count(24)?;
        let mut windows: Vec<(usize, RawBeatsResume)> =
            Vec::with_capacity(window_count.min(MAX_PREALLOC));
        let mut previous = None;
        for _ in 0..window_count {
            let raw = reader.read_ordered(previous)?;
            let index = usize::try_from(raw).map_err(|_| BlobError::Corrupt)?;
            previous = Some(raw);
            windows.push((
                index,
                RawBeatsResume {
                    beats: read_marks(reader)?,
                    downbeats: read_marks(reader)?,
                },
            ));
        }
        Ok(windows)
    }

    fn validate(&self) -> Result<(), BlobError> {
        if self.runs.iter().any(|run| run.mono.is_empty())
            || self
                .runs
                .iter()
                .any(|run| !self.taken.covers(&(run.start..run.end)))
            || self.short.iter().any(|index| {
                self.windows
                    .binary_search_by_key(index, |(at, _)| *at)
                    .is_err()
            })
            || self.windows.iter().any(|(_, raw)| {
                raw.beats
                    .iter()
                    .chain(&raw.downbeats)
                    .any(|mark| !mark.at.is_finite() || !mark.confidence.is_finite())
            })
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

impl BeatRunResume {
    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let start = reader.read_u64()?;
        let end = reader.read_u64()?;
        if start >= end {
            return Err(BlobError::Corrupt);
        }
        Ok(Self {
            start,
            end,
            mono: reader.read_samples()?,
        })
    }
}

fn write_section(writer: &mut Writer<'_>, bytes: Option<&[u8]>) {
    let bytes = bytes.unwrap_or_default();
    writer.write_len(bytes.len());
    writer.write_bytes(bytes);
}

fn decode_resume(bytes: &[u8]) -> Result<ResumeState, BlobError> {
    let mut reader = Reader::new(bytes);
    let chunk_frames = NonZeroU64::new(reader.read_u64()?).ok_or(BlobError::Corrupt)?;
    let waveform = decode_section(&mut reader, WaveformResume::decode)?;
    let beat = decode_section(&mut reader, BeatResume::decode)?;
    let key = decode_section(&mut reader, KeyResume::decode)?;
    let energy = decode_section(&mut reader, EnergyResume::decode)?;
    let loudness = decode_section(&mut reader, LoudnessResume::decode)?;
    reader.finish()?;
    Ok(ResumeState {
        chunk_frames,
        beat,
        energy,
        key,
        loudness,
        waveform,
    })
}

fn decode_section<T>(
    reader: &mut Reader<'_>,
    decode: impl FnOnce(&mut Reader<'_>) -> Result<T, BlobError>,
) -> Result<Option<T>, BlobError> {
    let bytes = reader.read_section()?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let mut section = Reader::new(bytes);
    let value = decode(&mut section)?;
    section.finish()?;
    Ok(Some(value))
}

fn read_marks(reader: &mut Reader<'_>) -> Result<Vec<BeatMarkResume>, BlobError> {
    let count = reader.read_count(8)?;
    let mut marks: Vec<BeatMarkResume> = Vec::with_capacity(count.min(MAX_PREALLOC));
    for _ in 0..count {
        let at = reader.read_f32()?;
        let confidence = reader.read_f32()?;
        if !at.is_finite() || at < 0.0 || !confidence.is_finite() {
            return Err(BlobError::Corrupt);
        }
        marks.push(BeatMarkResume { at, confidence });
    }
    Ok(marks)
}
