use kithara_blob::{BlobError, CoverageRead, Reader};
use rangemap::RangeSet;

pub(crate) type Levels = [u8; crate::Spectrogram::ROWS];
pub(crate) type Columns = [[u8; 8]; crate::consts::COLUMNS];
pub(crate) type ReducedWindow = (u64, Option<Box<Columns>>);

pub(crate) struct RowResume {
    pub(crate) samples: Box<[f32]>,
    pub(crate) levels: Vec<Levels>,
}

/// Analyzer state that lets a stopped waveform pass continue without decoding
/// the source ranges it already reduced. This is a checkpoint of the algorithm,
/// not a waveform result: a served waveform never carries one.
pub struct WaveformResume {
    pub(crate) rows: Option<RowResume>,
    pub(crate) columns: Vec<ReducedWindow>,
    pub(crate) partials: Vec<WaveformPartialResume>,
    pub(crate) opened: u64,
}

/// One window whose span is not yet inside a single covered run.
pub struct WaveformPartialResume {
    pub(crate) samples: Box<[f32]>,
    pub(crate) written: RangeSet<u64>,
    pub(crate) index: u64,
    pub(crate) seq: u64,
}

impl WaveformResume {
    /// Read the waveform section of a resume record.
    ///
    /// # Errors
    ///
    /// Returns [`BlobError::Version`] for an old header or [`BlobError::Corrupt`]
    /// for truncated or contradictory data.
    pub fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let count = reader.read_count(9)?;
        let columns = Self::decode_columns(reader, count)?;
        let partial_count = reader.read_count(32)?;
        let mut partials: Vec<WaveformPartialResume> =
            Vec::with_capacity(Reader::capacity_for(partial_count));
        let mut previous = None;
        for _ in 0..partial_count {
            let index = reader.read_ordered(previous)?;
            previous = Some(index);
            partials.push(WaveformPartialResume::decode(reader, index)?);
        }
        let opened = reader.read_u64()?;
        if reader.remaining() == 0 {
            return Err(BlobError::Version {
                found: 0,
                expected: 1,
            });
        }
        let rows = if reader.read_header(crate::consts::RESUME_MAGIC, 1)? != 0 {
            let bytes = reader.read_slice(
                count
                    .checked_mul(crate::Spectrogram::ROWS)
                    .ok_or(BlobError::Corrupt)?,
            )?;
            Some(RowResume {
                levels: bytes.as_chunks::<{ crate::Spectrogram::ROWS }>().0.to_vec(),
                samples: reader.read_samples()?,
            })
        } else {
            None
        };
        let resume = Self {
            rows,
            columns,
            partials,
            opened,
        };
        resume.validate()?;
        Ok(resume)
    }

    fn decode_columns(
        reader: &mut Reader<'_>,
        count: usize,
    ) -> Result<Vec<ReducedWindow>, BlobError> {
        let mut columns: Vec<ReducedWindow> = Vec::with_capacity(Reader::capacity_for(count));
        let mut previous = None;
        for _ in 0..count {
            let index = reader.read_ordered(previous)?;
            previous = Some(index);
            let values = if reader.read_bool()? {
                let mut values = Box::new([[0; 8]; crate::consts::COLUMNS]);
                for column in values.as_mut() {
                    *column = reader.read_array()?;
                }
                Some(values)
            } else {
                None
            };
            columns.push((index, values));
        }

        Ok(columns)
    }

    fn validate(&self) -> Result<(), BlobError> {
        if self.rows.as_ref().is_some_and(|rows| {
            rows.levels.len() != self.columns.len()
                || rows.samples.iter().any(|sample| !sample.is_finite())
        }) {
            return Err(BlobError::Corrupt);
        }
        let mut partials = self.partials.iter();
        let mut partial = partials.next();
        for (index, _) in &self.columns {
            while partial.is_some_and(|held| held.index < *index) {
                partial = partials.next();
            }
            if partial.is_some_and(|held| held.index == *index) {
                return Err(BlobError::Corrupt);
            }
        }
        if self.partials.iter().any(|held| {
            held.samples.is_empty()
                || held.written.iter().next().is_none()
                || held.seq >= self.opened
        }) {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

impl WaveformPartialResume {
    fn decode(reader: &mut Reader<'_>, index: u64) -> Result<Self, BlobError> {
        Ok(Self {
            index,
            samples: reader.read_samples()?,
            written: reader.read_coverage()?,
            seq: reader.read_u64()?,
        })
    }
}
