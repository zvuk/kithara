use std::{num::NonZeroU32, ops::Range};

use kithara_key::{KeyEstimate, Mode, MusicalKey, PitchClass};

use super::track::{read_ranges, write_ranges};
use crate::{
    ActiveBounds, AnalysisFingerprint, BeatArtifact, BeatGridModel, BeatSnapshot, BeatState,
    EnergyMap, LoudnessSummary, TrackAnalysis, Waveform, WeightedLoudness,
    artifact::BeatEvidence,
    blob::{BlobError, Reader, Writer},
    consts,
};

#[derive(Default)]
pub(super) struct Sections {
    pub(super) fingerprint: AnalysisFingerprint,
    pub(super) grid: Option<BeatGridModel>,
    pub(super) confidence: Option<f32>,
    pub(super) beat: Option<BeatSnapshot>,
    pub(super) waveform: Option<Waveform>,
    pub(super) key: Option<KeyEstimate>,
    pub(super) energy: Option<EnergyMap>,
    pub(super) loudness: Option<LoudnessSummary>,
    pub(super) bounds: Option<ActiveBounds>,
    pub(super) weighted: Option<WeightedLoudness>,
}

impl Sections {
    pub(super) fn read(reader: &mut Reader<'_>, rate: NonZeroU32) -> Result<Self, BlobError> {
        let mut sections = Self::default();
        let (
            mut beat_tag,
            mut wave_tag,
            mut key_tag,
            mut energy_tag,
            mut loudness_tag,
            mut bounds_tag,
            mut weighted_tag,
        ) = (None, None, None, None, None, None, None);
        let mut beat_evidence: Option<BeatEvidence> = None;
        let mut seen = 0u16;
        while reader.remaining() > 0 {
            let id = reader.read_u8()?;
            if !matches!(
                id,
                1..=7 | WeightedLoudness::TLV | consts::BEAT_EVIDENCE_TLV
            ) {
                return Err(BlobError::Corrupt);
            }
            let bit = 1u16 << u16::from(id);
            let seen_before = seen;
            if seen_before & bit != 0 {
                return Err(BlobError::Corrupt);
            }
            seen |= bit;
            let tag = reader.read_str()?;
            let tag = (!tag.is_empty()).then_some(tag);
            let len = reader.read_u32()? as usize;
            let bytes = reader.read_slice(len)?;
            match id {
                1 | 7 | consts::BEAT_EVIDENCE_TLV => {
                    merge_beat_tag(&mut beat_tag, tag, seen_before)?;
                }
                2 => key_tag = tag,
                3 => energy_tag = tag,
                4 => loudness_tag = tag,
                5 => bounds_tag = tag,
                6 => wave_tag = tag,
                WeightedLoudness::TLV => weighted_tag = tag,
                _ => return Err(BlobError::Corrupt),
            }
            if id == consts::BEAT_EVIDENCE_TLV {
                beat_evidence = Some(read_beat_evidence(bytes)?);
            } else {
                sections.read_payload(id, bytes, rate)?;
            }
        }
        if let Some(evidence) = beat_evidence {
            attach_beat_evidence(&mut sections, evidence)?;
        }
        sections.fingerprint = AnalysisFingerprint::builder()
            .maybe_beat(beat_tag)
            .maybe_waveform(wave_tag)
            .maybe_key(key_tag)
            .maybe_energy(energy_tag)
            .maybe_loudness(loudness_tag)
            .maybe_bounds(bounds_tag)
            .maybe_weighted_loudness(weighted_tag)
            .build();
        Ok(sections)
    }

    fn read_grid(&mut self, bytes: &[u8]) -> Result<(), BlobError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut grid = Reader::new(bytes);
        self.confidence = grid.read_bool()?.then(|| grid.read_f32()).transpose()?;
        if self
            .confidence
            .is_some_and(|value| !(0.0..=1.0).contains(&value))
        {
            return Err(BlobError::Corrupt);
        }
        self.grid = Some(
            serde_json::from_slice(grid.read_slice(grid.remaining())?)
                .map_err(|_| BlobError::Corrupt)?,
        );
        Ok(())
    }

    fn read_payload(&mut self, id: u8, bytes: &[u8], rate: NonZeroU32) -> Result<(), BlobError> {
        match id {
            1 => self.read_grid(bytes)?,
            2 if !bytes.is_empty() => self.key = Some(read_key(bytes)?),
            6 if !bytes.is_empty() => {
                self.waveform = Some(Waveform::try_from(bytes).map_err(|_| BlobError::Corrupt)?);
            }
            3 if !bytes.is_empty() => self.energy = Some(EnergyMap::read_section(bytes, rate)?),
            4 if !bytes.is_empty() => self.loudness = Some(LoudnessSummary::read_section(bytes)?),
            5 if !bytes.is_empty() => self.bounds = Some(ActiveBounds::read_section(bytes)?),
            WeightedLoudness::TLV => {
                self.weighted = (!bytes.is_empty())
                    .then(|| WeightedLoudness::read_section(bytes, rate))
                    .transpose()?;
            }
            2..=6 => {}
            7 => self.beat = Some(read_beat(bytes)?),
            _ => return Err(BlobError::Corrupt),
        }
        Ok(())
    }

    pub(super) fn write(out: &mut Vec<u8>, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        analysis.validate_metrics()?;
        analysis.validate_weighted()?;
        let tags = analysis.fingerprint();
        write_tagged(out, 1, tags.beat(), analysis.grid(), |grid, out| {
            let mut writer = Writer::new(out);
            writer.write_bool(analysis.grid_confidence().is_some());
            if let Some(confidence) = analysis.grid_confidence() {
                writer.write_f32(confidence);
            }
            serde_json::to_writer(out, grid).map_err(|_| BlobError::Corrupt)
        })?;
        write_tagged(out, 2, tags.key(), analysis.key(), |key, out| {
            let mut writer = Writer::new(out);
            writer.write_u8(key.key().tonic.semitone());
            writer.write_bool(key.key().mode == Mode::Minor);
            writer.write_f32(key.strength());
            Ok(())
        })?;
        write_tagged(out, 3, tags.energy(), analysis.energy(), |energy, out| {
            energy.write_section(out)
        })?;
        write_tagged(
            out,
            4,
            tags.loudness(),
            analysis.loudness(),
            |value, out| {
                value.write_section(out);
                Ok(())
            },
        )?;
        write_tagged(
            out,
            5,
            tags.bounds(),
            analysis.active_bounds(),
            |value, out| {
                value.write_section(out);
                Ok(())
            },
        )?;
        write_tagged(
            out,
            6,
            tags.waveform(),
            analysis.waveform(),
            |waveform, out| {
                waveform.write_to(out);
                Ok(())
            },
        )?;
        if let Some(beat) = analysis.beat() {
            write_tagged(out, 7, tags.beat(), Some(beat), |beat, out| {
                let mut writer = Writer::new(out);
                writer.write_bool(beat.state() == BeatState::Final);
                write_ranges(
                    &mut writer,
                    beat.unanalysed().len(),
                    beat.unanalysed().iter(),
                );
                beat.artifact().write_to(out);
                Ok(())
            })?;
            if let Some(evidence) = beat.evidence().filter(|evidence| !evidence.is_empty()) {
                write_tagged(
                    out,
                    consts::BEAT_EVIDENCE_TLV,
                    tags.beat(),
                    Some(evidence),
                    |evidence, out| {
                        write_beat_evidence(evidence, out);
                        Ok(())
                    },
                )?;
            }
        }
        write_tagged(
            out,
            WeightedLoudness::TLV,
            tags.weighted_loudness(),
            analysis.weighted_loudness(),
            WeightedLoudness::write_section,
        )?;
        Ok(())
    }
}

fn merge_beat_tag(
    current: &mut Option<String>,
    tag: Option<String>,
    seen_before: u16,
) -> Result<(), BlobError> {
    if seen_before & consts::BEAT_TAG_MASK != 0 && *current != tag {
        return Err(BlobError::Corrupt);
    }
    *current = tag;
    Ok(())
}

fn attach_beat_evidence(sections: &mut Sections, evidence: BeatEvidence) -> Result<(), BlobError> {
    let Some(beat) = sections.beat.as_mut() else {
        return Err(BlobError::Corrupt);
    };
    let Some(grid) = sections.grid.as_ref() else {
        return Err(BlobError::Corrupt);
    };
    validate_extrapolated_edges(&grid.as_raw().beats, evidence.extrapolated())?;
    beat.set_evidence(Some(evidence));
    Ok(())
}

fn validate_extrapolated_edges(
    beats: &[kithara_beat::GridBeat],
    ranges: &[Range<i64>],
) -> Result<(), BlobError> {
    let valid = match ranges {
        [only] => {
            contiguous_prefix_len(beats, only).is_some()
                || contiguous_suffix_len(beats, only).is_some()
        }
        [first, second] => matches!(
            (
                contiguous_prefix_len(beats, first),
                contiguous_suffix_len(beats, second),
            ),
            (Some(prefix), Some(suffix)) if prefix + suffix < beats.len()
        ),
        _ => false,
    };
    valid.then_some(()).ok_or(BlobError::Corrupt)
}

fn contiguous_prefix_len(beats: &[kithara_beat::GridBeat], range: &Range<i64>) -> Option<usize> {
    let first = beats.first()?;
    if range.start != first.ordinal {
        return None;
    }
    let len = usize::try_from(range.start.abs_diff(range.end))
        .ok()
        .filter(|&len| len > 0 && len < beats.len())?;
    contiguous_ordinal_run(&beats[..len], range.start).then_some(len)
}

fn contiguous_suffix_len(beats: &[kithara_beat::GridBeat], range: &Range<i64>) -> Option<usize> {
    let last = beats.last()?;
    if last.ordinal.checked_add(1) != Some(range.end) {
        return None;
    }
    let len = usize::try_from(range.start.abs_diff(range.end))
        .ok()
        .filter(|&len| len > 0 && len < beats.len())?;
    let offset = beats.len() - len;
    contiguous_ordinal_run(&beats[offset..], range.start).then_some(len)
}

fn contiguous_ordinal_run(beats: &[kithara_beat::GridBeat], start: i64) -> bool {
    beats.iter().enumerate().all(|(idx, beat)| {
        i64::try_from(idx)
            .ok()
            .and_then(|offset| start.checked_add(offset))
            == Some(beat.ordinal)
    })
}

fn encode_zigzag_i64(value: i64) -> u64 {
    let raw = u64::from_le_bytes(value.to_le_bytes());
    if value >= 0 {
        raw << 1
    } else {
        ((!raw) << 1) | 1
    }
}

fn decode_zigzag_i64(encoded: u64) -> i64 {
    let magnitude = encoded >> 1;
    let raw = if encoded & 1 == 1 {
        !magnitude
    } else {
        magnitude
    };
    i64::from_le_bytes(raw.to_le_bytes())
}

fn write_beat_evidence(evidence: &BeatEvidence, out: &mut Vec<u8>) {
    let mut writer = Writer::new(out);
    writer.write_varint(evidence.extrapolated().len() as u64);
    for range in evidence.extrapolated() {
        writer.write_varint(encode_zigzag_i64(range.start));
        writer.write_varint(range.start.abs_diff(range.end));
    }
}

fn read_beat_evidence(bytes: &[u8]) -> Result<BeatEvidence, BlobError> {
    if bytes.is_empty() {
        return Err(BlobError::Corrupt);
    }
    let mut reader = Reader::new(bytes);
    let count = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count == 0 || count > consts::EXTRAPOLATION_MAX_RANGES || count > reader.remaining() / 2 {
        return Err(BlobError::Corrupt);
    }
    let max_horizon = consts::EXTRAPOLATION_MAX_HORIZON_BEATS.unsigned_abs();
    let mut extrapolated: Vec<Range<i64>> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        let start = decode_zigzag_i64(reader.read_varint()?);
        let len = reader.read_varint()?;
        if len == 0 || len > max_horizon {
            return Err(BlobError::Corrupt);
        }
        let end = start.checked_add_unsigned(len).ok_or(BlobError::Corrupt)?;
        if extrapolated
            .last()
            .is_some_and(|previous| previous.end >= start)
        {
            return Err(BlobError::Corrupt);
        }
        extrapolated.push(start..end);
    }
    reader.finish()?;
    Ok(BeatEvidence::from_extrapolated(extrapolated))
}

fn read_beat(bytes: &[u8]) -> Result<BeatSnapshot, BlobError> {
    let mut marks = Reader::new(bytes);
    let state = if marks.read_bool()? {
        BeatState::Final
    } else {
        BeatState::Provisional
    };
    let unanalysed = read_ranges(&mut marks)?;
    let artifact = BeatArtifact::try_from(marks.read_slice(marks.remaining())?)
        .map_err(|_| BlobError::Corrupt)?;
    Ok(BeatSnapshot::new(artifact, state, unanalysed))
}

fn write_tagged<T>(
    out: &mut Vec<u8>,
    id: u8,
    tag: Option<&str>,
    payload: Option<T>,
    encode: impl FnOnce(T, &mut Vec<u8>) -> Result<(), BlobError>,
) -> Result<(), BlobError> {
    if tag.is_none() && payload.is_none() {
        return Ok(());
    }
    let mut writer = Writer::new(out);
    writer.write_u8(id);
    writer.write_str(tag.unwrap_or_default())?;
    writer.write_u32(0);
    let start = out.len();
    if let Some(payload) = payload {
        encode(payload, out)?;
    }
    let len = u32::try_from(out.len() - start).map_err(|_| BlobError::TooLarge)?;
    out[start - 4..start].copy_from_slice(&len.to_le_bytes());
    Ok(())
}

fn read_key(bytes: &[u8]) -> Result<KeyEstimate, BlobError> {
    let mut reader = Reader::new(bytes);
    let tonic = PitchClass::try_from(reader.read_u8()?).map_err(|_| BlobError::Corrupt)?;
    let mode = if reader.read_bool()? {
        Mode::Minor
    } else {
        Mode::Major
    };
    let strength = reader.read_f32()?;
    reader.finish()?;
    KeyEstimate::new(MusicalKey { mode, tonic }, strength).ok_or(BlobError::Corrupt)
}
