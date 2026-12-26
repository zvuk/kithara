use std::num::NonZeroU32;

use kithara_signal::FrameCoverage;

use super::{
    Reader, Writer,
    energy::{read_layout, write_layout},
};
use crate::{
    BlobError, TrackAnalysis,
    artifact::{LocalPeakRms, LocalPeakRmsBlock},
    consts,
};

impl LocalPeakRms {
    /// Decode exact processed-clock local peak and RMS blocks.
    ///
    /// # Errors
    /// Rejects invalid geometry, nonfinite samples and unsupported coverage.
    pub(crate) fn read_section(bytes: &[u8], rate: NonZeroU32) -> Result<Self, BlobError> {
        let mut reader = Reader::new(bytes);
        if reader.read_str()? != consts::LOCAL_METHOD || reader.read_str()? != consts::LOCAL_PROFILE
        {
            return Err(BlobError::Corrupt);
        }
        let layout = read_layout(&mut reader)?.ok_or(BlobError::Corrupt)?;
        if layout.channels() == 0 {
            return Err(BlobError::Corrupt);
        }
        let origin = reader.read_varint()?;
        let source_frames = reader.read_varint()?;
        let blocks = read_blocks(&mut reader)?;
        reader.finish()?;
        Self::new(rate, layout, origin, source_frames, blocks)
    }

    pub(crate) fn write_section(&self, out: &mut Vec<u8>) -> Result<(), BlobError> {
        let mut writer = Writer::new(out);
        writer.write_str(self.method())?;
        writer.write_str(self.profile())?;
        write_layout(&mut writer, Some(self.layout()));
        writer.write_varint(self.mapping_offset());
        writer.write_varint(self.source_frames());
        writer.write_varint(u64::try_from(self.blocks().len()).map_err(|_| BlobError::TooLarge)?);
        for block in self.blocks() {
            let range = block.range();
            let len = range
                .end
                .checked_sub(range.start)
                .filter(|len| *len > 0)
                .ok_or(BlobError::Corrupt)?;
            writer.write_varint(range.start);
            writer.write_varint(len);
            writer.write_f64(block.peak());
            writer.write_f64(block.power());
        }
        Ok(())
    }
}

impl TrackAnalysis {
    pub(super) fn validate_local_peak_rms(&self) -> Result<(), BlobError> {
        let Some(series) = self.local_peak_rms() else {
            return Ok(());
        };
        let origin = self
            .media_origin()
            .map(|origin| crate::artifact::local::media_frame(self.source_sample_rate(), origin));
        if origin.is_some_and(|origin| origin != Some(series.mapping_offset()))
            || series.source_sample_rate() != self.source_sample_rate()
            || series.processed_sample_rate().get()
                != self
                    .source_sample_rate()
                    .get()
                    .saturating_mul(consts::LOCAL_OVERSAMPLE)
            || self
                .extent()
                .is_some_and(|end| series.source_frames() > end)
            || series.blocks().iter().any(|block| {
                let range = block.range();
                range.end - range.start != u64::from(series.processed_sample_rate().get()) / 2
                    && (!self.is_settled() || self.extent() != Some(series.source_frames()))
            })
            || series.coverage().iter().any(|span| {
                !self.coverage().covers(span) || self.extent().is_some_and(|end| span.end > end)
            })
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

fn read_blocks(reader: &mut Reader<'_>) -> Result<Vec<LocalPeakRmsBlock>, BlobError> {
    let count = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count > consts::MAX_DECODED_ANALYSIS_BYTES / consts::LOCAL_BLOCK_WIRE_MIN {
        return Err(BlobError::TooLarge);
    }
    if count > reader.remaining() / consts::LOCAL_BLOCK_WIRE_MIN {
        return Err(BlobError::Corrupt);
    }
    let mut blocks: Vec<LocalPeakRmsBlock> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        blocks.push(read_block(reader)?);
    }
    Ok(blocks)
}

fn read_block(reader: &mut Reader<'_>) -> Result<LocalPeakRmsBlock, BlobError> {
    let start = reader.read_varint()?;
    let end = start
        .checked_add(reader.read_varint()?)
        .ok_or(BlobError::Corrupt)?;
    LocalPeakRmsBlock::new(start..end, reader.read_f64()?, reader.read_f64()?)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;
    use rangemap::RangeSet;

    use super::{Writer, write_layout};
    use crate::{
        AnalysisFingerprint, TrackAnalysis,
        artifact::{LocalPeakRms, LocalPeakRmsBlock},
        consts,
    };

    fn hz(rate: u32) -> NonZeroU32 {
        NonZeroU32::new(rate).expect("rate")
    }

    fn series() -> LocalPeakRms {
        LocalPeakRms::new(
            hz(100),
            ChannelLayout::STEREO,
            0,
            150,
            vec![
                LocalPeakRmsBlock::new(0..200, 0.0, 0.0).expect("silence"),
                LocalPeakRmsBlock::new(400..600, 1.25, 0.5).expect("tail"),
            ],
        )
        .expect("series")
    }

    fn track(series: LocalPeakRms, tag: &str) -> TrackAnalysis {
        let mut coverage = RangeSet::new();
        coverage.insert(0..50);
        coverage.insert(100..150);
        TrackAnalysis::builder()
            .token("local".into())
            .source_sample_rate(hz(100))
            .extent(150)
            .revision(1)
            .settled(true)
            .coverage(coverage)
            .fingerprint(AnalysisFingerprint::builder().local_peak_rms(tag).build())
            .local_peak_rms(series)
            .build()
    }

    #[kithara::test]
    fn local_section_round_trips_sparse_silence_and_fingerprint() {
        let series = series();
        let mut body = Vec::new();
        series.write_section(&mut body).expect("encode");
        let read = LocalPeakRms::read_section(&body, hz(100)).expect("decode");
        assert_eq!(read.blocks().len(), 2);
        assert_eq!(read.blocks()[0].power(), 0.0);
        assert_eq!(read.blocks()[1].peak(), 1.25);
        assert_eq!(read.source_frames(), 150);
        assert_eq!(read.profile(), consts::LOCAL_PROFILE);

        let want = track(series, consts::LOCAL_METHOD);
        let mut bytes = Vec::new();
        want.write_to(&mut bytes).expect("document");
        let got = TrackAnalysis::try_from(bytes.as_slice()).expect("document decodes");
        assert_eq!(
            got.fingerprint().local_peak_rms(),
            Some(consts::LOCAL_METHOD)
        );
        let got_series = got.local_peak_rms().expect("series");
        assert_eq!(got_series.blocks()[1].range(), 400..600);
        assert_eq!(
            got_series.coverage(),
            want.local_peak_rms().expect("input series").coverage()
        );
        assert_eq!(got_series.method(), consts::LOCAL_METHOD);
    }

    #[kithara::test]
    fn corrupt_bodies_do_not_yield_invalid_samples_or_bounds() {
        let rate = hz(100);
        let mut body = Vec::new();
        series().write_section(&mut body).expect("encode");
        let mut truncated = body.clone();
        truncated.pop();
        assert!(LocalPeakRms::read_section(&truncated, rate).is_err());

        let claims = [
            section(&[(0, 200, f64::NAN, 0.0)]),
            section(&[(0, 200, 1.0, f64::INFINITY)]),
            section(&[(0, 200, 1.0, 1.5)]),
            section(&[(0, 200, 1.0, 0.0)]),
            section(&[(0, 200, 1.0, 0.004)]),
            section(&[(0, 100, 0.5, 0.1)]),
            section(&[(50, 200, 0.5, 0.1)]),
            section(&[(0, 200, 0.5, 0.1), (100, 200, 0.4, 0.1)]),
            section(&[(0, 200, -1.0, 0.0)]),
        ];
        for bytes in claims {
            assert!(LocalPeakRms::read_section(&bytes, rate).is_err());
        }

        let mut claimed = Vec::new();
        let mut writer = Writer::new(&mut claimed);
        writer.write_str(consts::LOCAL_METHOD).expect("method");
        writer.write_str(consts::LOCAL_PROFILE).expect("profile");
        write_layout(&mut writer, Some(ChannelLayout::MONO));
        writer.write_varint(0);
        writer.write_varint(100);
        writer.write_varint(1_000_000);
        assert!(LocalPeakRms::read_section(&claimed, rate).is_err());
    }

    #[kithara::test]
    fn snapshot_rejects_rate_source_count_and_uncovered_blocks() {
        let series = series();
        let mut coverage = RangeSet::new();
        coverage.insert(0..50);
        coverage.insert(100..150);
        let base = |rate, extent, coverage: RangeSet<u64>| {
            TrackAnalysis::builder()
                .token("local".into())
                .source_sample_rate(rate)
                .extent(extent)
                .revision(1)
                .settled(true)
                .coverage(coverage)
                .local_peak_rms(series.clone())
                .build()
        };
        let mut bytes = Vec::new();
        assert!(
            base(hz(200), 150, coverage.clone())
                .write_to(&mut bytes)
                .is_err()
        );
        bytes.clear();
        assert!(
            base(hz(100), 149, coverage.clone())
                .write_to(&mut bytes)
                .is_err()
        );
        bytes.clear();
        let mut hole = RangeSet::new();
        hole.insert(0..50);
        assert!(base(hz(100), 150, hole).write_to(&mut bytes).is_err());
        bytes.clear();
        track(series, consts::LOCAL_METHOD)
            .write_to(&mut bytes)
            .expect("covered series stores");
    }

    fn section(blocks: &[(u64, u64, f64, f64)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut writer = Writer::new(&mut out);
        writer.write_str(consts::LOCAL_METHOD).expect("method");
        writer.write_str(consts::LOCAL_PROFILE).expect("profile");
        write_layout(&mut writer, Some(ChannelLayout::MONO));
        writer.write_varint(0);
        writer.write_varint(100);
        writer.write_varint(u64::try_from(blocks.len()).expect("len"));
        for (start, end, peak, power) in blocks {
            writer.write_varint(*start);
            writer.write_varint(end - start);
            writer.write_f64(*peak);
            writer.write_f64(*power);
        }
        out
    }
}
