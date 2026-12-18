use std::ops::Range;

use rangemap::RangeSet;

use crate::{BlobError, Reader, Writer};

/// Reading a canonical length-prefixed coverage run list from a byte blob.
pub trait CoverageRead {
    /// Read a length-prefixed run list back into a range set, rejecting an
    /// empty, out-of-order, or overflowing run.
    ///
    /// # Errors
    ///
    /// Errors if the blob ends early or a run is empty, out of order, or
    /// overflowing.
    fn read_coverage(&mut self) -> Result<RangeSet<u64>, BlobError>;
}

/// Writing frame coverage into a byte blob, in the shape [`CoverageRead`]
/// reads back.
pub trait CoverageWrite {
    /// Write a run list the matching [`CoverageRead::read_coverage`] reads
    /// back.
    fn write_coverage(&mut self, coverage: &RangeSet<u64>);
}

impl CoverageRead for Reader<'_> {
    fn read_coverage(&mut self) -> Result<RangeSet<u64>, BlobError> {
        /// Bytes one run occupies in the blob: its start frame and its length.
        const RUN_BYTES: usize = 2 * size_of::<u64>();

        let count = self.read_count(RUN_BYTES)?;
        let mut coverage = RangeSet::new();
        let mut previous_end = None;
        for _ in 0..count {
            let start = self.read_u64()?;
            let frames = self.read_u64()?;
            let run: Range<u64> = start..start.saturating_add(frames);
            if frames == 0
                || run.end.saturating_sub(run.start) != frames
                || previous_end.is_some_and(|end| end >= start)
            {
                return Err(BlobError::Corrupt);
            }
            previous_end = Some(run.end);
            coverage.insert(run);
        }
        Ok(coverage)
    }
}

impl CoverageWrite for Writer<'_> {
    fn write_coverage(&mut self, coverage: &RangeSet<u64>) {
        self.write_len(coverage.len());
        for run in coverage.iter() {
            self.write_u64(run.start);
            self.write_u64(run.end.saturating_sub(run.start));
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn coverage_preserves_the_little_endian_run_list_format() {
        let coverage = [2..5, 9..13].into_iter().collect();
        let mut bytes = Vec::new();
        Writer::new(&mut bytes).write_coverage(&coverage);
        let expected: Vec<u8> = [2_u64, 2, 3, 9, 4]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect();
        assert_eq!(bytes, expected);
        let mut reader = Reader::new(&bytes);
        assert_eq!(
            reader.read_coverage().expect("valid separated runs"),
            coverage
        );
        reader
            .finish()
            .expect("coverage consumes exactly its run list");
    }

    #[kithara::test]
    fn empty_coverage_round_trips() {
        let mut bytes = Vec::new();
        Writer::new(&mut bytes).write_coverage(&RangeSet::new());
        assert_eq!(bytes, 0_u64.to_le_bytes());
        assert!(
            Reader::new(&bytes)
                .read_coverage()
                .expect("empty run list")
                .is_empty()
        );
    }

    #[kithara::test]
    #[case::empty_run(&[1, 4, 0])]
    #[case::overflow(&[1, u64::MAX, 1])]
    #[case::adjacent(&[2, 4, 2, 6, 1])]
    #[case::overlap(&[2, 4, 2, 5, 2])]
    #[case::out_of_order(&[2, 4, 2, 1, 1])]
    #[case::truncated(&[2, 4, 2])]
    #[case::untrusted_count(&[u64::MAX])]
    fn malformed_coverage_is_rejected(#[case] words: &[u64]) {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        assert!(matches!(
            Reader::new(&bytes).read_coverage(),
            Err(BlobError::Corrupt)
        ));
    }
}
