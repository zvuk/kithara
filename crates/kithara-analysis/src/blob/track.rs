use std::{num::NonZeroU32, ops::Range, str};

use kithara_platform::time::Duration;
use rangemap::RangeSet;

use super::{
    frame::{read_frame, write_frame},
    sections::Sections,
};
use crate::{
    TrackAnalysis,
    blob::{BlobError, Reader, Writer},
};

impl TrackAnalysis {
    /// Append the bounded v1 snapshot document.
    ///
    /// # Errors
    /// Rejects a body exceeding the decoded size ceiling or a length the format cannot hold.
    pub fn write_to(&self, out: &mut Vec<u8>) -> Result<(), BlobError> {
        let mut body = Vec::new();
        let mut writer = Writer::new(&mut body);
        writer.write_varint(self.token().as_str().len() as u64);
        writer.write_bytes(self.token().as_str().as_bytes());
        writer.write_u32(self.source_sample_rate().get());
        writer.write_bool(self.media_origin().is_some());
        if let Some(origin) = self.media_origin() {
            writer.write_u64(origin.as_secs());
            writer.write_u32(origin.subsec_nanos());
        }
        writer.write_bool(self.extent().is_some());
        if let Some(extent) = self.extent() {
            writer.write_varint(extent);
        }
        writer.write_varint(self.revision());
        writer.write_bool(self.is_settled());
        write_ranges(&mut writer, self.coverage().len(), self.coverage().iter());
        Sections::write(&mut body, self)?;
        write_frame(out, *b"KAD\0", &body)
    }
}

impl TryFrom<&[u8]> for TrackAnalysis {
    type Error = BlobError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let body = read_frame(bytes, *b"KAD\0")?;
        let mut reader = Reader::new(&body);
        let token = read_token(&mut reader)?;
        let source_sample_rate = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let media_origin = read_origin(&mut reader)?;
        let extent = reader
            .read_bool()?
            .then(|| reader.read_varint())
            .transpose()?;
        let revision = reader.read_varint()?;
        let settled = reader.read_bool()?;
        let coverage: RangeSet<u64> = read_ranges(&mut reader)?.into_iter().collect();
        let sections = Sections::read(&mut reader, source_sample_rate)?;
        let analysis = Self::builder()
            .token(token.into())
            .revision(revision)
            .source_sample_rate(source_sample_rate)
            .maybe_media_origin(media_origin)
            .maybe_extent(extent)
            .settled(settled)
            .coverage(coverage)
            .fingerprint(sections.fingerprint)
            .maybe_grid(sections.grid)
            .maybe_grid_confidence(sections.confidence)
            .maybe_waveform(sections.waveform)
            .maybe_beat(sections.beat)
            .maybe_key(sections.key)
            .maybe_energy(sections.energy)
            .maybe_loudness(sections.loudness)
            .maybe_weighted_loudness(sections.weighted)
            .maybe_active_bounds(sections.bounds)
            .build_snapshot();
        analysis.validate_metrics()?;
        analysis.validate_weighted()?;
        Ok(analysis)
    }
}

fn read_token<'a>(reader: &mut Reader<'a>) -> Result<&'a str, BlobError> {
    let len = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    str::from_utf8(reader.read_slice(len)?).map_err(|_| BlobError::Corrupt)
}

fn read_origin(reader: &mut Reader<'_>) -> Result<Option<Duration>, BlobError> {
    if !reader.read_bool()? {
        return Ok(None);
    }
    let seconds = reader.read_u64()?;
    let nanos = reader.read_u32()?;
    if nanos >= 1_000_000_000 {
        return Err(BlobError::Corrupt);
    }
    Ok(Some(Duration::new(seconds, nanos)))
}

pub(super) fn write_ranges<'a>(
    writer: &mut Writer<'_>,
    count: usize,
    ranges: impl Iterator<Item = &'a Range<u64>>,
) {
    writer.write_varint(count as u64);
    for range in ranges {
        writer.write_varint(range.start);
        writer.write_varint(range.end.saturating_sub(range.start));
    }
}

pub(super) fn read_ranges(reader: &mut Reader<'_>) -> Result<Vec<Range<u64>>, BlobError> {
    let count = usize::try_from(reader.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count > reader.remaining() / 2 {
        return Err(BlobError::Corrupt);
    }
    let mut ranges: Vec<Range<u64>> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        let start = reader.read_varint()?;
        let end = start
            .checked_add(reader.read_varint()?)
            .ok_or(BlobError::Corrupt)?;
        if start >= end || ranges.last().is_some_and(|previous| previous.end > start) {
            return Err(BlobError::Corrupt);
        }
        ranges.push(start..end);
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use kithara_test_utils::kithara;
    use rangemap::RangeSet;

    use super::*;
    use crate::{
        AnalysisFingerprint, BeatArtifact, BeatSnapshot, BeatState, Bucket, KeyEstimate, Mode,
        MusicalKey, PitchClass, Waveform, artifact::FitRegion, consts,
    };

    fn fingerprint(wave: &str, beat: &str) -> AnalysisFingerprint {
        AnalysisFingerprint::builder()
            .beat(beat)
            .waveform(wave)
            .build()
    }

    fn active() -> AnalysisFingerprint {
        fingerprint("wave:fold1:v3", consts::BEAT_TAG)
    }

    fn rate() -> NonZeroU32 {
        NonZeroU32::new(44_100).expect("fixture rate is non-zero")
    }

    fn wave() -> Waveform {
        Waveform::try_new(vec![Bucket::new([0.5; 4], [0.5; 4])], NonZeroU64::MIN)
            .expect("hand-built buckets are valid")
    }

    fn grid() -> BeatArtifact {
        BeatArtifact::with_regions(
            128.0,
            vec![(0, Some(0.9)), (10_000, Some(0.75)), (20_000, None)],
            vec![(0, Some(0.9)), (40_000, None)],
            vec![FitRegion::new(0, 40_000, 1.01)],
        )
    }

    /// Eight beats half a second apart, so the artifact states a grid.
    fn steady_grid() -> BeatArtifact {
        BeatArtifact::new(
            consts::BPM,
            (0..8)
                .map(|beat| (beat * consts::PERIOD_44_1, Some(0.8)))
                .collect(),
            vec![(0, Some(0.7)), (4 * consts::PERIOD_44_1, Some(0.6))],
        )
    }

    fn a_minor() -> KeyEstimate {
        KeyEstimate::new(
            MusicalKey {
                tonic: PitchClass::A,
                mode: Mode::Minor,
            },
            0.875,
        )
        .expect("a fixture strength is in range")
    }

    fn analysis(
        beat: Option<BeatArtifact>,
        waveform: Option<Waveform>,
        extent: u64,
    ) -> TrackAnalysis {
        let mut coverage = RangeSet::new();
        if extent > 0 {
            coverage.insert(0..extent);
        }
        TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token(consts::TRACK_TOKEN.into())
            .revision(7)
            .source_sample_rate(rate())
            .extent(extent)
            .settled(true)
            .coverage(coverage)
            .fingerprint(active())
            .maybe_waveform(waveform)
            .maybe_beat(beat.map(|grid| {
                BeatSnapshot::new(
                    grid,
                    BeatState::Provisional,
                    vec![Range {
                        start: 100,
                        end: 150,
                    }],
                )
            }))
            .build()
    }

    fn encode(analysis: &TrackAnalysis) -> Vec<u8> {
        let mut bytes = Vec::new();
        analysis.write_to(&mut bytes).expect("encodes");
        bytes
    }

    #[kithara::test]
    fn grid_only_document_preserves_geometry_and_confidence_without_markers() {
        let source = analysis(Some(steady_grid()), None, 8 * consts::PERIOD_44_1);
        let grid = source.grid().unwrap().clone();
        let want = TrackAnalysis::builder()
            .token("compact-grid".into())
            .revision(2)
            .source_sample_rate(rate())
            .grid(grid.clone())
            .grid_confidence(0.875)
            .key(a_minor())
            .fingerprint(active())
            .build();
        let got = decode(&encode(&want)).unwrap();
        assert_eq!(got.grid(), Some(&grid));
        assert_eq!(got.grid_confidence(), Some(0.875));
        assert!(got.beat().is_none());
        assert!(got.waveform().is_none());
        assert_eq!(got.key(), Some(a_minor()));
    }

    #[kithara::test]
    fn sections_preserve_absent_confidence_and_reject_duplicate_ids() {
        let source = analysis(Some(steady_grid()), None, 8 * consts::PERIOD_44_1);
        let want = TrackAnalysis::builder()
            .token("compact-grid".into())
            .revision(2)
            .source_sample_rate(rate())
            .grid(source.grid().unwrap().clone())
            .beat(source.beat().unwrap().clone())
            .fingerprint(active())
            .build();
        assert_eq!(want.grid_confidence(), None);
        let bytes = encode(&want);
        let got = decode(&bytes).unwrap();
        assert_eq!(got.grid_confidence(), None);
        let mut body = read_frame(&bytes, *b"KAD\0").unwrap();
        let mut plain = Vec::new();
        let mut writer = Writer::new(&mut plain);
        writer.write_header(*b"KAD\0", 0);
        writer.write_u32(u32::try_from(body.len()).unwrap());
        writer.write_bytes(&body);
        assert_eq!(decode(&plain).unwrap().grid(), want.grid());
        body.extend([1, 0, 0, 0, 0, 0, 0, 0, 0]);
        let mut duplicate = Vec::new();
        write_frame(&mut duplicate, *b"KAD\0", &body).unwrap();
        assert!(matches!(decode(&duplicate), Err(BlobError::Corrupt)));
    }

    #[kithara::test]
    fn four_minute_48khz_document_is_smaller_and_bit_exact() {
        let waveform = Waveform::try_new(
            (0..180_000)
                .map(|index| {
                    Bucket::from(std::array::from_fn(|band| {
                        u8::try_from((index / 64 + band * 23) % 256).unwrap()
                    }))
                })
                .collect(),
            NonZeroU64::new(64).unwrap(),
        )
        .unwrap();
        let want = TrackAnalysis::builder()
            .token("four-minute".into())
            .revision(1)
            .source_sample_rate(NonZeroU32::new(48_000).unwrap())
            .media_origin(Duration::ZERO)
            .extent(240 * 48_000)
            .coverage(std::iter::once(0..240 * 48_000).collect())
            .settled(true)
            .fingerprint(active())
            .waveform(waveform)
            .beat(BeatSnapshot::new(
                BeatArtifact::new(
                    120.0,
                    (0..480).map(|i| (i * 24_000, Some(0.8))).collect(),
                    (0..120).map(|i| (i * 96_000, Some(0.8))).collect(),
                ),
                BeatState::Final,
                Vec::new(),
            ))
            .key(a_minor())
            .build();
        let bytes = encode(&want);
        let legacy = legacy_v9(&want);
        assert!(bytes.len() * 10 < legacy.len());
        let got = decode(&bytes).unwrap();
        assert_eq!(got.waveform(), want.waveform());
        assert_eq!(got.grid(), want.grid());
        assert_eq!(got.grid_confidence(), want.grid_confidence());
        assert_eq!(
            got.beat().unwrap().artifact(),
            want.beat().unwrap().artifact()
        );
        assert_eq!(got.key(), want.key());
        assert_eq!(got.coverage(), want.coverage());
    }

    /// Test-only writer for the frozen v9 layout, used to measure the same fixture.
    fn legacy_v9(analysis: &TrackAnalysis) -> Vec<u8> {
        use kithara_signal::CoverageWrite;
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        writer.write_u32(0x4b41_0009);
        writer.write_str(analysis.token().as_str()).unwrap();
        writer.write_u32(analysis.source_sample_rate().get());
        writer.write_bool(analysis.media_origin().is_some());
        writer.write_u64(analysis.media_origin().map_or(0, |v| v.as_secs()));
        writer.write_u32(analysis.media_origin().map_or(0, |v| v.subsec_nanos()));
        writer.write_optional_u64(analysis.extent());
        writer.write_u64(analysis.revision());
        writer.write_bool(analysis.is_settled());
        writer.write_coverage(analysis.coverage());
        writer
            .write_str(analysis.fingerprint().waveform().unwrap_or_default())
            .unwrap();
        writer
            .write_section(|out| {
                let waveform = analysis.waveform().unwrap();
                let mut writer = Writer::new(out);
                writer.write_u32(3);
                writer.write_u64(waveform.span_frames().get());
                for bucket in waveform.quantized_buckets() {
                    writer.write_bytes(bucket);
                }
            })
            .unwrap();
        writer
            .write_str(analysis.fingerprint().beat().unwrap_or_default())
            .unwrap();
        writer
            .write_section(|out| {
                let beat = analysis.beat().unwrap().artifact();
                let mut writer = Writer::new(out);
                writer.write_u32(2);
                writer.write_f64(beat.bpm());
                for (frames, confidences) in [
                    (beat.beats(), beat.beat_confidence()),
                    (beat.downbeats(), beat.downbeat_confidence()),
                ] {
                    writer.write_len(frames.len());
                    for (&frame, &confidence) in frames.iter().zip(confidences) {
                        writer.write_u64(frame);
                        writer.write_u32(u32::from(confidence.is_some()));
                        writer.write_f32(confidence.unwrap_or(0.0));
                    }
                }
                writer.write_len(0);
            })
            .unwrap();
        writer.write_bool(true);
        writer.write_len(0);
        writer
            .write_str(analysis.fingerprint().key().unwrap_or_default())
            .unwrap();
        writer
            .write_section(|out| {
                let key = analysis.key().unwrap();
                let mut writer = Writer::new(out);
                writer.write_u8(key.key().tonic.semitone());
                writer.write_bool(key.key().mode == Mode::Minor);
                writer.write_f32(key.strength());
            })
            .unwrap();
        bytes
    }

    #[kithara::test]
    fn compact_v1_magic_refuses_legacy_documents() {
        let bytes = encode(&analysis(None, None, 0));
        assert_eq!(&bytes[..6], b"KAD\0\x01\0");
        for version in 5u32..=9 {
            assert!(matches!(
                decode(&(0x4b41_0000 | version).to_le_bytes()),
                Err(BlobError::Version { .. })
            ));
        }
    }

    fn decode(bytes: &[u8]) -> Result<TrackAnalysis, BlobError> {
        TrackAnalysis::try_from(bytes)
    }

    #[kithara::test]
    fn frozen_v5_v7_and_v8_fixtures_are_refused() {
        for (bytes, version) in [
            (consts::V5_FIXTURE, 0x4b41_0005),
            (consts::V7_FIXTURE, 0x4b41_0007),
            (consts::V8_FIXTURE, 0x4b41_0008),
        ] {
            assert!(matches!(
                decode(bytes),
                Err(BlobError::Version {
                    found,
                    expected: consts::TRACK_ANALYSIS_BYTES_VERSION,
                }) if found == version
            ));
        }
    }

    #[kithara::test]
    fn frozen_v9_fixture_is_refused() {
        assert!(matches!(
            decode(consts::V9_FIXTURE),
            Err(BlobError::Version {
                found: 0x4b41_0009,
                expected: 1
            })
        ));
    }

    /// A reader keeps no analyzer of its own: a density, a beat model and a
    /// key estimator it never ran are read as the writer tagged them.
    #[kithara::test]
    fn a_document_reads_every_artifact_under_the_tag_it_carries() {
        let span = NonZeroU64::new(10 * 441).expect("ten windows span frames");
        let waveform = Waveform::try_new(
            vec![
                Bucket::new([0.25, 0.5, 0.75, 0.5], [0.25, 0.5, 0.75, 0.5]),
                Bucket::new([0.5, 0.25, 0.125, 0.25], [0.5, 0.25, 0.125, 0.25]),
            ],
            span,
        )
        .expect("hand-built buckets are valid");
        let tags = AnalysisFingerprint::builder()
            .waveform("wave:fold10:v2")
            .beat("beat:nn:a-model-no-build-embeds:v1")
            .key("key:another-estimator:v1")
            .build();
        let mut coverage = RangeSet::new();
        coverage.insert(0..8 * consts::PERIOD_44_1);
        let want = TrackAnalysis::builder()
            .media_origin(Duration::new(0, 25_056_689))
            .token(consts::TRACK_TOKEN.into())
            .revision(4)
            .source_sample_rate(rate())
            .extent(8 * consts::PERIOD_44_1)
            .settled(true)
            .coverage(coverage)
            .fingerprint(tags.clone())
            .waveform(waveform.clone())
            .beat(BeatSnapshot::new(
                steady_grid(),
                BeatState::Final,
                Vec::new(),
            ))
            .key(a_minor())
            .build();

        let got = decode(&encode(&want)).expect("a document decodes");

        assert_eq!(got.fingerprint(), &tags);
        assert_eq!(got.source_sample_rate(), want.source_sample_rate());
        assert_eq!(got.media_origin(), want.media_origin());
        assert_eq!(got.extent(), want.extent());
        assert_eq!(got.coverage(), want.coverage());
        assert!(got.is_complete());
        let got_waveform = got.waveform().expect("the waveform is read");
        assert_eq!(got_waveform.span_frames(), span);
        assert_eq!(got_waveform, &waveform);
        assert_eq!(got.beat().map(BeatSnapshot::artifact), Some(&steady_grid()));
        assert_eq!(got.beat().map(BeatSnapshot::state), Some(BeatState::Final));
        assert!(want.grid().is_some(), "the fixture states a grid");
        assert_eq!(got.grid(), want.grid());
        assert_eq!(got.key(), Some(a_minor()));
    }

    #[kithara::test]
    fn a_beat_and_key_document_reads_without_a_waveform() {
        let want = TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token(consts::TRACK_TOKEN.into())
            .revision(2)
            .source_sample_rate(rate())
            .extent(8 * consts::PERIOD_44_1)
            .settled(true)
            .fingerprint(
                AnalysisFingerprint::builder()
                    .beat(consts::BEAT_TAG)
                    .key("key:test:v1")
                    .build(),
            )
            .beat(BeatSnapshot::new(
                steady_grid(),
                BeatState::Final,
                Vec::new(),
            ))
            .key(a_minor())
            .build();

        let got = decode(&encode(&want)).expect("a document decodes");

        assert!(got.waveform().is_none());
        assert_eq!(got.fingerprint().waveform(), None);
        assert!(got.grid().is_some(), "the beat artifact states a grid");
        assert_eq!(got.key(), Some(a_minor()));
    }

    #[kithara::test]
    fn a_settled_document_with_a_coverage_gap_reads_as_incomplete() {
        let mut coverage = RangeSet::new();
        coverage.insert(0..400);
        coverage.insert(600..1_000);
        let want = TrackAnalysis::builder()
            .token(consts::TRACK_TOKEN.into())
            .revision(5)
            .source_sample_rate(rate())
            .extent(1_000)
            .settled(true)
            .coverage(coverage)
            .fingerprint(active())
            .waveform(wave())
            .build();

        let got = decode(&encode(&want)).expect("a document decodes");

        assert!(got.is_settled());
        assert!(!got.is_complete());
        assert_eq!(
            got.missing(),
            vec![Range {
                start: 400,
                end: 600
            }]
        );
        assert_eq!(got.missing(), want.missing());
    }

    #[kithara::test]
    fn a_foreign_version_and_a_truncated_document_are_refused() {
        let bytes = encode(&analysis(Some(grid()), Some(wave()), 1));
        let mut foreign = bytes.clone();
        foreign[..4].copy_from_slice(&(consts::TRACK_ANALYSIS_BYTES_VERSION + 1).to_le_bytes());
        assert!(matches!(
            decode(&foreign),
            Err(BlobError::Version { found, expected })
                if found == consts::TRACK_ANALYSIS_BYTES_VERSION + 1
                    && expected == consts::TRACK_ANALYSIS_BYTES_VERSION
        ));
        for cut in [1, 4, bytes.len() / 2] {
            assert!(
                matches!(decode(&bytes[..bytes.len() - cut]), Err(BlobError::Corrupt)),
                "a document cut {cut} bytes short"
            );
        }
    }

    #[kithara::test]
    fn every_snapshot_field_round_trips() {
        let mut coverage = RangeSet::new();
        coverage.insert(0..400);
        coverage.insert(600..1000);
        let full = TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token(consts::TRACK_TOKEN.into())
            .revision(11)
            .source_sample_rate(rate())
            .extent(1_000)
            .coverage(coverage)
            .fingerprint(active())
            .waveform(wave())
            .beat(BeatSnapshot::new(
                grid(),
                BeatState::Provisional,
                vec![Range {
                    start: 400,
                    end: 600,
                }],
            ))
            .build();
        let mut empty_coverage = RangeSet::new();
        empty_coverage.insert(0..64);
        let empty = TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token("empty-fingerprint".into())
            .revision(1)
            .source_sample_rate(rate())
            .extent(64)
            .coverage(empty_coverage)
            .settled(true)
            .fingerprint(AnalysisFingerprint::default())
            .build();
        for want in [
            full,
            analysis(None, Some(wave()), 0),
            analysis(Some(grid()), None, 0),
            empty,
        ] {
            let got = decode(&encode(&want)).expect("decodes");

            assert_eq!(got.token(), want.token());
            assert_eq!(got.source_sample_rate(), want.source_sample_rate());
            assert_eq!(got.media_origin(), want.media_origin());
            assert_eq!(got.extent(), want.extent());
            assert_eq!(got.source_frames(), want.source_frames());
            assert_eq!(got.coverage(), want.coverage());
            assert_eq!(got.revision(), want.revision());
            assert_eq!(got.is_settled(), want.is_settled());
            assert_eq!(got.fingerprint(), want.fingerprint());
            assert_eq!(got.waveform(), want.waveform());
            assert_eq!(
                got.beat().map(BeatSnapshot::artifact),
                want.beat().map(BeatSnapshot::artifact)
            );
            assert_eq!(
                got.beat().map(BeatSnapshot::state),
                want.beat().map(BeatSnapshot::state)
            );
            assert_eq!(
                got.beat().map(BeatSnapshot::unanalysed),
                want.beat().map(BeatSnapshot::unanalysed)
            );
        }
    }

    #[kithara::test]
    fn rejects_reserved_flags_unknown_sections_and_oversized_claims() {
        let empty = TrackAnalysis::builder()
            .token("".into())
            .revision(0)
            .source_sample_rate(rate())
            .build();
        let bytes = encode(&empty);
        let mut flags = bytes.clone();
        flags[6] = 2;
        assert!(matches!(decode(&flags), Err(BlobError::Corrupt)));
        let mut oversized = bytes.clone();
        oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(decode(&oversized), Err(BlobError::TooLarge)));
        let original = read_frame(&bytes, *b"KAD\0").unwrap();
        for id in [0, 9, 255] {
            let mut body = original.clone();
            body.extend([id, 0, 0, 0, 0, 0, 0, 0, 0]);
            let mut corrupt = Vec::new();
            write_frame(&mut corrupt, *b"KAD\0", &body).unwrap();
            assert!(
                matches!(decode(&corrupt), Err(BlobError::Corrupt)),
                "id {id}"
            );
        }
        let mut body = original;
        body[5] = 2;
        let mut corrupt = Vec::new();
        write_frame(&mut corrupt, *b"KAD\0", &body).unwrap();
        assert!(matches!(decode(&corrupt), Err(BlobError::Corrupt)));
    }

    #[kithara::test]
    fn media_origin_round_trips_without_losing_subsecond_precision() {
        for origin in [
            None,
            Some(Duration::ZERO),
            Some(Duration::new(3, 25_056_689)),
        ] {
            let want = TrackAnalysis::builder()
                .token(consts::TRACK_TOKEN.into())
                .revision(1)
                .source_sample_rate(rate())
                .maybe_media_origin(origin)
                .beat(BeatSnapshot::new(grid(), BeatState::Final, Vec::new()))
                .fingerprint(active())
                .build();
            let back = decode(&encode(&want)).expect("the blob decodes");
            assert_eq!(back.media_origin(), origin);
            assert_eq!(
                back.beat().expect("raw markers survive").artifact(),
                &grid()
            );
        }
    }

    #[kithara::test]
    fn media_origin_rejects_invalid_nanoseconds() {
        let original = encode(&analysis(Some(grid()), None, 0));
        let mut body = read_frame(&original, *b"KAD\0").unwrap();
        let offset = 1 + consts::TRACK_TOKEN.len() + 4 + 1 + 8;
        body[offset..offset + 4].copy_from_slice(&1_000_000_000u32.to_le_bytes());
        let mut bytes = Vec::new();
        write_frame(&mut bytes, *b"KAD\0", &body).unwrap();
        assert!(matches!(decode(&bytes), Err(BlobError::Corrupt)));
    }
}
