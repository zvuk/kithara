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
    pub(crate) runs: Vec<PercussionRunResume>,
}

pub(crate) type FrameFluxResume = [f32; consts::PERCUSSION_FLUX_SLOTS];
type PercussionEventResume = (u64, u16, u16, u16);

#[derive(Clone)]
pub(crate) struct PercussionWindowResume {
    pub(crate) first_amps: Box<[f32]>,
    pub(crate) last_amps: Box<[f32]>,
}

impl PercussionWindowResume {
    fn decode(reader: &mut Reader<'_>, amp_len: usize) -> Result<Self, BlobError> {
        Ok(Self {
            first_amps: read_exact_samples(reader, amp_len, true)?,
            last_amps: read_exact_samples(reader, amp_len, true)?,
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
        writer.write_len(self.runs.len());
        for run in &self.runs {
            run.encode(writer);
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        const MIN_RUN_BYTES: usize = 24;
        let rate = reader.read_u32()?;
        let fft_len = consts::percussion_fft_len(rate).ok_or(BlobError::Corrupt)?;
        let channels = reader.read_bool()?.then(|| reader.read_u16()).transpose()?;
        if channels == Some(0) {
            return Err(BlobError::Corrupt);
        }
        let count = reader.read_count(MIN_RUN_BYTES)?;
        if channels.is_some() != (count > 0) {
            return Err(BlobError::Corrupt);
        }
        let ch = channels.map_or(0, usize::from);
        let mut runs: Vec<PercussionRunResume> = Vec::with_capacity(count.min(MAX_PREALLOC));
        let mut prev_end: Option<u64> = None;
        for _ in 0..count {
            let run = PercussionRunResume::decode(reader, ch, fft_len)?;
            if prev_end.is_some_and(|prev| prev >= run.start) {
                return Err(BlobError::Corrupt);
            }
            prev_end = Some(run.end);
            runs.push(run);
        }
        Ok(Self {
            rate,
            channels,
            runs,
        })
    }

    fn validate(&self, taken: &RangeSet<u64>) -> Result<(), BlobError> {
        let fft_len = consts::percussion_fft_len(self.rate).ok_or(BlobError::Corrupt)?;
        let Some(ch) = self.channels.map(usize::from) else {
            return (self.runs.is_empty() && taken.is_empty())
                .then_some(())
                .ok_or(BlobError::Corrupt);
        };
        if ch == 0 || self.runs.len() != taken.len() {
            return Err(BlobError::Corrupt);
        }
        let ok = self
            .runs
            .iter()
            .zip(taken.iter())
            .all(|(run, range)| run_matches_shape(run, range, ch, fft_len));
        ok.then_some(()).ok_or(BlobError::Corrupt)
    }
}

fn run_matches_shape(
    run: &PercussionRunResume,
    range: &std::ops::Range<u64>,
    ch: usize,
    fft_len: usize,
) -> bool {
    let s = run.shape(fft_len);
    let amp_len = ch * consts::PERCUSSION_AMP_SLOTS;
    run.start == range.start
        && run.end == range.end
        && run.head_pcm.len() == s.head_frames * ch
        && run.tail_pcm.len() == s.tail_frames * ch
        && run
            .window
            .as_ref()
            .map(|w| (w.first_amps.len(), w.last_amps.len()))
            == s.window.map(|_| (amp_len, amp_len))
        && run.left_flux.len() == s.left_flux_len
        && run.right_flux.len() == s.right_flux_len
        && run
            .events
            .iter()
            .all(|&(f, ..)| s.event_frames.as_ref().is_some_and(|r| r.contains(&f)))
}

impl PercussionRunResume {
    #[cfg(any(feature = "analysis-beat", test))]
    fn encode(&self, writer: &mut Writer<'_>) {
        writer.write_u64(self.start);
        writer.write_u64(self.end);
        writer.write_samples(&self.head_pcm);
        writer.write_samples(&self.tail_pcm);
        if let Some(w) = &self.window {
            writer.write_samples(&w.first_amps);
            writer.write_samples(&w.last_amps);
        }
        write_flux_slice(writer, &self.left_flux);
        write_flux_slice(writer, &self.right_flux);
        writer.write_len(self.events.len());
        for &(frame, k, s, a) in &self.events {
            writer.write_u64(frame);
            writer.write_u16(k);
            writer.write_u16(s);
            writer.write_u16(a);
        }
    }

    pub(crate) fn shape(&self, fft_len: usize) -> PercussionRunShape {
        expected_run_shape(self.start, self.end, fft_len)
    }

    fn decode(reader: &mut Reader<'_>, ch: usize, fft_len: usize) -> Result<Self, BlobError> {
        let (start, end) = (reader.read_u64()?, reader.read_u64()?);
        if start >= end {
            return Err(BlobError::Corrupt);
        }
        let shape = expected_run_shape(start, end, fft_len);
        let mul = |n: usize| n.checked_mul(ch).ok_or(BlobError::Corrupt);
        let (amp_len, head_len, tail_len) = (
            mul(consts::PERCUSSION_AMP_SLOTS)?,
            mul(shape.head_frames)?,
            mul(shape.tail_frames)?,
        );
        let head_pcm = read_exact_samples(reader, head_len, false)?;
        let tail_pcm = read_exact_samples(reader, tail_len, false)?;
        let window = shape
            .window
            .map(|_| PercussionWindowResume::decode(reader, amp_len))
            .transpose()?;
        let left_flux = read_exact_flux_slice(reader, shape.left_flux_len)?;
        let right_flux = read_exact_flux_slice(reader, shape.right_flux_len)?;
        let events = read_resume_events(reader, shape.event_frames)?;
        Ok(Self {
            start,
            end,
            head_pcm,
            tail_pcm,
            window,
            left_flux,
            right_flux,
            events,
        })
    }
}

#[derive(Default)]
pub(crate) struct PercussionRunShape {
    pub(crate) head_frames: usize,
    pub(crate) tail_frames: usize,
    pub(crate) window: Option<(u64, u64)>,
    pub(crate) left_flux_len: usize,
    pub(crate) left_clamped: u64,
    pub(crate) right_emitted: bool,
    pub(crate) right_start: u64,
    pub(crate) right_flux_len: usize,
    pub(crate) event_frames: Option<std::ops::RangeInclusive<u64>>,
}

fn expected_run_shape(start: u64, end: u64, fft_len: usize) -> PercussionRunShape {
    let (span, edge) = (end.saturating_sub(start), fft_len.saturating_sub(1) as u64);
    let hop = (fft_len / consts::PERCUSSION_FFT_HOP_DIVISOR).max(1) as u64;
    let tail_frames = usize::try_from(span.min(edge)).unwrap_or(0);
    let head_frames = if start == 0 { 0 } else { tail_frames };
    let first = start.div_ceil(hop);
    let window = end
        .checked_sub(fft_len as u64)
        .map(|s| s / hop)
        .filter(|&last| first <= last)
        .map(|last| (first, last));
    let mut shape = PercussionRunShape {
        head_frames,
        tail_frames,
        window,
        ..PercussionRunShape::default()
    };
    let Some((first, last)) = window else {
        return shape;
    };
    let (win_count, halo) = (last - first + 1, consts::PERCUSSION_FLUX_HALO as u64);
    let (max_flux, tail_cap) = (
        consts::PERCUSSION_MAX_FLUX_LEN as u64,
        consts::PERCUSSION_MAX_FLUX_LEN - 1,
    );
    let (right_pushed, left_len) = if start == 0 {
        shape.left_clamped = win_count.saturating_sub(halo).min(halo);
        (win_count, 0)
    } else {
        (
            win_count - 1,
            usize::try_from(win_count.min(max_flux)).unwrap_or(0),
        )
    };
    shape.left_flux_len = left_len;
    if right_pushed >= max_flux {
        shape.right_emitted = true;
        shape.right_start = last + 1 - tail_cap as u64;
        shape.right_flux_len = tail_cap;
    } else if right_pushed > 0 {
        shape.right_start = if start == 0 { 0 } else { first + 1 };
        shape.right_flux_len = usize::try_from(right_pushed).unwrap_or(0);
    }
    let event_indices = if start == 0 {
        (win_count > halo + 1).then_some((1, last - halo))
    } else {
        (right_pushed >= max_flux).then_some((first + 1 + halo, last - halo))
    };
    shape.event_frames = event_indices.map(|(lo, hi)| {
        let (center, half) = ((fft_len as u64 - hop) / 2, hop / 2);
        (lo * hop + center - half)..=(hi * hop + center + half)
    });
    shape
}

fn read_exact_samples(
    reader: &mut Reader<'_>,
    exact_len: usize,
    nonneg: bool,
) -> Result<Box<[f32]>, BlobError> {
    if reader.read_count(size_of::<f32>())? != exact_len {
        return Err(BlobError::Corrupt);
    }
    (0..exact_len)
        .map(|_| {
            let v = reader.read_f32()?;
            (v.is_finite() && (!nonneg || v >= 0.0))
                .then_some(v)
                .ok_or(BlobError::Corrupt)
        })
        .collect()
}

fn read_resume_events(
    reader: &mut Reader<'_>,
    event_frames: Option<std::ops::RangeInclusive<u64>>,
) -> Result<Vec<PercussionEventResume>, BlobError> {
    const RESUME_EVENT_BYTES: usize = 14;
    let ev_count = reader.read_count(RESUME_EVENT_BYTES)?;
    if ev_count > consts::PERCUSSION_MAX_EVENTS {
        return Err(BlobError::Corrupt);
    }
    if ev_count == 0 {
        return Ok(Vec::new());
    }
    let Some(allowed) = event_frames else {
        return Err(BlobError::Corrupt);
    };
    let mut prev_frame: Option<u64> = None;
    let mut events: Vec<PercussionEventResume> = Vec::with_capacity(ev_count.min(MAX_PREALLOC));
    for _ in 0..ev_count {
        let (frame, k, s, a) = (
            reader.read_u64()?,
            reader.read_u16()?,
            reader.read_u16()?,
            reader.read_u16()?,
        );
        if !allowed.contains(&frame)
            || (k == 0 && s == 0 && a == 0)
            || prev_frame.is_some_and(|prev| prev >= frame)
        {
            return Err(BlobError::Corrupt);
        }
        prev_frame = Some(frame);
        events.push((frame, k, s, a));
    }
    Ok(events)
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

fn read_exact_flux_slice(
    reader: &mut Reader<'_>,
    exact_len: usize,
) -> Result<Vec<FrameFluxResume>, BlobError> {
    if reader.read_count(size_of::<FrameFluxResume>())? != exact_len {
        return Err(BlobError::Corrupt);
    }
    (0..exact_len)
        .map(|_| {
            let mut row = [0.0_f32; consts::PERCUSSION_FLUX_SLOTS];
            for slot in &mut row {
                let v = reader.read_f32()?;
                if !v.is_finite() || v < 0.0 {
                    return Err(BlobError::Corrupt);
                }
                *slot = v;
            }
            Ok(row)
        })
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
        const AMPS: usize = 2 * consts::PERCUSSION_AMP_SLOTS;

        fn make_win() -> PercussionWindowResume {
            PercussionWindowResume {
                first_amps: vec![0.0; AMPS].into_boxed_slice(),
                last_amps: vec![0.0; AMPS].into_boxed_slice(),
            }
        }
        let taken = |r: std::ops::Range<u64>| std::iter::once(r).collect::<RangeSet<u64>>();
        let ok = |p: &PercussionResume, t: &RangeSet<u64>| assert!(roundtrip(p, t).is_ok());
        let bad = |p: &PercussionResume, t: &RangeSet<u64>| {
            assert!(matches!(roundtrip(p, t), Err(BlobError::Corrupt)));
        };
        let make = |s: u64, e: u64, left, right, events| {
            let edge = usize::try_from((e - s).min(2_047)).expect("edge") * 2;
            PercussionResume {
                rate: 48_000,
                channels: Some(2),
                runs: vec![PercussionRunResume {
                    head_pcm: vec![0.0; if s == 0 { 0 } else { edge }].into_boxed_slice(),
                    tail_pcm: vec![0.0; edge].into_boxed_slice(),
                    window: (e >= s + 2_048).then(make_win),
                    left_flux: vec![[0.0; consts::PERCUSSION_FLUX_SLOTS]; left],
                    right_flux: vec![[0.0; consts::PERCUSSION_FLUX_SLOTS]; right],
                    events,
                    ..valid_run(s, e)
                }],
            }
        };
        let short_t = taken(0..4);
        ok(&make(0, 4, 0, 0, vec![]), &short_t);
        for m in [
            (|p| p.runs[0].tail_pcm = vec![0.0; 6].into_boxed_slice()) as fn(&mut PercussionResume),
            |p| p.runs[0].head_pcm = vec![0.0; 2].into_boxed_slice(),
            |p| p.channels = None,
            |p| p.runs[0].window = Some(make_win()),
        ] {
            let mut c = make(0, 4, 0, 0, vec![]);
            m(&mut c);
            bad(&c, &short_t);
        }
        let win_t = taken(0..15_000);
        let mk_w = |ev| make(0, 15_000, 0, 48, vec![(ev, 1, 0, 0)]);
        for ev in [1_024, 7_680] {
            ok(&mk_w(ev), &win_t);
        }
        bad(&mk_w(1_024), &short_t);
        for m in [
            (|p| p.runs[0].window = None) as fn(&mut PercussionResume),
            |p| {
                p.runs[0].window.as_mut().expect("win").first_amps =
                    vec![0.0; consts::PERCUSSION_AMP_SLOTS].into_boxed_slice();
            },
            |p| _ = p.runs[0].right_flux.pop(),
            |p| p.runs[0].right_flux[0][2] = -0.1,
        ] {
            let mut c = mk_w(1_024);
            m(&mut c);
            bad(&c, &win_t);
        }
        for ev in [1_023, 7_681, 14_999, 15_000] {
            bad(&mk_w(ev), &win_t);
        }
        let skip_t = taken(0..8_400);
        ok(&make(0, 8_400, 0, 25, vec![]), &skip_t);
        bad(&make(0, 8_400, 0, 25, vec![(1_024, 1, 0, 0)]), &skip_t);
        let nz_t = taken(256..15_512);
        let mk_nz = |ev| make(256, 15_512, 49, 48, vec![(ev, 1, 0, 0)]);
        for ev in [7_424, 8_192] {
            ok(&mk_nz(ev), &nz_t);
        }
        for ev in [7_423, 8_193, 15_000] {
            bad(&mk_nz(ev), &nz_t);
        }
        let over_cap = consts::PERCUSSION_MAX_EVENTS + 1;
        let mut raw = Vec::new();
        Writer::new(&mut raw).write_len(over_cap);
        raw.resize(raw.len() + over_cap * 14, 0);
        let mut reader = Reader::new(&raw);
        let res = read_resume_events(&mut reader, Some(0..=1_000_000));
        assert!(matches!(res, Err(BlobError::Corrupt)) && reader.remaining() == over_cap * 14);
    }
}
