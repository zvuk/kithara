use std::{borrow::Cow, num::NonZeroU16};

use num_traits::ToPrimitive;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error, ser::SerializeStruct};

use super::{GridBeat, RawBeatGrid};
use crate::consts;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum WireBeats<'grid> {
    Points(Cow<'grid, [GridBeat]>),
    Regular(Regular),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Regular {
    phase: f64,
    period: f64,
    ordinals: Ordinals,
    confidence: Vec<Option<f32>>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Ordinals {
    Counted { first: i64, count: NonZeroU16 },
    Listed(Vec<i64>),
}

impl Serialize for RawBeatGrid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let fields = 7 + usize::from(self.duration.is_some()) + usize::from(self.meter.is_some());
        let mut document = serializer.serialize_struct("RawBeatGrid", fields)?;
        document.serialize_field("state", &self.state)?;
        if let Some(duration) = self.duration {
            document.serialize_field("duration", &duration)?;
        }
        if let Some(meter) = self.meter {
            document.serialize_field("meter", &meter)?;
        }
        document.serialize_field("model_id", &self.model_id)?;
        let beats = match Regular::encode(self) {
            Some(regular) => WireBeats::Regular(regular),
            None => WireBeats::Points(Cow::Borrowed(&self.beats)),
        };
        document.serialize_field("beats", &beats)?;
        document.serialize_field("downbeats", &self.downbeats)?;
        document.serialize_field("bpm", &self.bpm)?;
        document.serialize_field("schema_version", &self.schema_version)?;
        document.serialize_field("revision", &self.revision)?;
        document.end()
    }
}

pub(super) fn deserialize_beats<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<GridBeat>, D::Error> {
    match WireBeats::deserialize(deserializer)? {
        WireBeats::Points(points) => Ok(points.into_owned()),
        WireBeats::Regular(regular) => regular.decode(),
    }
}

impl Regular {
    fn encode(raw: &RawBeatGrid) -> Option<Self> {
        if raw.beats.len() < consts::MIN_REGULAR_BEATS || !raw.bpm.is_finite() || raw.bpm <= 0.0 {
            return None;
        }
        let count = NonZeroU16::new(u16::try_from(raw.beats.len()).ok()?)?;
        let first = raw.beats.first()?.ordinal;
        let period = 60.0 / raw.bpm;
        if !period.is_finite() || period <= 0.0 {
            return None;
        }
        let phase = phase(&raw.beats, first, period)?;
        let dense = raw
            .beats
            .windows(2)
            .all(|pair| pair[0].ordinal.checked_add(1) == Some(pair[1].ordinal));
        let ordinals = if dense {
            Ordinals::Counted { first, count }
        } else {
            Ordinals::Listed(raw.beats.iter().map(|beat| beat.ordinal).collect())
        };
        Some(Self {
            phase,
            period,
            ordinals,
            confidence: raw.beats.iter().map(|beat| beat.confidence).collect(),
        })
    }

    fn decode<E: Error>(self) -> Result<Vec<GridBeat>, E> {
        if !self.phase.is_finite() || !self.period.is_finite() || self.period <= 0.0 {
            return Err(E::custom(
                "regular timing requires a finite phase and positive period",
            ));
        }
        let len = self.ordinals.len();
        if len == 0 || self.confidence.len() != len {
            return Err(E::custom(
                "regular confidence length must equal the beat count",
            ));
        }
        let mut previous = None;
        for index in 0..len {
            let beat = self
                .beat(index)
                .ok_or_else(|| E::custom("regular timing arithmetic is not representable"))?;
            if previous.is_some_and(|ordinal| ordinal >= beat.ordinal) {
                return Err(E::custom("regular ordinals must increase"));
            }
            previous = Some(beat.ordinal);
        }
        let mut beats = Vec::with_capacity(len);
        for index in 0..len {
            beats.push(
                self.beat(index)
                    .ok_or_else(|| E::custom("regular timing arithmetic is not representable"))?,
            );
        }
        Ok(beats)
    }

    fn beat(&self, index: usize) -> Option<GridBeat> {
        let ordinal = self.ordinals.at(index)?;
        let first = self.ordinals.at(0)?;
        let at = rounded(self.phase, self.period, offset(ordinal, first)?);
        at.is_finite().then_some(GridBeat {
            at,
            ordinal,
            confidence: *self.confidence.get(index)?,
        })
    }
}

impl Ordinals {
    fn len(&self) -> usize {
        match self {
            Self::Counted { count, .. } => usize::from(count.get()),
            Self::Listed(ordinals) => ordinals.len(),
        }
    }

    fn at(&self, index: usize) -> Option<i64> {
        match self {
            Self::Counted { first, count } => {
                if index >= usize::from(count.get()) {
                    return None;
                }
                first.checked_add(index.to_i64()?)
            }
            Self::Listed(ordinals) => ordinals.get(index).copied(),
        }
    }
}

fn offset(ordinal: i64, first: i64) -> Option<f64> {
    let value = ordinal.checked_sub(first)?;
    let scalar = value.to_f64()?;
    (scalar.to_i64() == Some(value)).then_some(scalar)
}

fn rounded(phase: f64, period: f64, offset: f64) -> f64 {
    ((phase + offset * period) * consts::NANOS_PER_SECOND).round() / consts::NANOS_PER_SECOND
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
