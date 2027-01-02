use std::{num::NonZeroU32, ops::Range};

use kithara_key::{KeyEstimate, Mode, MusicalKey, PitchClass};

use super::track::{read_ranges, write_ranges};
use crate::{
    ActiveBounds, AnalysisFingerprint, BeatArtifact, BeatGridModel, BeatSnapshot, BeatState,
    EnergyMap, JsonFields, LoudnessSummary, PercussionEvent, PercussionObservations, PeriodWitness,
    TrackAnalysis, Waveform, WeightedLoudness,
    artifact::{BeatEvidence, InferredSeam, LocalPeakRms},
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
    pub(super) local: Option<LocalPeakRms>,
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
            mut local_tag,
        ) = (None, None, None, None, None, None, None, None);
        let mut beat_evidence: Option<(BeatEvidence, Option<PercussionObservations>)> = None;
        let mut seen = 0u16;
        while reader.remaining() > 0 {
            let id = reader.read_u8()?;
            if !matches!(
                id,
                1..=7 | WeightedLoudness::TLV | consts::BEAT_EVIDENCE_TLV | LocalPeakRms::TLV
            ) {
                return Err(BlobError::Corrupt);
            }
            let bit = 1u16 << u16::from(id);
            let seen_before = seen;
            if seen_before & bit != 0 {
                return Err(BlobError::Corrupt);
            }
            seen |= bit;
            let (tag, bytes) = read_tagged(reader)?;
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
                LocalPeakRms::TLV => local_tag = tag,
                _ => return Err(BlobError::Corrupt),
            }
            if id == consts::BEAT_EVIDENCE_TLV {
                beat_evidence = Some(read_beat_evidence(bytes)?);
            } else {
                sections.read_payload(id, bytes, rate)?;
            }
        }
        if let Some((evidence, observations)) = beat_evidence {
            attach_beat_evidence(&mut sections, evidence, observations)?;
        }
        sections.fingerprint = AnalysisFingerprint::builder()
            .maybe_beat(beat_tag)
            .maybe_waveform(wave_tag)
            .maybe_key(key_tag)
            .maybe_energy(energy_tag)
            .maybe_loudness(loudness_tag)
            .maybe_bounds(bounds_tag)
            .maybe_weighted_loudness(weighted_tag)
            .maybe_local_peak_rms(local_tag)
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
        if bytes.is_empty() && matches!(id, 1..=6 | WeightedLoudness::TLV | LocalPeakRms::TLV) {
            return Ok(());
        }
        match id {
            1 => self.read_grid(bytes)?,
            2 => self.key = Some(read_key(bytes)?),
            6 => {
                self.waveform = Some(Waveform::try_from(bytes).map_err(|_| BlobError::Corrupt)?);
            }
            3 => self.energy = Some(EnergyMap::read_section(bytes, rate)?),
            4 => self.loudness = Some(LoudnessSummary::read_section(bytes)?),
            5 => self.bounds = Some(ActiveBounds::read_section(bytes)?),
            WeightedLoudness::TLV => {
                self.weighted = Some(WeightedLoudness::read_section(bytes, rate)?);
            }
            LocalPeakRms::TLV => {
                self.local = Some(LocalPeakRms::read_section(bytes, rate)?);
            }
            7 => self.beat = Some(read_beat(bytes)?),
            _ => return Err(BlobError::Corrupt),
        }
        Ok(())
    }

    /// Append the sections `fields` selects. `include_raw_beats` also gates the
    /// raw beat marks and their evidence, which a grid alone does not need.
    pub(super) fn write_selected(
        out: &mut Vec<u8>,
        analysis: &TrackAnalysis,
        fields: JsonFields,
        include_raw_beats: bool,
    ) -> Result<(), BlobError> {
        analysis.validate_archive()?;
        write_core_sections(out, analysis, fields)?;
        write_media_sections(out, analysis, fields)?;
        write_beat_sections(out, analysis, fields, include_raw_beats)?;
        write_loudness_sections(out, analysis, fields)
    }
}

fn write_core_sections(
    out: &mut Vec<u8>,
    analysis: &TrackAnalysis,
    fields: JsonFields,
) -> Result<(), BlobError> {
    let tags = analysis.fingerprint();
    if fields.contains(JsonFields::GRID) {
        write_tagged(out, 1, tags.beat(), analysis.grid(), |grid, out| {
            let mut writer = Writer::new(out);
            writer.write_bool(analysis.grid_confidence().is_some());
            if let Some(confidence) = analysis.grid_confidence() {
                writer.write_f32(confidence);
            }
            serde_json::to_writer(out, grid).map_err(|_| BlobError::Corrupt)
        })?;
    }
    if fields.contains(JsonFields::KEY) {
        write_tagged(out, 2, tags.key(), analysis.key(), |key, out| {
            let mut writer = Writer::new(out);
            writer.write_u8(key.key().tonic.semitone());
            writer.write_bool(key.key().mode == Mode::Minor);
            writer.write_f32(key.strength());
            Ok(())
        })?;
    }
    if fields.contains(JsonFields::ENERGY) {
        write_tagged(out, 3, tags.energy(), analysis.energy(), |energy, out| {
            energy.write_section(out)
        })?;
    }
    Ok(())
}

fn write_media_sections(
    out: &mut Vec<u8>,
    analysis: &TrackAnalysis,
    fields: JsonFields,
) -> Result<(), BlobError> {
    let tags = analysis.fingerprint();
    if fields.contains(JsonFields::LOUDNESS) {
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
    }
    if fields.contains(JsonFields::BOUNDS) {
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
    }
    if fields.contains(JsonFields::WAVEFORM) {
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
    }
    Ok(())
}

fn write_beat_sections(
    out: &mut Vec<u8>,
    analysis: &TrackAnalysis,
    fields: JsonFields,
    include_raw_beats: bool,
) -> Result<(), BlobError> {
    let tags = analysis.fingerprint();
    if !fields.contains(JsonFields::GRID) || !include_raw_beats {
        return Ok(());
    }
    let Some(beat) = analysis.beat() else {
        return Ok(());
    };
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
    let has_evidence = beat.evidence().is_some_and(|e| !e.is_empty());
    if has_evidence || beat.observations().is_some() {
        write_tagged(
            out,
            consts::BEAT_EVIDENCE_TLV,
            tags.beat(),
            Some(beat),
            |beat, out| {
                write_beat_evidence(beat.evidence(), beat.observations(), out);
                Ok(())
            },
        )?;
    }
    Ok(())
}

fn write_loudness_sections(
    out: &mut Vec<u8>,
    analysis: &TrackAnalysis,
    fields: JsonFields,
) -> Result<(), BlobError> {
    if !fields.contains(JsonFields::LOUDNESS) {
        return Ok(());
    }
    let tags = analysis.fingerprint();
    write_tagged(
        out,
        WeightedLoudness::TLV,
        tags.weighted_loudness(),
        analysis.weighted_loudness(),
        WeightedLoudness::write_section,
    )?;
    write_tagged(
        out,
        LocalPeakRms::TLV,
        tags.local_peak_rms(),
        analysis.local_peak_rms(),
        LocalPeakRms::write_section,
    )
}

fn read_tagged<'a>(reader: &mut Reader<'a>) -> Result<(Option<String>, &'a [u8]), BlobError> {
    let tag = reader.read_str()?;
    let tag = (!tag.is_empty()).then_some(tag);
    let len = reader.read_u32()? as usize;
    let bytes = reader.read_slice(len)?;
    if tag.is_none() && bytes.is_empty() {
        return Err(BlobError::Corrupt);
    }
    Ok((tag, bytes))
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

fn attach_beat_evidence(
    sections: &mut Sections,
    evidence: BeatEvidence,
    observations: Option<PercussionObservations>,
) -> Result<(), BlobError> {
    let Some(beat) = sections.beat.as_mut() else {
        return Err(BlobError::Corrupt);
    };
    if !evidence.is_empty() {
        let Some(grid) = sections.grid.as_ref() else {
            return Err(BlobError::Corrupt);
        };
        validate_grid_evidence(&grid.as_raw().beats, &evidence, observations.as_ref())?;
        beat.set_evidence(Some(evidence));
    }
    if observations.is_some() {
        beat.set_observations(observations);
    }
    Ok(())
}

fn validate_grid_evidence(
    beats: &[kithara_beat::GridBeat],
    evidence: &BeatEvidence,
    observations: Option<&PercussionObservations>,
) -> Result<(), BlobError> {
    validate_extrapolated_edges(beats, evidence.extrapolated())?;
    validate_inferred_seams(beats, evidence.extrapolated(), evidence.inferred_seams())?;
    validate_anchor(beats, evidence)?;
    if evidence.period_witness().is_some()
        && !observations.is_some_and(PercussionObservations::is_available)
    {
        return Err(BlobError::Corrupt);
    }
    Ok(())
}

impl TrackAnalysis {
    pub(super) fn validate_archive(&self) -> Result<(), BlobError> {
        self.validate_metrics()?;
        self.validate_weighted()?;
        self.validate_local_peak_rms()?;
        self.validate_observed_extent()?;
        self.validate_beat_evidence()?;
        self.validate_period_witness()
    }

    fn validate_beat_evidence(&self) -> Result<(), BlobError> {
        let Some(beat) = self.beat() else {
            return Ok(());
        };
        let Some(evidence) = beat.evidence().filter(|ev| !ev.is_empty()) else {
            return Ok(());
        };
        let Some(grid) = self.grid() else {
            return Err(BlobError::Corrupt);
        };
        validate_grid_evidence(&grid.as_raw().beats, evidence, beat.observations())
    }

    fn validate_observed_extent(&self) -> Result<(), BlobError> {
        let Some(frames) = self
            .beat()
            .and_then(BeatSnapshot::observations)
            .map(PercussionObservations::observed_frames)
        else {
            return Ok(());
        };
        if self.extent().is_some_and(|end| frames > end) {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    fn validate_period_witness(&self) -> Result<(), BlobError> {
        let Some(beat) = self.beat() else {
            return Ok(());
        };
        let Some(evidence) = beat.evidence() else {
            return Ok(());
        };
        let Some(witness) = evidence.period_witness() else {
            return Ok(());
        };
        let Some(grid) = self.grid() else {
            return Err(BlobError::Corrupt);
        };
        if !beat
            .observations()
            .is_some_and(|obs| obs.is_available() && !obs.is_empty())
            || grid.as_raw().bpm != witness.bpm()
        {
            return Err(BlobError::Corrupt);
        }
        let projected = crate::artifact::project_bounded(self).ok_or(BlobError::Corrupt)?;
        if &projected.evidence != evidence || projected.grid != *grid {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

/// The anchor names a published beat the pass measured. The support lattice
/// is read from that beat, so an anchor that names no measured beat is corrupt.
fn validate_anchor(
    beats: &[kithara_beat::GridBeat],
    evidence: &BeatEvidence,
) -> Result<(), BlobError> {
    let Some(anchor) = evidence.anchor() else {
        return Ok(());
    };
    beats
        .iter()
        .any(|beat| beat.ordinal == anchor && !evidence.is_extrapolated(anchor))
        .then_some(())
        .ok_or(BlobError::Corrupt)
}

fn validate_inferred_seams(
    beats: &[kithara_beat::GridBeat],
    extrapolated: &[Range<i64>],
    seams: &[InferredSeam],
) -> Result<(), BlobError> {
    if seams.len() > consts::EXTRAPOLATION_MAX_INFERRED_SEAMS {
        return Err(BlobError::Corrupt);
    }
    let mut prev_seam: Option<i64> = None;
    for &seam in seams {
        let ordinal = seam.ordinal();
        if prev_seam.is_some_and(|prev| prev.checked_add(1).is_none_or(|next| next >= ordinal))
            || !valid_inferred_seam(beats, extrapolated, ordinal)
        {
            return Err(BlobError::Corrupt);
        }
        prev_seam = Some(ordinal);
    }
    Ok(())
}

fn valid_inferred_seam(
    beats: &[kithara_beat::GridBeat],
    extrapolated: &[Range<i64>],
    seam: i64,
) -> bool {
    let Ok(idx) = beats.binary_search_by_key(&seam, |beat| beat.ordinal) else {
        return false;
    };
    let (Some(prev), Some(next)) = (
        idx.checked_sub(1).and_then(|left| beats.get(left)),
        beats.get(idx + 1),
    ) else {
        return false;
    };
    prev.ordinal.checked_add(1) == Some(seam)
        && seam.checked_add(1) == Some(next.ordinal)
        && [prev.ordinal, seam, next.ordinal]
            .into_iter()
            .all(|ord| !extrapolated.iter().any(|range| range.contains(&ord)))
}

fn validate_extrapolated_edges(
    beats: &[kithara_beat::GridBeat],
    ranges: &[Range<i64>],
) -> Result<(), BlobError> {
    match ranges {
        [] => Ok(()),
        [only] => (contiguous_prefix_len(beats, only).is_some()
            || contiguous_suffix_len(beats, only).is_some())
        .then_some(())
        .ok_or(BlobError::Corrupt),
        [first, second] => match (
            contiguous_prefix_len(beats, first),
            contiguous_suffix_len(beats, second),
        ) {
            (Some(prefix), Some(suffix)) if prefix + suffix < beats.len() => Ok(()),
            _ => Err(BlobError::Corrupt),
        },
        _ => Err(BlobError::Corrupt),
    }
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

pub(super) fn write_beat_evidence(
    evidence: Option<&BeatEvidence>,
    observations: Option<&PercussionObservations>,
    out: &mut Vec<u8>,
) {
    let mut writer = Writer::new(out);
    let extrapolated = evidence.map_or(&[][..], BeatEvidence::extrapolated);
    let inferred_seams = evidence.map_or(&[][..], BeatEvidence::inferred_seams);
    let witness = evidence.and_then(BeatEvidence::period_witness);
    let anchor = evidence.and_then(BeatEvidence::anchor);
    let flags = (u8::from(!extrapolated.is_empty()) * consts::BEAT_EVIDENCE_FLAG_EXTRAPOLATED)
        | (u8::from(observations.is_some()) * consts::BEAT_EVIDENCE_FLAG_OBSERVATIONS)
        | (u8::from(witness.is_some()) * consts::BEAT_EVIDENCE_FLAG_PERIOD_WITNESS)
        | (u8::from(anchor.is_some()) * consts::BEAT_EVIDENCE_FLAG_ANCHOR)
        | (u8::from(!inferred_seams.is_empty()) * consts::BEAT_EVIDENCE_FLAG_INFERRED_SEAMS);
    writer.write_u8(consts::BEAT_EVIDENCE_VERSION_V3);
    writer.write_u8(flags);
    if !extrapolated.is_empty() {
        writer.write_varint(extrapolated.len() as u64);
        for range in extrapolated {
            writer.write_varint(encode_zigzag_i64(range.start));
            writer.write_varint(range.start.abs_diff(range.end));
        }
    }
    if let Some(obs) = observations {
        write_observations(&mut writer, obs);
    }
    if let Some(w) = witness {
        writer.write_f64(w.period_seconds());
        writer.write_f32(w.coherence());
        writer.write_f32(w.spread_seconds());
        writer.write_u8(w.harmonic());
    }
    if let Some(anchor) = anchor {
        writer.write_varint(encode_zigzag_i64(anchor));
    }
    if !inferred_seams.is_empty() {
        write_inferred_seams(&mut writer, inferred_seams);
    }
}

fn write_inferred_seams(writer: &mut Writer<'_>, seams: &[InferredSeam]) {
    let Ok(count) = u64::try_from(seams.len()) else {
        return;
    };
    writer.write_varint(count);
    for &seam in seams {
        writer.write_varint(encode_zigzag_i64(seam.ordinal()));
    }
}

fn write_observations(writer: &mut Writer<'_>, obs: &PercussionObservations) {
    const VOICE_BITS: [u8; PercussionEvent::VOICES] = [
        consts::PERCUSSION_VOICE_KICK,
        consts::PERCUSSION_VOICE_SNARE,
        consts::PERCUSSION_VOICE_ACCENT,
    ];
    writer.write_bool(obs.is_available());
    writer.write_varint(obs.observed_frames());
    writer.write_varint(obs.events().len() as u64);
    let mut prev_frame = 0_u64;
    for ev in obs.events() {
        writer.write_varint(ev.frame().wrapping_sub(prev_frame));
        prev_frame = ev.frame();
        let voices = ev.raw_voices();
        let mask = voices
            .iter()
            .zip(VOICE_BITS)
            .fold(0_u8, |acc, (&v, bit)| acc | if v > 0 { bit } else { 0 });
        writer.write_u8(mask);
        for v in voices {
            if v > 0 {
                writer.write_u16(v);
            }
        }
    }
}

fn read_beat_evidence(
    bytes: &[u8],
) -> Result<(BeatEvidence, Option<PercussionObservations>), BlobError> {
    let mut reader = Reader::new(bytes);
    if reader.read_u8()? != consts::BEAT_EVIDENCE_VERSION_V3 {
        return Err(BlobError::Corrupt);
    }
    let flags = reader.read_u8()?;
    if flags == 0 || (flags & !consts::BEAT_EVIDENCE_ALLOWED_FLAGS) != 0 {
        return Err(BlobError::Corrupt);
    }
    let extrapolated = (flags & consts::BEAT_EVIDENCE_FLAG_EXTRAPOLATED != 0)
        .then(|| read_extrapolated_ranges(&mut reader))
        .transpose()?
        .unwrap_or_default();
    let observations = (flags & consts::BEAT_EVIDENCE_FLAG_OBSERVATIONS != 0)
        .then(|| read_observations(&mut reader))
        .transpose()?;
    let witness = (flags & consts::BEAT_EVIDENCE_FLAG_PERIOD_WITNESS != 0)
        .then(|| read_period_witness(&mut reader))
        .transpose()?;
    let anchor = (flags & consts::BEAT_EVIDENCE_FLAG_ANCHOR != 0)
        .then(|| reader.read_varint())
        .transpose()?
        .map(decode_zigzag_i64);
    let inferred_seams = (flags & consts::BEAT_EVIDENCE_FLAG_INFERRED_SEAMS != 0)
        .then(|| read_inferred_seams(&mut reader))
        .transpose()?
        .unwrap_or_default();
    reader.finish()?;
    Ok((
        BeatEvidence::new(extrapolated, witness, anchor).with_inferred_seams(inferred_seams),
        observations,
    ))
}

fn read_inferred_seams(reader: &mut Reader<'_>) -> Result<Vec<InferredSeam>, BlobError> {
    let count = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count == 0 || count > consts::EXTRAPOLATION_MAX_INFERRED_SEAMS || count > reader.remaining()
    {
        return Err(BlobError::Corrupt);
    }
    let mut seams: Vec<InferredSeam> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        let ordinal = decode_zigzag_i64(reader.read_varint()?);
        if seams.last().is_some_and(|prev| {
            prev.ordinal()
                .checked_add(1)
                .is_none_or(|next| next >= ordinal)
        }) {
            return Err(BlobError::Corrupt);
        }
        seams.push(InferredSeam::new(ordinal));
    }
    Ok(seams)
}

fn read_period_witness(reader: &mut Reader<'_>) -> Result<PeriodWitness, BlobError> {
    let period = reader.read_f64()?;
    let coherence = reader.read_f32()?;
    let spread = reader.read_f32()?;
    let harmonic = reader.read_u8()?;
    PeriodWitness::try_new(period, coherence, spread, harmonic).ok_or(BlobError::Corrupt)
}

fn read_extrapolated_ranges(reader: &mut Reader<'_>) -> Result<Vec<Range<i64>>, BlobError> {
    const MIN_EXTRAPOLATED_RANGE_BYTES: usize = 2;
    let count = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count == 0
        || count > consts::EXTRAPOLATION_MAX_RANGES
        || count > reader.remaining() / MIN_EXTRAPOLATED_RANGE_BYTES
    {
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
    Ok(extrapolated)
}

fn read_observations(reader: &mut Reader<'_>) -> Result<PercussionObservations, BlobError> {
    const MIN_OBSERVATION_EVENT_BYTES: usize = 4;
    let available = reader.read_bool()?;
    let observed_frames = reader.read_varint()?;
    let count = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count > consts::PERCUSSION_MAX_EVENTS
        || count > reader.remaining() / MIN_OBSERVATION_EVENT_BYTES
        || (!available && count > 0)
    {
        return Err(BlobError::Corrupt);
    }
    let mut events: Vec<PercussionEvent> = Vec::with_capacity(Reader::capacity_for(count));
    let mut prev = 0_u64;
    for index in 0..count {
        let ev = read_observation_event(reader, prev, index, observed_frames)?;
        prev = ev.frame();
        events.push(ev);
    }
    Ok(PercussionObservations::new(
        events,
        observed_frames,
        available,
    ))
}

fn read_observation_event(
    reader: &mut Reader<'_>,
    prev: u64,
    index: usize,
    observed_frames: u64,
) -> Result<PercussionEvent, BlobError> {
    let delta = reader.read_varint()?;
    let frame = prev.checked_add(delta).ok_or(BlobError::Corrupt)?;
    if (index > 0 && delta == 0) || frame >= observed_frames {
        return Err(BlobError::Corrupt);
    }
    let mask = reader.read_u8()?;
    if mask == 0 || (mask & !consts::PERCUSSION_VOICE_MASK) != 0 {
        return Err(BlobError::Corrupt);
    }
    let kick = read_voice_amp(reader, mask & consts::PERCUSSION_VOICE_KICK != 0)?;
    let snare = read_voice_amp(reader, mask & consts::PERCUSSION_VOICE_SNARE != 0)?;
    let accent = read_voice_amp(reader, mask & consts::PERCUSSION_VOICE_ACCENT != 0)?;
    Ok(PercussionEvent::from_raw(frame, [kick, snare, accent]))
}

fn read_voice_amp(reader: &mut Reader<'_>, present: bool) -> Result<u16, BlobError> {
    if !present {
        return Ok(0);
    }
    let raw = reader.read_u16()?;
    (raw != 0).then_some(raw).ok_or(BlobError::Corrupt)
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
