use std::{fmt, num::NonZeroU16};

use num_traits::ToPrimitive;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{
        Error, MapAccess, SeqAccess, Visitor,
        value::{MapAccessDeserializer, SeqAccessDeserializer},
    },
};

use crate::grid::GridBeat;

pub(super) enum Ordinals {
    Counted(Counted),
    Listed(Vec<i64>),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Counted {
    first: i64,
    count: NonZeroU16,
}

impl Serialize for Ordinals {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Counted(value) => value.serialize(serializer),
            Self::Listed(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Ordinals {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrdinalsVisitor;
        impl<'de> Visitor<'de> for OrdinalsVisitor {
            type Value = Ordinals;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("counted ordinals or an ordinal list")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                Counted::deserialize(MapAccessDeserializer::new(map)).map(Ordinals::Counted)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                Vec::deserialize(SeqAccessDeserializer::new(seq)).map(Ordinals::Listed)
            }
        }
        deserializer.deserialize_any(OrdinalsVisitor)
    }
}

impl Ordinals {
    pub(super) fn encode(beats: &[GridBeat], first: i64) -> Self {
        let dense = beats
            .windows(2)
            .all(|pair| pair[0].ordinal.checked_add(1) == Some(pair[1].ordinal));
        let count = u16::try_from(beats.len()).ok().and_then(NonZeroU16::new);
        match (dense, count) {
            (true, Some(count)) => Self::Counted(Counted { first, count }),
            _ => Self::Listed(beats.iter().map(|beat| beat.ordinal).collect()),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Counted(value) => usize::from(value.count.get()),
            Self::Listed(value) => value.len(),
        }
    }

    pub(super) fn at(&self, index: usize) -> Option<i64> {
        match self {
            Self::Counted(value) => {
                if index >= usize::from(value.count.get()) {
                    return None;
                }
                value.first.checked_add(index.to_i64()?)
            }
            Self::Listed(value) => value.get(index).copied(),
        }
    }

    pub(super) fn validate<E: Error>(&self) -> Result<i64, E> {
        let first = self
            .at(0)
            .ok_or_else(|| E::custom("regular ordinals must not be empty"))?;
        match self {
            Self::Counted(value) => {
                first
                    .checked_add(i64::from(value.count.get()) - 1)
                    .ok_or_else(|| E::custom("regular ordinal arithmetic is not representable"))?;
            }
            Self::Listed(value) => {
                let mut previous = None;
                for &ordinal in value {
                    if previous.is_some_and(|last| last >= ordinal) {
                        return Err(E::custom("regular ordinals must increase"));
                    }
                    offset(ordinal, first).ok_or_else(|| {
                        E::custom("regular ordinal arithmetic is not representable")
                    })?;
                    previous = Some(ordinal);
                }
            }
        }
        Ok(first)
    }
}

pub(super) fn offset(ordinal: i64, first: i64) -> Option<f64> {
    let value = ordinal.checked_sub(first)?;
    let scalar = value.to_f64()?;
    (scalar.to_i64() == Some(value)).then_some(scalar)
}
