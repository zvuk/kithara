use std::{io::Write, num::NonZeroU32};

use base64::{
    Engine as _, encoded_len, engine::general_purpose::STANDARD, write::EncoderStringWriter,
};
use kithara_signal::{ChannelLayout, Speakers};

use super::{
    AnalysisJsonError::{self, Invalid, TooLarge},
    schema::{JsonEnergy, JsonWaveform},
};
use crate::{Bucket, EnergyMap, MAX_BUCKETS, RangeSet, Waveform, consts};

fn pack<const N: usize>(rows: &[[u8; N]], planes: usize) -> Result<String, AnalysisJsonError> {
    const CHUNK: usize = 1024;
    let size = encoded_len(rows.len() * planes, true).ok_or(TooLarge)?;
    let mut encoder = EncoderStringWriter::from_consumer(String::with_capacity(size), &STANDARD);
    let mut buffer = [0; CHUNK];
    for plane in 0..planes {
        for chunk in rows.chunks(CHUNK) {
            for (byte, row) in buffer.iter_mut().zip(chunk) {
                *byte = row[plane];
            }
            encoder
                .write_all(&buffer[..chunk.len()])
                .map_err(|_| Invalid("base64 data"))?;
        }
    }
    Ok(encoder.into_inner())
}

#[derive(Clone, Copy)]
pub(super) enum Planes {
    Energy,
    Waveform,
}

impl Planes {
    pub(super) fn size(self, count: usize) -> Result<(usize, usize, usize), AnalysisJsonError> {
        let (width, limit) = match self {
            Self::Energy => (consts::JSON_ENERGY_PLANES, consts::MAX_ENERGY_FRAMES),
            Self::Waveform => (consts::JSON_WAVE_PLANES, MAX_BUCKETS),
        };
        if count > limit {
            return Err(TooLarge);
        }
        let bytes = count.checked_mul(width).ok_or(TooLarge)?;
        let padding = bytes.next_multiple_of(consts::BASE64_BLOCK) - bytes;
        Ok((bytes, encoded_len(bytes, true).ok_or(TooLarge)?, padding))
    }
}

fn unpack<const N: usize>(
    data: &str,
    count: usize,
    kind: Planes,
) -> Result<Vec<[u8; N]>, AnalysisJsonError> {
    let (bytes, encoded, padding) = kind.size(count)?;
    if data.len() != encoded || data.len() - data.trim_end_matches('=').len() != padding {
        return Err(Invalid("base64 length"));
    }
    let decoded = STANDARD.decode(data).map_err(|_| Invalid("base64 data"))?;
    if decoded.len() != bytes {
        return Err(Invalid("decoded length"));
    }
    let mut rows = vec![[0; N]; count];
    for (plane, values) in decoded.chunks(count.max(1)).enumerate() {
        for (row, value) in rows.iter_mut().zip(values) {
            row[plane] = *value;
        }
    }
    Ok(rows)
}

pub(super) fn layout_tag(layout: ChannelLayout) -> [u16; 2] {
    [
        layout.channels(),
        layout.speakers().map_or(0, |roles| roles.bits()),
    ]
}

fn layout([channels, bits]: [u16; 2]) -> Result<ChannelLayout, AnalysisJsonError> {
    if bits == 0 && channels != 0 {
        return Ok(ChannelLayout::unspecified(channels));
    }
    Speakers::from_bits(bits)
        .and_then(|roles| ChannelLayout::try_from(roles).ok())
        .filter(|value| value.channels() == channels)
        .ok_or(Invalid("source layout"))
}

impl JsonEnergy<'_> {
    pub(super) fn decode(
        &self,
        rate: NonZeroU32,
        source: Option<[u16; 2]>,
        coverage: RangeSet<u64>,
    ) -> Result<EnergyMap, AnalysisJsonError> {
        let map = EnergyMap::try_new_planes(
            rate,
            source.map(layout).transpose()?,
            consts::JSON_ENERGY_PLANES - 1,
            self.step_frames,
            self.db_min..self.db_max,
            unpack(&self.data, self.count, Planes::Energy)?,
            coverage,
        )?;
        Ok(map)
    }

    pub(super) fn encode(map: &EnergyMap) -> Result<Self, AnalysisJsonError> {
        if map.channels() != consts::JSON_ENERGY_PLANES {
            return Err(Invalid("v1 requires five energy planes"));
        }
        let count = map.samples().len();
        if count > consts::MAX_ENERGY_FRAMES {
            return Err(TooLarge);
        }
        let db = map.db_range();
        Ok(Self {
            step_frames: map.step_frames(),
            db_min: db.start,
            db_max: db.end,
            count,
            data: pack(map.samples(), consts::JSON_ENERGY_PLANES)?.into(),
        })
    }
}

impl JsonWaveform<'_> {
    pub(super) fn decode(&self) -> Result<Waveform, AnalysisJsonError> {
        let rows =
            unpack::<{ consts::JSON_WAVE_PLANES }>(&self.data, self.count, Planes::Waveform)?;
        let buckets = rows.into_iter().map(Bucket::from).collect();
        Waveform::try_new(buckets, self.span_frames).map_err(|_| Invalid("waveform"))
    }

    pub(super) fn encode(wave: &Waveform) -> Result<Self, AnalysisJsonError> {
        Ok(Self {
            span_frames: wave.span_frames(),
            count: wave.len(),
            data: pack(wave.quantized_buckets(), consts::JSON_WAVE_PLANES)?.into(),
        })
    }
}
