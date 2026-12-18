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
    consts,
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
    pub(crate) percussion: Option<PercussionResume>,
}

pub(crate) struct PercussionResume {
    pub(crate) rate: u32,
    pub(crate) channels: Option<u16>,
    pub(crate) observed_frames: u64,
    pub(crate) runs: Vec<PercussionRunResume>,
}

pub(crate) type FrameFluxResume = [f32; consts::PERCUSSION_FLUX_SLOTS];
type PercussionEventResume = (u64, u16, u16, u16);

#[derive(Clone)]
pub(crate) struct PercussionWindowResume {
    pub(crate) first_idx: u64,
    pub(crate) last_idx: u64,
    pub(crate) first_amps: Box<[f32]>,
    pub(crate) last_amps: Box<[f32]>,
}

impl PercussionWindowResume {
    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        Ok(Self {
            first_idx: reader.read_u64()?,
            last_idx: reader.read_u64()?,
            first_amps: reader.read_samples()?,
            last_amps: reader.read_samples()?,
        })
    }
}

pub(crate) struct PercussionRunResume {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) head_pcm: Box<[f32]>,
    pub(crate) tail_pcm: Box<[f32]>,
    pub(crate) window: Option<PercussionWindowResume>,
    pub(crate) left_flux: Vec<FrameFluxResume>,
    pub(crate) left_clamped_until: u64,
    pub(crate) right_emitted_any: bool,
    pub(crate) right_start_idx: u64,
    pub(crate) right_flux: Vec<FrameFluxResume>,
    pub(crate) events: Vec<PercussionEventResume>,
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
        let percussion = reader
            .read_bool()?
            .then(|| PercussionResume::decode(reader))
            .transpose()?;
        let resume = Self {
            origin,
            short,
            taken,
            runs,
            windows,
            percussion,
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
        if let Some(perc) = &self.percussion {
            perc.validate(&self.taken)?;
        }
        Ok(())
    }
}

impl PercussionResume {
    #[cfg(any(feature = "analysis-beat", test))]
    pub(crate) fn encode(&self, writer: &mut Writer<'_>) {
        writer.write_u32(self.rate);
        writer.write_bool(self.channels.is_some());
        if let Some(ch) = self.channels {
            writer.write_u16(ch);
        }
        writer.write_u64(self.observed_frames);
        writer.write_len(self.runs.len());
        for run in &self.runs {
            run.encode(writer);
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        const MIN_RUN_BYTES: usize = 24;
        let rate = reader.read_u32()?;
        if rate < consts::PERCUSSION_MIN_SAMPLE_RATE {
            return Err(BlobError::Corrupt);
        }
        let channels = reader.read_bool()?.then(|| reader.read_u16()).transpose()?;
        if channels == Some(0) {
            return Err(BlobError::Corrupt);
        }
        let observed_frames = reader.read_u64()?;
        let count = reader.read_count(MIN_RUN_BYTES)?;
        let mut runs: Vec<PercussionRunResume> = Vec::with_capacity(count.min(MAX_PREALLOC));
        let mut prev_end: Option<u64> = None;
        for _ in 0..count {
            let run = PercussionRunResume::decode(reader)?;
            if prev_end.is_some_and(|prev| prev >= run.start) {
                return Err(BlobError::Corrupt);
            }
            prev_end = Some(run.end);
            runs.push(run);
        }
        Ok(Self {
            rate,
            channels,
            observed_frames,
            runs,
        })
    }

    fn validate(&self, taken: &RangeSet<u64>) -> Result<(), BlobError> {
        let max_edge = consts::percussion_fft_len(self.rate)
            .ok_or(BlobError::Corrupt)?
            .saturating_sub(1);
        let Some(ch) = self.channels.map(usize::from) else {
            return if self.runs.is_empty() {
                Ok(())
            } else {
                Err(BlobError::Corrupt)
            };
        };
        if self.runs.iter().any(|run| run.end > self.observed_frames) {
            return Err(BlobError::Corrupt);
        }
        if self.runs.iter().any(|run| run.end > self.observed_frames) {
            return Err(BlobError::Corrupt);
        }
        for run in &self.runs {
            run.validate(taken, ch, max_edge)?;
        }
        Ok(())
    }
}

impl PercussionRunResume {
    #[cfg(any(feature = "analysis-beat", test))]
    fn encode(&self, writer: &mut Writer<'_>) {
        writer.write_u64(self.start);
        writer.write_u64(self.end);
        writer.write_samples(&self.head_pcm);
        writer.write_samples(&self.tail_pcm);
        writer.write_bool(self.window.is_some());
        if let Some(w) = &self.window {
            writer.write_u64(w.first_idx);
            writer.write_u64(w.last_idx);
            writer.write_samples(&w.first_amps);
            writer.write_samples(&w.last_amps);
        }
        write_flux_slice(writer, &self.left_flux);
        writer.write_u64(self.left_clamped_until);
        writer.write_bool(self.right_emitted_any);
        writer.write_u64(self.right_start_idx);
        write_flux_slice(writer, &self.right_flux);
        writer.write_len(self.events.len());
        for &(frame, k, s, a) in &self.events {
            writer.write_u64(frame);
            writer.write_u16(k);
            writer.write_u16(s);
            writer.write_u16(a);
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let start = reader.read_u64()?;
        let end = reader.read_u64()?;
        if start >= end {
            return Err(BlobError::Corrupt);
        }
        let head_pcm = reader.read_samples()?;
        let tail_pcm = reader.read_samples()?;
        let window = reader
            .read_bool()?
            .then(|| PercussionWindowResume::decode(reader))
            .transpose()?;
        Ok(Self {
            start,
            end,
            head_pcm,
            tail_pcm,
            window,
            left_flux: read_flux_slice(reader)?,
            left_clamped_until: reader.read_u64()?,
            right_emitted_any: reader.read_bool()?,
            right_start_idx: reader.read_u64()?,
            right_flux: read_flux_slice(reader)?,
            events: read_resume_events(reader)?,
        })
    }

    fn validate(&self, taken: &RangeSet<u64>, ch: usize, max_edge: usize) -> Result<(), BlobError> {
        if !taken.covers(&(self.start..self.end))
            || self.left_flux.len() > consts::PERCUSSION_MAX_FLUX_LEN
            || self.right_flux.len() > consts::PERCUSSION_MAX_FLUX_LEN
            || self.events.len() > consts::PERCUSSION_MAX_EVENTS
        {
            return Err(BlobError::Corrupt);
        }
        validate_pcm_edges(self, ch, max_edge)?;
        validate_window_state(self, ch)?;
        validate_resume_events(&self.events)
    }
}

fn validate_pcm_edges(
    run: &PercussionRunResume,
    ch: usize,
    max_edge: usize,
) -> Result<(), BlobError> {
    if !run.head_pcm.len().is_multiple_of(ch) || !run.tail_pcm.len().is_multiple_of(ch) {
        return Err(BlobError::Corrupt);
    }
    let span = run.end.saturating_sub(run.start);
    let head_frames = run.head_pcm.len() / ch;
    let tail_frames = run.tail_pcm.len() / ch;
    if head_frames > max_edge
        || tail_frames > max_edge
        || !u64::try_from(head_frames).is_ok_and(|n| n <= span)
        || !u64::try_from(tail_frames).is_ok_and(|n| n <= span)
    {
        return Err(BlobError::Corrupt);
    }
    let valid_left_edge = if run.start == 0 {
        run.head_pcm.is_empty() && run.left_clamped_until <= consts::PERCUSSION_FLUX_HALO as u64
    } else {
        run.left_clamped_until == 0
    };
    if !valid_left_edge
        || run
            .head_pcm
            .iter()
            .chain(&run.tail_pcm)
            .any(|v| !v.is_finite())
    {
        return Err(BlobError::Corrupt);
    }
    Ok(())
}

fn validate_window_state(run: &PercussionRunResume, ch: usize) -> Result<(), BlobError> {
    let expected = ch
        .checked_mul(consts::PERCUSSION_AMP_SLOTS)
        .ok_or(BlobError::Corrupt)?;
    let valid = run.window.as_ref().map_or_else(
        || {
            run.left_flux.is_empty()
                && run.right_flux.is_empty()
                && !run.right_emitted_any
                && run.right_start_idx == 0
                && run.events.is_empty()
        },
        |w| {
            let right_ok = if run.right_flux.is_empty() {
                run.right_start_idx == 0
            } else {
                (w.first_idx..=w.last_idx).contains(&run.right_start_idx)
            };
            w.first_idx <= w.last_idx
                && right_ok
                && w.first_amps.len() == expected
                && w.last_amps.len() == expected
                && w.first_amps
                    .iter()
                    .chain(&w.last_amps)
                    .all(|v| v.is_finite() && *v >= 0.0)
        },
    );
    valid.then_some(()).ok_or(BlobError::Corrupt)
}

fn validate_resume_events(events: &[PercussionEventResume]) -> Result<(), BlobError> {
    let mut prev_frame: Option<u64> = None;
    for &(frame, k, s, a) in events {
        if (k == 0 && s == 0 && a == 0) || prev_frame.is_some_and(|prev| prev >= frame) {
            return Err(BlobError::Corrupt);
        }
        prev_frame = Some(frame);
    }
    Ok(())
}

fn read_resume_events(reader: &mut Reader<'_>) -> Result<Vec<PercussionEventResume>, BlobError> {
    const RESUME_EVENT_BYTES: usize = 14;
    let ev_count = reader.read_count(RESUME_EVENT_BYTES)?;
    (0..ev_count)
        .map(|_| {
            Ok((
                reader.read_u64()?,
                reader.read_u16()?,
                reader.read_u16()?,
                reader.read_u16()?,
            ))
        })
        .collect()
}

#[cfg(any(feature = "analysis-beat", test))]
fn write_flux_slice(writer: &mut Writer<'_>, items: &[FrameFluxResume]) {
    writer.write_len(items.len());
    for item in items {
        for &v in item {
            writer.write_f32(v);
        }
    }
}

fn read_nonneg_f32_array<const N: usize>(reader: &mut Reader<'_>) -> Result<[f32; N], BlobError> {
    let mut values = [0.0_f32; N];
    for value in &mut values {
        let v = reader.read_f32()?;
        if !v.is_finite() || v < 0.0 {
            return Err(BlobError::Corrupt);
        }
        *value = v;
    }
    Ok(values)
}

fn read_flux_slice(reader: &mut Reader<'_>) -> Result<Vec<FrameFluxResume>, BlobError> {
    const FLUX_BYTES: usize = size_of::<FrameFluxResume>();
    let count = reader.read_count(FLUX_BYTES)?;
    if count > consts::PERCUSSION_MAX_FLUX_LEN {
        return Err(BlobError::Corrupt);
    }
    (0..count)
        .map(|_| read_nonneg_f32_array::<{ consts::PERCUSSION_FLUX_SLOTS }>(reader))
        .collect()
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn valid_run(start: u64, end: u64) -> PercussionRunResume {
        PercussionRunResume {
            start,
            end,
            head_pcm: Box::new([]),
            tail_pcm: Box::new([]),
            window: None,
            left_flux: Vec::new(),
            left_clamped_until: 0,
            right_emitted_any: false,
            right_start_idx: 0,
            right_flux: Vec::new(),
            events: Vec::new(),
        }
    }

    fn roundtrip(perc: &PercussionResume, taken: &RangeSet<u64>) -> Result<(), BlobError> {
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        perc.encode(&mut writer);
        let mut reader = Reader::new(&bytes);
        let decoded = PercussionResume::decode(&mut reader)?;
        reader.finish()?;
        decoded.validate(taken)
    }

    #[kithara::test]
    fn corrupt_percussion_resume_geometry_is_rejected() {
        let taken: RangeSet<u64> = std::iter::once(0..100).collect();
        let make = || PercussionResume {
            rate: 48_000,
            channels: Some(2),
            observed_frames: 100,
            runs: vec![valid_run(0, 4)],
        };
        assert!(roundtrip(&make(), &taken).is_ok());
        let bad_cases: [fn(&mut PercussionResume); 8] = [
            |p| p.observed_frames = 3,
            |p| p.runs[0].right_start_idx = 1,
            |p| p.runs[0].tail_pcm = vec![0.0; 10].into_boxed_slice(),
            |p| p.runs[0].head_pcm = vec![0.0; 2].into_boxed_slice(),
            |p| p.channels = None,
            |p| {
                p.runs[0]
                    .left_flux
                    .push([0.0, 0.0, 0.0, 0.0, 0.0, -0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            },
            |p| {
                p.runs[0].window = Some(PercussionWindowResume {
                    first_idx: 2,
                    last_idx: 1,
                    first_amps: vec![0.0; 26].into_boxed_slice(),
                    last_amps: vec![0.0; 26].into_boxed_slice(),
                });
            },
            |p| {
                p.runs[0].window = Some(PercussionWindowResume {
                    first_idx: 0,
                    last_idx: 0,
                    first_amps: vec![0.0; 13].into_boxed_slice(),
                    last_amps: vec![0.0; 26].into_boxed_slice(),
                });
            },
        ];
        for mutate in bad_cases {
            let mut case = make();
            mutate(&mut case);
            assert!(matches!(roundtrip(&case, &taken), Err(BlobError::Corrupt)));
        }
    }
}
