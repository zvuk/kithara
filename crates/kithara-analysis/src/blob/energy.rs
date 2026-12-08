use std::num::NonZeroU32;

use kithara_signal::FrameCoverage;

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
        let step = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let db = reader.read_f32()?..reader.read_f32()?;
        let count = usize::try_from(reader.read_u32()?).map_err(|_| BlobError::Corrupt)?;
        if count > reader.remaining() / 5 {
            return Err(BlobError::Corrupt);
        }
        let mut values = vec![[0; 5]; count];
        for channel in 0..5 {
            let mut previous = 0_u8;
            for value in &mut values {
                previous = previous.wrapping_add(reader.read_u8()?);
                value[channel] = previous;
            }
        }
        let coverage = read_ranges(&mut reader)?.into_iter().collect();
        reader.finish()?;
        Self::new(rate, step, db, values, coverage)
    }

    pub(crate) fn write_section(&self, out: &mut Vec<u8>) -> Result<(), BlobError> {
        let mut writer = Writer::new(out);
        writer.write_u32(self.step_frames().get());
        let db = self.db_range();
        writer.write_f32(db.start);
        writer.write_f32(db.end);
        writer.write_u32(u32::try_from(self.samples().len()).map_err(|_| BlobError::TooLarge)?);
        for channel in 0..5 {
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
