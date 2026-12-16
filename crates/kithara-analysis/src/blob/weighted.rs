use std::num::NonZeroU32;

use kithara_signal::FrameCoverage;

use super::{
    Reader, Writer,
    energy::{read_layout, write_layout},
};
use crate::{BlobError, TrackAnalysis, WeightedLoudness, WeightedPower, consts};

impl WeightedLoudness {
    pub(crate) const TLV: u8 = 0x08;

    /// Decode exact native-source weighted measurements.
    ///
    /// # Errors
    /// Rejects invalid geometry, non-finite powers and unsupported measured coverage.
    pub(crate) fn read_section(bytes: &[u8], rate: NonZeroU32) -> Result<Self, BlobError> {
        let mut reader = Reader::new(bytes);
        let layout = read_layout(&mut reader)?.ok_or(BlobError::Corrupt)?;
        let channels = layout.channels();
        if channels == 0 {
            return Err(BlobError::Corrupt);
        }
        let revision = reader.read_varint()?;
        let covered = reader.read_varint()?;
        let bars = read_powers(&mut reader, channels)?;
        let windows = read_powers(&mut reader, channels)?;
        reader.finish()?;
        Self::new(rate, layout, revision, covered, bars, windows)
    }

    pub(crate) fn write_section(&self, out: &mut Vec<u8>) -> Result<(), BlobError> {
        let mut writer = Writer::new(out);
        write_layout(&mut writer, Some(self.layout()));
        writer.write_varint(self.revision());
        writer.write_varint(self.covered_frames());
        write_powers(&mut writer, self.bars())?;
        write_powers(&mut writer, self.windows())
    }
}

impl TrackAnalysis {
    pub(super) fn validate_weighted(&self) -> Result<(), BlobError> {
        let Some(weighted) = self.weighted_loudness() else {
            return Ok(());
        };
        let covered = weighted.covered_frames();
        if weighted.sample_rate() != self.source_sample_rate()
            || self.extent().is_some_and(|end| covered > end)
            || !self.coverage().covers(&(0..covered))
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

fn read_powers(reader: &mut Reader<'_>, channels: u16) -> Result<Vec<WeightedPower>, BlobError> {
    const POWER_WIRE_MIN: usize = 3;
    let count = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count > consts::MAX_DECODED_ANALYSIS_BYTES / POWER_WIRE_MIN {
        return Err(BlobError::TooLarge);
    }
    if count > reader.remaining() / POWER_WIRE_MIN {
        return Err(BlobError::Corrupt);
    }
    let mut powers: Vec<WeightedPower> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        powers.push(read_power(reader, channels)?);
    }
    Ok(powers)
}

fn read_power(reader: &mut Reader<'_>, channels: u16) -> Result<WeightedPower, BlobError> {
    let start = reader.read_varint()?;
    let end = start
        .checked_add(reader.read_varint()?)
        .ok_or(BlobError::Corrupt)?;
    let power = reader.read_bool()?.then(|| reader.read_f64()).transpose()?;
    WeightedPower::new(start..end, power, channels)
}

fn write_powers(writer: &mut Writer<'_>, powers: &[WeightedPower]) -> Result<(), BlobError> {
    writer.write_varint(u64::try_from(powers.len()).map_err(|_| BlobError::TooLarge)?);
    for power in powers {
        let range = power.range();
        let len = range
            .end
            .checked_sub(range.start)
            .filter(|len| *len > 0)
            .ok_or(BlobError::Corrupt)?;
        writer.write_varint(range.start);
        writer.write_varint(len);
        match power.power() {
            Some(value) => {
                writer.write_bool(true);
                writer.write_f64(value);
            }
            None => writer.write_bool(false),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;
    use rangemap::RangeSet;

    use super::{Writer, write_layout};
    use crate::{
        AnalysisFingerprint, AnalysisProgress, TrackAnalysis, WeightedLoudness, WeightedPower,
    };

    fn hz(rate: u32) -> NonZeroU32 {
        NonZeroU32::new(rate).expect("rate")
    }

    fn write_series(writer: &mut Writer<'_>, series: &[(u64, u64, Option<f64>)]) {
        writer.write_varint(u64::try_from(series.len()).expect("series len"));
        for (start, end, value) in series {
            writer.write_varint(*start);
            writer.write_varint(end - start);
            writer.write_bool(value.is_some());
            if let Some(value) = value {
                writer.write_f64(*value);
            }
        }
    }

    fn section(
        covered: u64,
        bars: &[(u64, u64, Option<f64>)],
        windows: &[(u64, u64, Option<f64>)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut writer = Writer::new(&mut out);
        write_layout(&mut writer, Some(ChannelLayout::MONO));
        writer.write_varint(3);
        writer.write_varint(covered);
        write_series(&mut writer, bars);
        write_series(&mut writer, windows);
        out
    }

    fn seconds(rate: u32) -> u64 {
        u64::from(rate) * 3
    }

    #[kithara::test]
    fn weighted_section_round_trips_power_lufs_and_fingerprint() {
        let rate = hz(48_000);
        let span = seconds(48_000);
        let channels = ChannelLayout::MONO.channels();
        let weighted = WeightedLoudness::new(
            rate,
            ChannelLayout::MONO,
            7,
            span,
            vec![WeightedPower::new(0..span, Some(0.25), channels).expect("bar")],
            vec![WeightedPower::new(0..span, Some(0.0), channels).expect("window")],
        )
        .expect("weighted");
        let mut body = Vec::new();
        weighted.write_section(&mut body).expect("encode");
        let read = WeightedLoudness::read_section(&body, rate).expect("decode");
        assert_eq!(read.sample_rate(), rate);
        assert_eq!(read.layout(), ChannelLayout::MONO);
        assert_eq!(read.revision(), 7);
        assert_eq!(read.covered_frames(), span);
        assert_eq!(read.bars()[0].power(), Some(0.25));
        let lufs = read.bars()[0].lufs().expect("positive power has loudness");
        assert!((lufs - (-0.691 + 10.0 * 0.25_f64.log10())).abs() < 1e-9);
        assert_eq!(read.windows()[0].power(), Some(0.0));
        assert_eq!(read.windows()[0].lufs(), None);
        assert!(read.bar(0..span, 7).is_some());
        assert!(read.bar(0..span, 8).is_none());

        let mut coverage = RangeSet::new();
        coverage.insert(0..span);
        let track = TrackAnalysis::builder()
            .token("weighted".into())
            .source_sample_rate(rate)
            .extent(span)
            .revision(1)
            .settled(true)
            .coverage(coverage)
            .fingerprint(
                AnalysisFingerprint::builder()
                    .weighted_loudness("sha256:0123abcd")
                    .build(),
            )
            .weighted_loudness(weighted)
            .build();
        let mut bytes = Vec::new();
        track.write_to(&mut bytes).expect("document");
        let got = TrackAnalysis::try_from(bytes.as_slice()).expect("document decodes");
        assert_eq!(
            got.fingerprint().weighted_loudness(),
            Some("sha256:0123abcd")
        );
        assert_eq!(got.weighted_loudness().expect("series").revision(), 7);
    }

    #[kithara::test]
    fn incomplete_declared_bars_and_their_tag_survive_progress_narrowing() {
        let rate = hz(48_000);
        let span = seconds(48_000);
        let weighted = WeightedLoudness::read_section(&section(1, &[(0, span, None)], &[]), rate)
            .expect("an unfinished declared bar is unavailable");
        let fingerprint = AnalysisFingerprint::builder()
            .weighted_loudness("k:v1")
            .build();
        let track = TrackAnalysis::builder()
            .token("partial".into())
            .revision(1)
            .source_sample_rate(rate)
            .settled(true)
            .extent(span)
            .coverage(std::iter::once(0..1).collect())
            .fingerprint(fingerprint.clone())
            .weighted_loudness(weighted)
            .build();
        let progress = AnalysisProgress::new(track, None);
        let mut bytes = Vec::new();
        progress
            .write_to(&mut bytes)
            .expect("encode partial publication");
        let read = AnalysisProgress::try_from((bytes.as_slice(), &fingerprint)).expect("narrow");
        let weighted = read
            .analysis()
            .weighted_loudness()
            .expect("retained weighted result");
        assert_eq!(
            weighted.bar(0..span, 3).expect("declared bar").power(),
            None
        );
        assert_eq!(read.analysis().fingerprint(), &fingerprint);
    }

    #[kithara::test]
    fn corrupt_bodies_do_not_yield_powers_past_the_prefix() {
        let span = seconds(48_000);
        let rate = hz(48_000);
        let claims = [
            section(span, &[(0, span, Some(1.0)), (0, 1, Some(1.0))], &[]),
            section(span, &[(0, span + 1, Some(1.0))], &[]),
            section(span, &[(0, span, Some(-1.0))], &[(0, span, Some(0.0))]),
            section(span, &[], &[(0, span, Some(f64::NAN))]),
            section(span, &[], &[(1, span, Some(0.0))]),
            section(span, &[], &[(0, span, None)]),
            section(span, &[(0, span, None)], &[(0, span, Some(0.0))]),
        ];
        for bytes in claims {
            assert!(WeightedLoudness::read_section(&bytes, rate).is_err());
        }
        let mut truncated = section(span, &[(0, span, Some(1.0))], &[(0, span, Some(0.0))]);
        truncated.pop();
        assert!(WeightedLoudness::read_section(&truncated, rate).is_err());
        let mut claimed = Vec::new();
        let mut writer = Writer::new(&mut claimed);
        write_layout(&mut writer, Some(ChannelLayout::MONO));
        writer.write_varint(1);
        writer.write_varint(span);
        writer.write_varint(1_000_000);
        assert!(WeightedLoudness::read_section(&claimed, rate).is_err());
    }

    #[kithara::test]
    fn a_gap_in_the_source_prefix_is_not_stored() {
        let rate = hz(48_000);
        let span = seconds(48_000);
        let channels = ChannelLayout::MONO.channels();
        let weighted = WeightedLoudness::new(
            rate,
            ChannelLayout::MONO,
            1,
            span,
            Vec::new(),
            vec![WeightedPower::new(0..span, Some(0.0), channels).expect("window")],
        )
        .expect("weighted");
        let mut coverage = RangeSet::new();
        coverage.insert(1..span);
        let track = TrackAnalysis::builder()
            .token("gap".into())
            .source_sample_rate(rate)
            .extent(span)
            .revision(1)
            .coverage(coverage)
            .weighted_loudness(weighted)
            .build();
        let mut bytes = Vec::new();
        assert!(track.write_to(&mut bytes).is_err());
    }
}
