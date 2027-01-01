use std::num::NonZeroU32;

use kithara_signal::FrameCoverage;

use super::{
    AnalysisJsonError::{self, Invalid, TooLarge},
    Metadata,
    document::timestamp,
    schema::{AnalysisDocument, JsonKey, JsonTags},
};
use crate::{
    ActiveBounds, AnalysisFingerprint, BeatGridModel, EnergyMap, KeyEstimate, LoudnessSummary,
    MusicalKey, RangeSet, TrackAnalysis, consts,
};

fn coverage(horizon: u64, gaps: &[[u64; 2]]) -> Result<RangeSet<u64>, AnalysisJsonError> {
    let mut ranges = RangeSet::new();
    let mut cursor = 0;
    for &[start, end] in gaps {
        if start < cursor || end <= start || end > horizon {
            return Err(Invalid("missing"));
        }
        if cursor < start {
            ranges.insert(cursor..start);
        }
        cursor = end;
    }
    if cursor < horizon {
        ranges.insert(cursor..horizon);
    }
    Ok(ranges)
}

impl JsonTags {
    fn fingerprint(self) -> AnalysisFingerprint {
        AnalysisFingerprint::builder()
            .maybe_beat(self.beat)
            .maybe_key(self.key)
            .maybe_energy(self.energy)
            .maybe_loudness(self.loudness)
            .maybe_bounds(self.bounds)
            .maybe_waveform(self.waveform)
            .build()
    }
}

impl JsonKey {
    fn parse(self) -> Result<(Option<KeyEstimate>, Option<MusicalKey>), AnalysisJsonError> {
        let key = MusicalKey::from_camelot(&self.camelot).map_err(|_| Invalid("camelot"))?;
        match self.strength {
            None => Ok((None, Some(key))),
            Some(score) => Ok((
                Some(KeyEstimate::new(key, score).ok_or(Invalid("strength"))?),
                None,
            )),
        }
    }
}

fn span(count: usize, step: u64) -> Result<u64, AnalysisJsonError> {
    u64::try_from(count)
        .ok()
        .and_then(|n| n.checked_mul(step))
        .ok_or(TooLarge)
}

impl AnalysisDocument<'_> {
    pub(super) fn horizon(&self) -> Result<u64, AnalysisJsonError> {
        let frontier = self.tags.as_ref().and_then(|tags| tags.frontier);
        if self.extent.is_some() && frontier.is_some() {
            return Err(Invalid("frontier"));
        }
        let energy = self
            .energy
            .as_ref()
            .map(|map| span(map.count, u64::from(map.step_frames.get())))
            .transpose()?;
        let waveform = self
            .waveform
            .as_ref()
            .map(|wave| span(wave.count, wave.span_frames.get()))
            .transpose()?;
        let last_gap = self
            .missing
            .as_ref()
            .and_then(|ranges| ranges.last())
            .map(|pair| pair[1]);
        Ok(self
            .extent
            .or(frontier)
            .or(energy)
            .or(waveform)
            .or(last_gap)
            .unwrap_or(0))
    }

    pub(super) fn validate(&self) -> Result<(), AnalysisJsonError> {
        if self.v != consts::JSON_VERSION {
            return Err(AnalysisJsonError::Version {
                expected: consts::JSON_VERSION,
                found: self.v,
            });
        }
        self.validate_axis()?;
        if self
            .beat_confidence
            .is_some_and(|value| value.is_sign_negative() || !(0.0..=1.0).contains(&value))
        {
            return Err(Invalid("beat_confidence"));
        }
        if self
            .dur
            .is_some_and(|value| !value.is_finite() || value < 0.0)
        {
            return Err(Invalid("dur"));
        }
        if let Some(bounds) = self.bounds {
            timestamp(bounds.first_sound)?;
            timestamp(bounds.last_sound)?;
            if bounds.first_sound > bounds.last_sound || !bounds.threshold_dbfs.is_finite() {
                return Err(Invalid("bounds"));
            }
        }
        if self.complete == Some(true) && self.missing.as_ref().is_some_and(|gaps| !gaps.is_empty())
        {
            return Err(Invalid("complete"));
        }
        Ok(())
    }

    fn validate_axis(&self) -> Result<(), AnalysisJsonError> {
        if self.sr.is_none()
            && (self.extent.is_some()
                || self.missing.is_some()
                || self.energy.is_some()
                || self.waveform.is_some()
                || self
                    .tags
                    .as_ref()
                    .is_some_and(|tags| tags.frontier.is_some()))
        {
            return Err(Invalid("sr"));
        }
        if self.energy.is_none()
            && self
                .tags
                .as_ref()
                .is_some_and(|tags| tags.layout.is_some() || tags.energy_missing.is_some())
        {
            return Err(Invalid("energy provenance"));
        }
        Ok(())
    }

    fn energy_map(
        &self,
        horizon: u64,
        covered: &RangeSet<u64>,
    ) -> Result<Option<EnergyMap>, AnalysisJsonError> {
        let Some(map) = &self.energy else {
            return Ok(None);
        };
        let tags = self.tags.as_ref();
        let measured = match tags.and_then(|t| t.energy_missing.as_deref()) {
            None => covered.clone(),
            Some(gaps) => {
                let ranges = coverage(horizon, gaps)?;
                if ranges.iter().any(|span| !covered.covers(span)) {
                    return Err(Invalid("energy coverage"));
                }
                ranges
            }
        };
        map.decode(
            self.sr.ok_or(Invalid("sr"))?,
            tags.and_then(|t| t.layout),
            measured,
        )
        .map(Some)
    }

    fn frame_bounds(
        &self,
        covered: &RangeSet<u64>,
    ) -> Result<Option<ActiveBounds>, AnalysisJsonError> {
        let bounds = self
            .bounds
            .zip(self.sr)
            .map(|(value, rate)| value.frames(rate))
            .transpose()?;
        if let Some(bounds) = bounds
            && (self.extent.is_some() || self.missing.is_some())
            && (!covered.contains(&bounds.first_sound_frame())
                || !covered.contains(&bounds.last_sound_frame()))
        {
            return Err(Invalid("bounds coverage"));
        }
        Ok(bounds)
    }

    pub(super) fn snapshot(self) -> Result<TrackAnalysis<Option<NonZeroU32>>, AnalysisJsonError> {
        self.validate()?;
        let horizon = self.horizon()?;
        let covered = coverage(horizon, self.missing.as_deref().unwrap_or_default())?;
        let bounds = self.frame_bounds(&covered)?;
        let origin = self.origin.map(timestamp).transpose()?;
        let energy = self.energy_map(horizon, &covered)?;
        let waveform = self.waveform.map(|w| w.decode()).transpose()?;
        let grid = self.grid.map(BeatGridModel::try_from).transpose()?;
        let (key, unscored_key) = self
            .key
            .map(JsonKey::parse)
            .transpose()?
            .unwrap_or_default();
        let loudness = self
            .loudness
            .map(|value| LoudnessSummary::new(value.lufs, value.true_peak_dbtp, value.lra))
            .transpose()?;
        let has_tags = self.tags.is_some();
        let tags = self.tags.unwrap_or_default();
        let metadata = Metadata {
            origin: self.origin,
            duration: self.dur,
            complete: self.complete,
            bounds: self.bounds,
            unscored_key,
            horizon,
            has_id: self.id.is_some(),
            has_missing: self.missing.is_some(),
            has_tags,
            has_revision: tags.revision.is_some(),
            has_settled: tags.settled.is_some(),
            has_frontier: tags.frontier.is_some(),
        };
        let revision = tags
            .revision
            .or_else(|| grid.as_ref().map(|g| g.as_raw().revision));
        let mut snapshot = TrackAnalysis::builder()
            .token(self.id.unwrap_or_default().into())
            .source_sample_rate(self.sr)
            .maybe_media_origin(origin)
            .revision(revision.unwrap_or_default())
            .settled(tags.settled.unwrap_or_default())
            .fingerprint(tags.fingerprint())
            .maybe_extent(self.extent)
            .coverage(covered)
            .maybe_grid(grid)
            .maybe_grid_confidence(self.beat_confidence)
            .maybe_key(key)
            .maybe_energy(energy)
            .maybe_loudness(loudness)
            .maybe_active_bounds(bounds)
            .maybe_waveform(waveform)
            .build_snapshot();
        snapshot.document = Some(Box::new(metadata));
        Ok(snapshot)
    }
}
