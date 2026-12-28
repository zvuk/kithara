use kithara_blob::{Blob, BlobError, Reader, Writer};
use kithara_platform::sync::Arc;

use crate::MAX_BUCKETS;

/// Column-major semitone cells on a fixed -96 to 0 dBFS scale.
pub const SPECTROGRAM_BYTES_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SpectrogramError {
    #[error("spectrogram exceeds the column limit")]
    TooLarge,
    #[error("spectrogram cells do not fill the declared columns")]
    Shape,
}

/// Each column stores one byte per semitone in ascending pitch order.
#[derive(Clone, Debug, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub struct Spectrogram {
    #[field(get, deref = "[u8]")]
    cells: Arc<[u8]>,
}

impl Spectrogram {
    pub const FLOOR_DB: f64 = -96.0;
    pub const MAX_COLUMNS: usize = MAX_BUCKETS;
    pub const ROWS: usize = 108;

    #[must_use]
    pub fn columns(&self) -> usize {
        self.cells.len() / Self::ROWS
    }

    /// Centre frequency from C1 through B9.
    #[must_use]
    pub fn row_hz(row: usize) -> Option<f64> {
        let note = f64::from(u8::try_from(row).ok()?);
        (row < Self::ROWS).then(|| 440.0 * ((note - 45.0) / 12.0).exp2())
    }

    fn validate(columns: usize, len: usize) -> Result<(), SpectrogramError> {
        if columns > Self::MAX_COLUMNS {
            return Err(SpectrogramError::TooLarge);
        }
        if len != columns * Self::ROWS {
            return Err(SpectrogramError::Shape);
        }
        Ok(())
    }

    pub fn write_to(&self, out: &mut Vec<u8>) {
        kithara_blob::write_to(self, out);
    }
}

impl TryFrom<(usize, Vec<u8>)> for Spectrogram {
    type Error = SpectrogramError;

    fn try_from((columns, cells): (usize, Vec<u8>)) -> Result<Self, Self::Error> {
        Self::validate(columns, cells.len())?;
        Ok(Self {
            cells: cells.into(),
        })
    }
}

impl TryFrom<&[u8]> for Spectrogram {
    type Error = BlobError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        kithara_blob::from_bytes(bytes)
    }
}

impl Blob for Spectrogram {
    const VERSION: u32 = SPECTROGRAM_BYTES_VERSION;

    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        if reader.read_u32()? as usize != Self::ROWS {
            return Err(BlobError::Corrupt);
        }
        let columns = reader.read_u32()? as usize;
        Self::validate(columns, reader.remaining()).map_err(|_| BlobError::Corrupt)?;
        Ok(Self {
            cells: Arc::from(reader.read_slice(reader.remaining())?),
        })
    }

    fn encode(&self, writer: &mut Writer<'_>) {
        writer.write_u32(u32::try_from(Self::ROWS).unwrap_or(u32::MAX));
        writer.write_u32(u32::try_from(self.columns()).unwrap_or(u32::MAX));
        writer.write_bytes(&self.cells);
    }
}
