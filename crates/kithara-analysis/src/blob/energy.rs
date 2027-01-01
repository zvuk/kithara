use std::num::NonZeroU32;

use kithara_signal::{ChannelLayout, FrameCoverage, Speakers};

use super::{
    Reader, Writer,
    track::{read_ranges, write_ranges},
};
use crate::{BlobError, EnergyMap, TrackAnalysis};

impl TrackAnalysis {
    pub(super) fn validate_metrics(&self) -> Result<(), BlobError> {
        if let Some(energy) = self.energy()
            && (energy.sample_rate() != self.source_sample_rate()
                || energy.coverage().iter().any(|span| {
                    !self.coverage().covers(span) || self.extent().is_some_and(|end| span.end > end)
                }))
        {
            return Err(BlobError::Corrupt);
        }
        if let Some(bounds) = self.active_bounds()
            && (!self.coverage().contains(&bounds.first_sound_frame())
                || !self.coverage().contains(&bounds.last_sound_frame())
                || self
                    .extent()
                    .is_some_and(|end| bounds.last_sound_frame() >= end))
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

impl EnergyMap {
    pub(crate) fn read_section(bytes: &[u8], rate: NonZeroU32) -> Result<Self, BlobError> {
        let mut reader = Reader::new(bytes);
        let layout = read_layout(&mut reader)?;
        let bands = read_bands(&mut reader)?;
        let step = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let db = reader.read_f32()?..reader.read_f32()?;
        let count = usize::try_from(reader.read_u32()?).map_err(|_| BlobError::Corrupt)?;
        if count > reader.remaining() / (bands + 1) {
            return Err(BlobError::Corrupt);
        }
        let values = read_values(&mut reader, bands, count)?;
        let coverage = read_ranges(&mut reader)?.into_iter().collect();
        reader.finish()?;
        Self::new(rate, layout, bands, step, db, values, coverage)
    }

    pub(crate) fn write_section(&self, out: &mut Vec<u8>) -> Result<(), BlobError> {
        self.validate_source_layout()?;
        let mut writer = Writer::new(out);
        write_layout(&mut writer, self.channel_layout());
        writer.write_u8(u8::try_from(self.bands()).map_err(|_| BlobError::Corrupt)?);
        writer.write_u32(self.step_frames().get());
        let db = self.db_range();
        writer.write_f32(db.start);
        writer.write_f32(db.end);
        writer.write_u32(u32::try_from(self.samples().len()).map_err(|_| BlobError::TooLarge)?);
        for channel in 0..self.channels() {
            let mut previous = 0_u8;
            for value in self.samples() {
                writer.write_u8(value[channel].wrapping_sub(previous));
                previous = value[channel];
            }
        }
        write_ranges(&mut writer, self.coverage().len(), self.coverage().iter());
        Ok(())
    }
}

/// Decode the band count of a layout: four or five.
pub(crate) fn read_bands(reader: &mut Reader<'_>) -> Result<usize, BlobError> {
    match usize::from(reader.read_u8()?) {
        bands @ (4 | 5) => Ok(bands),
        _ => Err(BlobError::Corrupt),
    }
}

/// Decode `count` bins of the channels a `bands`-band layout measures, each
/// channel delta-coded; unmeasured slots stay zero.
fn read_values(
    reader: &mut Reader<'_>,
    bands: usize,
    count: usize,
) -> Result<Vec<[u8; EnergyMap::CHANNELS]>, BlobError> {
    let mut values = vec![[0; EnergyMap::CHANNELS]; count];
    for channel in 0..=bands {
        let mut previous = 0_u8;
        for value in &mut values {
            previous = previous.wrapping_add(reader.read_u8()?);
            value[channel] = previous;
        }
    }
    Ok(values)
}

/// Encode an optional source layout as absent, positioned speakers or an unspecified count.
pub(crate) fn write_layout(writer: &mut Writer<'_>, layout: Option<ChannelLayout>) {
    match layout.map(|layout| (layout.speakers(), layout.channels())) {
        None => writer.write_u8(0),
        Some((Some(speakers), _)) => {
            writer.write_u8(1);
            writer.write_u16(speakers.bits());
        }
        Some((None, channels)) => {
            writer.write_u8(2);
            writer.write_u16(channels);
        }
    }
}

/// Decode [`write_layout`], rejecting unknown speaker bits and empty layouts.
pub(crate) fn read_layout(reader: &mut Reader<'_>) -> Result<Option<ChannelLayout>, BlobError> {
    match reader.read_u8()? {
        0 => Ok(None),
        1 => Speakers::from_bits(reader.read_u16()?)
            .and_then(|speakers| ChannelLayout::try_from(speakers).ok())
            .map(Some)
            .ok_or(BlobError::Corrupt),
        2 => match reader.read_u16()? {
            0 => Err(BlobError::Corrupt),
            channels => Ok(Some(ChannelLayout::unspecified(channels))),
        },
        _ => Err(BlobError::Corrupt),
    }
}
