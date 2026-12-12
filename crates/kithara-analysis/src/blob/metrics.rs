use super::{Reader, Writer};
use crate::{ActiveBounds, BlobError, LoudnessSummary};

impl LoudnessSummary {
    pub(crate) fn read_section(bytes: &[u8]) -> Result<Self, BlobError> {
        let mut reader = Reader::new(bytes);
        let flags = reader.read_u32()?;
        if flags > 1 {
            return Err(BlobError::Corrupt);
        }
        let integrated = reader.read_f32()?;
        let peak = reader.read_f32()?;
        let range = (flags == 1).then(|| reader.read_f32()).transpose()?;
        reader.finish()?;
        Self::new(integrated, peak, range)
    }

    pub(crate) fn write_section(self, out: &mut Vec<u8>) {
        let mut writer = Writer::new(out);
        writer.write_u32(u32::from(self.lra_lu().is_some()));
        writer.write_f32(self.integrated_lufs());
        writer.write_f32(self.true_peak_dbtp());
        if let Some(range) = self.lra_lu() {
            writer.write_f32(range);
        }
    }
}

impl ActiveBounds {
    pub(crate) fn read_section(bytes: &[u8]) -> Result<Self, BlobError> {
        let mut reader = Reader::new(bytes);
        let value = Self::new(reader.read_u64()?, reader.read_u64()?, reader.read_f32()?)?;
        reader.finish()?;
        Ok(value)
    }

    pub(crate) fn write_section(self, out: &mut Vec<u8>) {
        let mut writer = Writer::new(out);
        writer.write_u64(self.first_sound_frame());
        writer.write_u64(self.last_sound_frame());
        writer.write_f32(self.threshold_dbfs());
    }
}
