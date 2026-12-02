use std::{borrow::Cow, num::NonZeroU16};

use kithara_sync::Meter;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::Error as DeError,
    ser::{Error as SerError, SerializeStruct},
};

use super::runs::{self, BeatRun};
use crate::grid::{BeatGridState, RawBeatGrid};

#[derive(Deserialize)]
#[serde(rename = "RawBeatGrid", deny_unknown_fields)]
struct Document<'grid> {
    meter: (u16, i64),
    state: BeatGridState,
    model: Cow<'grid, str>,
    beats: Vec<BeatRun>,
    bpm: f64,
    dur: f64,
    v: u32,
    rev: u64,
}

impl Serialize for RawBeatGrid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let dur = match self.duration {
            None => 0.0,
            Some(seconds) if seconds.is_finite() && seconds > 0.0 => seconds,
            Some(_) => {
                return Err(S::Error::custom(
                    "known duration must be finite and greater than zero",
                ));
            }
        };
        let meter = self.meter.map_or((0, 0), |meter| {
            (meter.beats_per_bar.get(), meter.origin_beat_ordinal)
        });
        let runs = runs::encode(&self.beats, self.bpm);
        let mut map = serializer.serialize_struct("RawBeatGrid", 8)?;
        map.serialize_field("v", &self.schema_version)?;
        map.serialize_field("state", &self.state)?;
        map.serialize_field("model", &self.model_id)?;
        map.serialize_field("rev", &self.revision)?;
        map.serialize_field("bpm", &self.bpm)?;
        map.serialize_field("dur", &dur)?;
        map.serialize_field("meter", &meter)?;
        map.serialize_field("beats", &runs)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for RawBeatGrid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let document = Document::deserialize(deserializer)?;
        if !document.dur.is_finite() || document.dur.is_sign_negative() {
            return Err(D::Error::custom(
                "duration must be finite and non-negative without negative zero",
            ));
        }
        let duration = (document.dur > 0.0).then_some(document.dur);
        let meter = match document.meter {
            (0, 0) => None,
            (0, _) => return Err(D::Error::custom("unset meter requires origin 0")),
            (beats_per_bar, origin_beat_ordinal) => Some(Meter {
                beats_per_bar: NonZeroU16::new(beats_per_bar)
                    .ok_or_else(|| D::Error::custom("meter requires nonzero beats per bar"))?,
                origin_beat_ordinal,
            }),
        };
        let beats = runs::decode::<D::Error>(document.beats)?;
        Ok(Self {
            state: document.state,
            duration,
            meter,
            model_id: document.model.into_owned(),
            beats,
            bpm: document.bpm,
            schema_version: document.v,
            revision: document.rev,
        })
    }
}
