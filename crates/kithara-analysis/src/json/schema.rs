use std::{
    borrow::Cow,
    fmt,
    marker::PhantomData,
    num::{NonZeroU32, NonZeroU64},
};

use num_traits::ToPrimitive;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, MapAccess, Visitor, value::MapAccessDeserializer},
};

use crate::RawBeatGrid;

pub(super) fn object<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    struct Object<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an analysis object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(PhantomData))
}

fn nested<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    object(deserializer).map(Some)
}

fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn score<E: serde::de::Error>(value: f64) -> Result<Option<f32>, E> {
    if value > 1.0 {
        return Err(E::custom("score exceeds one"));
    }
    value
        .to_f32()
        .filter(|score| score.is_finite())
        .map(Some)
        .ok_or_else(|| E::custom("nonfinite score"))
}

fn strength<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f32>, D::Error> {
    score(f64::deserialize(deserializer)?)
}

fn confidence<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f32>, D::Error> {
    let value = f64::deserialize(deserializer)?;
    if value.is_sign_negative() {
        return Err(D::Error::custom("negative beat confidence"));
    }
    score(value)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AnalysisDocument<'input> {
    pub v: u32,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub sr: Option<NonZeroU32>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub origin: Option<f64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub dur: Option<f64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub extent: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub complete: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub missing: Option<Vec<[u64; 2]>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub grid: Option<RawBeatGrid>,
    #[serde(
        default,
        deserialize_with = "confidence",
        skip_serializing_if = "Option::is_none"
    )]
    pub beat_confidence: Option<f32>,
    #[serde(
        default,
        deserialize_with = "nested",
        skip_serializing_if = "Option::is_none"
    )]
    pub key: Option<JsonKey>,
    #[serde(
        borrow,
        default,
        deserialize_with = "nested",
        skip_serializing_if = "Option::is_none"
    )]
    pub energy: Option<JsonEnergy<'input>>,
    #[serde(
        default,
        deserialize_with = "nested",
        skip_serializing_if = "Option::is_none"
    )]
    pub loudness: Option<JsonLoudness>,
    #[serde(
        default,
        deserialize_with = "nested",
        skip_serializing_if = "Option::is_none"
    )]
    pub bounds: Option<JsonBounds>,
    #[serde(
        borrow,
        default,
        deserialize_with = "nested",
        skip_serializing_if = "Option::is_none"
    )]
    pub waveform: Option<JsonWaveform<'input>>,
    #[serde(
        default,
        deserialize_with = "nested",
        skip_serializing_if = "Option::is_none"
    )]
    pub tags: Option<JsonTags>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JsonKey {
    pub camelot: String,
    #[serde(
        default,
        deserialize_with = "strength",
        skip_serializing_if = "Option::is_none"
    )]
    pub strength: Option<f32>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JsonEnergy<'input> {
    pub step_frames: NonZeroU32,
    pub db_min: f32,
    pub db_max: f32,
    pub count: usize,
    #[serde(borrow)]
    pub data: Cow<'input, str>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JsonWaveform<'input> {
    pub span_frames: NonZeroU64,
    pub count: usize,
    #[serde(borrow)]
    pub data: Cow<'input, str>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JsonLoudness {
    pub lufs: f32,
    pub true_peak_dbtp: f32,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub lra: Option<f32>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JsonBounds {
    pub first_sound: f64,
    pub last_sound: f64,
    pub threshold_dbfs: f32,
}

#[derive(Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JsonTags {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub beat: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub key: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub energy: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub loudness: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub bounds: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub waveform: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub revision: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub settled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub frontier: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub layout: Option<[u16; 2]>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub energy_missing: Option<Vec<[u64; 2]>>,
}
