use std::borrow::Cow;

use kithara_sync::Meter;
use num_traits::ToPrimitive;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use super::{BeatGridState, GridBeat, GridDownbeat, RawBeatGrid};
use crate::consts;

mod ordinals;
use ordinals::Ordinals;

#[derive(Deserialize, Serialize)]
#[serde(rename = "RawBeatGrid")]
struct Document<'grid> {
    state: BeatGridState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    meter: Option<Meter>,
    model_id: Cow<'grid, str>,
    #[serde(default)]
    beats: WireBeats<'grid>,
    #[serde(default)]
    downbeats: Cow<'grid, [GridDownbeat]>,
    bpm: f64,
    schema_version: u32,
    revision: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum WireBeats<'grid> {
    Points(Cow<'grid, [GridBeat]>),
    Regular(Regular),
}

impl Default for WireBeats<'_> {
    fn default() -> Self {
        Self::Points(Cow::Borrowed(&[]))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Regular {
    phase: f64,
    ordinals: Ordinals,
    confidence: Vec<Option<f32>>,
}

impl Serialize for RawBeatGrid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Document {
            state: self.state,
            duration: self.duration,
            meter: self.meter,
            model_id: Cow::Borrowed(&self.model_id),
            beats: Regular::encode(self).map_or_else(
                || WireBeats::Points(Cow::Borrowed(&self.beats)),
                WireBeats::Regular,
            ),
            downbeats: Cow::Borrowed(&self.downbeats),
            bpm: self.bpm,
            schema_version: self.schema_version,
            revision: self.revision,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RawBeatGrid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let document = Document::deserialize(deserializer)?;
        let beats = match document.beats {
            WireBeats::Points(points) => points.into_owned(),
            WireBeats::Regular(regular) => regular.decode(document.bpm)?,
        };
        Ok(Self {
            state: document.state,
            duration: document.duration,
            meter: document.meter,
            model_id: document.model_id.into_owned(),
            beats,
            downbeats: document.downbeats.into_owned(),
            bpm: document.bpm,
            schema_version: document.schema_version,
            revision: document.revision,
        })
    }
}

impl Regular {
    fn encode(raw: &RawBeatGrid) -> Option<Self> {
        if raw.beats.len() < consts::MIN_REGULAR_BEATS {
            return None;
        }
        let period = period(raw.bpm)?;
        let first = raw.beats.first()?.ordinal;
        let phase = phase(&raw.beats, first, period)?;
        let ordinals = Ordinals::encode(&raw.beats, first);
        Some(Self {
            phase,
            ordinals,
            confidence: raw.beats.iter().map(|beat| beat.confidence).collect(),
        })
    }

    fn decode<E: Error>(self, bpm: f64) -> Result<Vec<GridBeat>, E> {
        let period = period(bpm)
            .ok_or_else(|| E::custom("regular timing requires a finite positive document bpm"))?;
        if !self.phase.is_finite() {
            return Err(E::custom("regular timing requires a finite phase"));
        }
        let len = self.ordinals.len();
        if len == 0 || self.confidence.len() != len {
            return Err(E::custom(
                "regular confidence length must equal the beat count",
            ));
        }
        let first = self.ordinals.validate::<E>()?;
        let last = self
            .ordinals
            .at(len - 1)
            .and_then(|ordinal| offset(ordinal, first))
            .ok_or_else(|| E::custom("regular ordinal arithmetic is not representable"))?;
        if !rounded(self.phase, period, 0.0).is_finite()
            || !rounded(self.phase, period, last).is_finite()
        {
            return Err(E::custom("regular timing arithmetic is not representable"));
        }
        let mut beats: Vec<GridBeat> = Vec::with_capacity(len);
        for (index, confidence) in self.confidence.into_iter().enumerate() {
            let ordinal = self
                .ordinals
                .at(index)
                .ok_or_else(|| E::custom("regular ordinal arithmetic is not representable"))?;
            let distance = offset(ordinal, first)
                .ok_or_else(|| E::custom("regular ordinal arithmetic is not representable"))?;
            beats.push(GridBeat {
                at: rounded(self.phase, period, distance),
                ordinal,
                confidence,
            });
        }
        Ok(beats)
    }
}

fn period(bpm: f64) -> Option<f64> {
    if !bpm.is_finite() || bpm <= 0.0 {
        return None;
    }
    let period = 60.0 / bpm;
    (period.is_finite() && period > 0.0).then_some(period)
}

fn offset(ordinal: i64, first: i64) -> Option<f64> {
    let value = ordinal.checked_sub(first)?;
    let scalar = value.to_f64()?;
    (scalar.to_i64() == Some(value)).then_some(scalar)
}

fn rounded(phase: f64, period: f64, offset: f64) -> f64 {
    let nanos = ((phase + offset * period) * consts::NANOS_PER_SECOND).round();
    if nanos == 0.0 {
        0.0
    } else {
        nanos / consts::NANOS_PER_SECOND
    }
}

fn phase(beats: &[GridBeat], first: i64, period: f64) -> Option<f64> {
    let mut lower = f64::NEG_INFINITY;
    let mut upper = f64::INFINITY;
    let mut previous = None;
    for beat in beats {
        if !beat.at.is_finite() || previous.is_some_and(|ordinal| ordinal >= beat.ordinal) {
            return None;
        }
        let distance = offset(beat.ordinal, first)? * period * consts::NANOS_PER_SECOND;
        let nanos = beat.at * consts::NANOS_PER_SECOND;
        lower = lower.max(nanos - 0.5 - distance);
        upper = upper.min(nanos + 0.5 - distance);
        previous = Some(beat.ordinal);
    }
    if lower >= upper || !lower.is_finite() || !upper.is_finite() {
        return None;
    }
    let phase = (lower + (upper - lower) * 0.5) / consts::NANOS_PER_SECOND;
    for beat in beats {
        if rounded(phase, period, offset(beat.ordinal, first)?).to_bits() != beat.at.to_bits() {
            return None;
        }
    }
    Some(phase)
}
