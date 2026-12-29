use std::num::NonZeroU32;

use kithara_signal::FrameCoverage;

use super::{
    AnalysisJsonError::{self, Invalid},
    JsonFields,
    document::timestamp,
    planes::layout_tag,
    schema::{
        AnalysisDocument, JsonBounds, JsonEnergy, JsonKey, JsonLoudness, JsonTags, JsonWaveform,
    },
};
use crate::{EnergyMap, RangeSet, TrackAnalysis, consts};

fn missing(ranges: &RangeSet<u64>, end: u64) -> Vec<[u64; 2]> {
    ranges
        .gaps(&(0..end))
        .map(|gap| [gap.start, gap.end])
        .collect()
}

impl JsonTags {
    fn select<Rate: Copy>(
        snapshot: &TrackAnalysis<Rate>,
        fields: JsonFields,
        energy: Option<&EnergyMap>,
        framed: bool,
    ) -> Result<Option<Self>, AnalysisJsonError> {
        let fingerprint = snapshot.fingerprint();
        let metadata = snapshot.document.as_deref();
        let horizon = snapshot.source_frames();
        let provenance = fields.contains(JsonFields::PROVENANCE);
        let tag = |field, value: Option<&str>| {
            value
                .filter(|_| provenance && fields.contains(field))
                .map(str::to_owned)
        };
        let energy_missing = if let Some(map) = energy
            && map.coverage() != snapshot.coverage()
        {
            if map
                .coverage()
                .iter()
                .any(|span| !snapshot.coverage().covers(span))
            {
                return Err(Invalid("energy coverage"));
            }
            Some(missing(map.coverage(), horizon))
        } else {
            None
        };
        let tags = Self {
            beat: tag(JsonFields::GRID, fingerprint.beat()),
            key: tag(JsonFields::KEY, fingerprint.key()),
            energy: tag(JsonFields::ENERGY, fingerprint.energy()),
            loudness: tag(JsonFields::LOUDNESS, fingerprint.loudness()),
            bounds: tag(JsonFields::BOUNDS, fingerprint.bounds()),
            waveform: tag(JsonFields::WAVEFORM, fingerprint.waveform()),
            revision: (provenance && metadata.is_none_or(|m| m.has_revision))
                .then_some(snapshot.revision()),
            settled: (provenance && metadata.is_none_or(|m| m.has_settled))
                .then_some(snapshot.is_settled()),
            frontier: (framed && metadata.map_or(snapshot.extent().is_none(), |m| m.has_frontier))
                .then_some(horizon),
            layout: energy.and_then(EnergyMap::channel_layout).map(layout_tag),
            energy_missing,
        };
        Ok(
            ((provenance && metadata.is_some_and(|m| m.has_tags)) || tags != Self::default())
                .then_some(tags),
        )
    }
}

impl AnalysisDocument<'_> {
    pub(super) fn encode<Rate: Copy + Into<Option<NonZeroU32>>>(
        snapshot: &TrackAnalysis<Rate>,
        fields: JsonFields,
    ) -> Result<Self, AnalysisJsonError> {
        let metadata = snapshot.document.as_deref();
        let provenance = fields.contains(JsonFields::PROVENANCE);
        let energy = snapshot
            .energy()
            .filter(|_| fields.contains(JsonFields::ENERGY));
        let waveform = snapshot
            .waveform()
            .filter(|_| fields.contains(JsonFields::WAVEFORM));
        let framed = provenance || energy.is_some() || waveform.is_some();
        let sr = snapshot.source_sample_rate().into().filter(|_| framed);
        let horizon = snapshot.source_frames();
        if (framed && snapshot.coverage().frontier() > horizon)
            || energy.is_some_and(|map| Some(map.sample_rate()) != sr)
        {
            return Err(Invalid("source axis"));
        }
        let missing = if framed {
            let gaps = missing(snapshot.coverage(), horizon);
            (metadata.is_some_and(|m| m.has_missing) || !gaps.is_empty()).then_some(gaps)
        } else {
            None
        };
        let complete = match metadata {
            Some(m) => m.complete,
            None => snapshot.extent().map(|_| snapshot.is_complete()),
        };
        let bounds = if fields.contains(JsonFields::BOUNDS) {
            JsonBounds::encode(snapshot)?
        } else {
            None
        };
        let origin = match metadata {
            Some(m) => m.origin,
            None => snapshot.media_origin().map(|time| time.as_secs_f64()),
        };
        if provenance && origin.map(timestamp).transpose()? != snapshot.media_origin() {
            return Err(Invalid("origin"));
        }
        let mut document = Self {
            v: consts::JSON_VERSION,
            id: (provenance && metadata.is_none_or(|m| m.has_id))
                .then(|| snapshot.token().as_str().to_owned()),
            sr,
            origin: origin.filter(|_| provenance),
            dur: snapshot.duration_seconds().filter(|_| provenance),
            extent: snapshot.extent().filter(|_| framed),
            complete: complete.filter(|_| framed),
            missing,
            grid: snapshot
                .grid()
                .filter(|_| fields.contains(JsonFields::GRID))
                .map(|grid| grid.as_raw().clone()),
            beat_confidence: snapshot
                .grid_confidence()
                .filter(|_| fields.contains(JsonFields::BEAT_CONFIDENCE)),
            key: snapshot
                .musical_key()
                .filter(|_| fields.contains(JsonFields::KEY))
                .map(|key| JsonKey {
                    camelot: key.camelot().to_owned(),
                    strength: snapshot.key().map(|estimate| estimate.strength()),
                }),
            energy: energy.map(JsonEnergy::encode).transpose()?,
            loudness: snapshot
                .loudness()
                .filter(|_| fields.contains(JsonFields::LOUDNESS))
                .map(|summary| JsonLoudness {
                    lufs: summary.integrated_lufs(),
                    true_peak_dbtp: summary.true_peak_dbtp(),
                    lra: summary.lra_lu(),
                }),
            bounds,
            waveform: waveform.map(JsonWaveform::encode).transpose()?,
            tags: JsonTags::select(snapshot, fields, energy, framed)?,
        };
        if framed && document.horizon()? != horizon {
            document.tags.get_or_insert_default().frontier = Some(horizon);
        }
        document.validate()?;
        Ok(document)
    }
}

impl JsonBounds {
    fn encode<Rate: Copy + Into<Option<NonZeroU32>>>(
        snapshot: &TrackAnalysis<Rate>,
    ) -> Result<Option<Self>, AnalysisJsonError> {
        let bounds =
            snapshot
                .sound_bounds_seconds()
                .map(|(first_sound, last_sound, threshold_dbfs)| Self {
                    first_sound,
                    last_sound,
                    threshold_dbfs,
                });
        if let Some(frames) = snapshot.active_bounds() {
            let encoded = bounds.ok_or(Invalid("bounds"))?;
            let rate = snapshot.source_sample_rate().into().ok_or(Invalid("sr"))?;
            if encoded.frames(rate)? != frames
                || (snapshot.document.is_none()
                    && (!snapshot.coverage().contains(&frames.first_sound_frame())
                        || !snapshot.coverage().contains(&frames.last_sound_frame())))
            {
                return Err(Invalid("bounds"));
            }
        }
        Ok(bounds)
    }
}
