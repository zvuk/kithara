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
        analysis.validate_archive()?;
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
        use kithara_blob::CoverageWrite;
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
        for id in [0, 10, 255] {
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

    type RawTlv = (u8, String, Vec<u8>);

    fn wrap_kad(body: &[u8]) -> Vec<u8> {
        let mut framed = Vec::new();
        write_frame(&mut framed, *b"KAD\0", body).unwrap();
        framed
    }

    fn append_tlv(body: &mut Vec<u8>, id: u8, tag: &str, payload: &[u8]) {
        let mut writer = Writer::new(body);
        writer.write_u8(id);
        writer.write_str(tag).unwrap();
        writer.write_u32(u32::try_from(payload.len()).unwrap());
        writer.write_bytes(payload);
    }

    fn evidence_ranges(doc: &TrackAnalysis) -> Option<&[Range<i64>]> {
        doc.beat()
            .and_then(BeatSnapshot::evidence)
            .map(crate::artifact::BeatEvidence::extrapolated)
    }

    fn encode_evidence(ranges: &[Range<i64>]) -> Vec<u8> {
        let mut payload = vec![
            consts::BEAT_EVIDENCE_VERSION_V2,
            consts::BEAT_EVIDENCE_FLAG_EXTRAPOLATED,
        ];
        let mut w = Writer::new(&mut payload);
        w.write_varint(u64::try_from(ranges.len()).unwrap());
        for range in ranges {
            let raw = u64::from_le_bytes(range.start.to_le_bytes());
            let zz = if range.start >= 0 {
                raw << 1
            } else {
                ((!raw) << 1) | 1
            };
            w.write_varint(zz);
            w.write_varint(range.start.abs_diff(range.end));
        }
        payload
    }

    fn rebuild_tlvs<'a>(
        header: &[u8],
        tlvs: impl IntoIterator<Item = (u8, &'a str, &'a [u8])>,
    ) -> Vec<u8> {
        let mut body = header.to_vec();
        for (id, tag, data) in tlvs {
            append_tlv(&mut body, id, tag, data);
        }
        body
    }

    fn kad_body(doc: &TrackAnalysis) -> Vec<u8> {
        read_frame(&encode(doc), *b"KAD\0").unwrap()
    }

    fn assert_corrupt_with_tlv(base: &[u8], id: u8, tag: &str, payload: &[u8]) {
        let body = rebuild_tlvs(base, [(id, tag, payload)]);
        assert!(matches!(decode(&wrap_kad(&body)), Err(BlobError::Corrupt)));
    }

    fn assert_ok_evidence(base: &[u8], range: Range<i64>) {
        let ok = std::slice::from_ref(&range);
        let payload = encode_evidence(ok);
        let body = rebuild_tlvs(base, [(9, consts::BEAT_TAG, payload.as_slice())]);
        assert_eq!(
            evidence_ranges(&decode(&wrap_kad(&body)).unwrap()),
            Some(ok)
        );
    }

    fn assert_bad_evidence(base: &[u8], ranges: &[Range<i64>]) {
        assert_corrupt_with_tlv(base, 9, consts::BEAT_TAG, &encode_evidence(ranges));
    }

    fn split_kad_tlvs(body: &[u8]) -> (usize, Vec<RawTlv>) {
        let mut r = Reader::new(body);
        let tok_len = usize::try_from(r.read_varint().unwrap()).unwrap();
        let _ = r.read_slice(tok_len).unwrap();
        let _ = r.read_u32().unwrap();
        if r.read_bool().unwrap() {
            let _ = r.read_u64().unwrap();
            let _ = r.read_u32().unwrap();
        }
        if r.read_bool().unwrap() {
            let _ = r.read_varint().unwrap();
        }
        let _ = r.read_varint().unwrap();
        let _ = r.read_bool().unwrap();
        let _ = read_ranges(&mut r).unwrap();
        let header_len = body.len() - r.remaining();
        let mut tlvs: Vec<RawTlv> = Vec::new();
        while r.remaining() > 0 {
            let id = r.read_u8().unwrap();
            let tag = r.read_str().unwrap();
            let len = usize::try_from(r.read_u32().unwrap()).unwrap();
            let data = r.read_slice(len).unwrap().to_vec();
            tlvs.push((id, tag, data));
        }
        (header_len, tlvs)
    }

    fn extrapolated_beat_doc() -> TrackAnalysis {
        TrackAnalysis::builder()
            .token(consts::TRACK_TOKEN.into())
            .revision(1)
            .source_sample_rate(rate())
            .media_origin(Duration::ZERO)
            .extent(80 * consts::PERIOD_44_1)
            .coverage(std::iter::once(0..80 * consts::PERIOD_44_1).collect())
            .fingerprint(active())
            .beat(BeatSnapshot::new(
                BeatArtifact::new(
                    consts::BPM,
                    (32..64)
                        .map(|i| (i * consts::PERIOD_44_1, Some(0.9)))
                        .collect(),
                    (32..64)
                        .step_by(4)
                        .map(|i| (i * consts::PERIOD_44_1, Some(0.9)))
                        .collect(),
                ),
                BeatState::Final,
                Vec::new(),
            ))
            .build()
    }

    #[kithara::test]
    fn evidence_tlv_rejects_empty_orphan_duplicate_tag_mismatch_and_malformed() {
        let no_beat_body = kad_body(&analysis(None, None, 0));
        assert_corrupt_with_tlv(&no_beat_body, 9, consts::BEAT_TAG, &[]);

        // Valid payload [count=1, zigzag(-4)=7, len=4].
        let valid_payload = encode_evidence(std::slice::from_ref(&(-4..0)));
        assert_corrupt_with_tlv(&no_beat_body, 9, consts::BEAT_TAG, &valid_payload);

        // Build doc with beat 0x07 and recheck mismatch, duplicate, reorder, malformed.
        let beat_doc = extrapolated_beat_doc();
        let encoded_with_evidence = encode(&beat_doc);
        let decoded = decode(&encoded_with_evidence).unwrap();
        assert_eq!(evidence_ranges(&decoded), Some(&[-32..0, 32..48][..]));
        assert_eq!(
            crate::BeatGridModel::try_from(&decoded).unwrap(),
            *decoded.grid().unwrap()
        );

        // Section order independence: 0x09 before 0x07 decodes identically,
        // tag mismatch across reordered 0x09 -> 0x07 fails, and out-of-range
        // ordinals relative to grid 0x01 are rejected.
        let beat_only_body = kad_body(&analysis(
            Some(steady_grid()),
            None,
            32 * consts::PERIOD_44_1,
        ));
        assert_corrupt_with_tlv(&beat_only_body, 9, consts::BEAT_TAG, &valid_payload);

        let encoded_body = read_frame(&encoded_with_evidence, *b"KAD\0").unwrap();
        let (header_len, tlvs) = split_kad_tlvs(&encoded_body);
        let reversed_body = rebuild_tlvs(
            &encoded_body[..header_len],
            tlvs.iter()
                .rev()
                .map(|(id, tag, data)| (*id, tag.as_str(), data.as_slice())),
        );
        let reversed_decoded = decode(&wrap_kad(&reversed_body)).unwrap();
        assert_eq!(reversed_decoded.grid(), decoded.grid());
        assert_eq!(
            evidence_ranges(&reversed_decoded),
            Some(&[-32..0, 32..48][..])
        );
        let reversed_tag_mismatch = rebuild_tlvs(
            &encoded_body[..header_len],
            tlvs.iter().rev().map(|(id, tag, data)| {
                let used = if *id == 9 { "wrong-tag" } else { tag.as_str() };
                (*id, used, data.as_slice())
            }),
        );
        assert!(matches!(
            decode(&wrap_kad(&reversed_tag_mismatch)),
            Err(BlobError::Corrupt)
        ));

        let base_body = kad_body(&analysis(Some(steady_grid()), None, 0));
        assert_corrupt_with_tlv(&base_body, 9, "other-beat-tag", &valid_payload);

        // Malformed payloads: legacy unversioned, zero/reserved flags, len=0, unsorted/overlapping, trailing byte, truncated varint.
        let (v2, f_ext) = (
            consts::BEAT_EVIDENCE_VERSION_V2,
            consts::BEAT_EVIDENCE_FLAG_EXTRAPOLATED,
        );
        for bad_payload in [
            vec![1, 0, 2],
            vec![v2, 0],
            vec![v2, 0x80],
            vec![v2, f_ext, 1, 0, 0],
            vec![v2, f_ext, 2, 0, 4, 4, 2],
            vec![v2, f_ext, 2, 0, 4, 8, 2],
            vec![v2, f_ext, 1, 0, 2, 0x99],
            vec![v2, f_ext, 1, 7, u8::MAX],
        ] {
            assert_corrupt_with_tlv(&base_body, 9, consts::BEAT_TAG, &bad_payload);
        }

        // Duplicate 0x09 rejected.
        assert_corrupt_with_tlv(&encoded_body, 9, consts::BEAT_TAG, &valid_payload);
    }

    #[kithara::test]
    fn evidence_tlv_rejects_interior_sparse_full_and_gridless_ranges() {
        let p = consts::PERIOD_44_1;
        let base_body = kad_body(&analysis(Some(steady_grid()), None, 8 * p));
        for bad in [
            std::slice::from_ref(&(2..5)),
            std::slice::from_ref(&(0..8)),
            &[0..1, 3..4, 7..8],
        ] {
            assert_bad_evidence(&base_body, bad);
        }

        let sparse_beats = [0u64, 1, 60, 61].map(|b| (b * p, Some(0.9))).to_vec();
        let sparse_doc = analysis(
            Some(BeatArtifact::new(consts::BPM, sparse_beats, Vec::new())),
            None,
            62 * p,
        );
        assert!(sparse_doc.beat().unwrap().evidence().is_none());
        let sparse_body = kad_body(&sparse_doc);
        for bad in [std::slice::from_ref(&(0..4)), &[0..2, 60..62]] {
            assert_bad_evidence(&sparse_body, bad);
        }
        assert_ok_evidence(&sparse_body, 0..2);

        let ev_body = kad_body(&extrapolated_beat_doc());
        let (header_len, tlvs) = split_kad_tlvs(&ev_body);
        let gridless = rebuild_tlvs(
            &ev_body[..header_len],
            tlvs.iter()
                .filter(|(id, _, _)| *id != 1)
                .map(|(id, tag, data)| (*id, tag.as_str(), data.as_slice())),
        );
        assert!(matches!(
            decode(&wrap_kad(&gridless)),
            Err(BlobError::Corrupt)
        ));
    }

    #[kithara::test]
    fn evidence_tlv_enforces_extrapolation_horizon_on_both_edges() {
        let p = consts::PERIOD_44_1;
        let beats: Vec<_> = (0..64u64).map(|i| (i * p, Some(0.9))).collect();
        let doc = analysis(
            Some(BeatArtifact::new(consts::BPM, beats, Vec::new())),
            None,
            64 * p,
        );
        assert_eq!(doc.grid().unwrap().as_raw().beats.len(), 64);
        assert!(doc.beat().unwrap().evidence().is_none());
        let body = kad_body(&doc);
        for ok in [0..32, 32..64] {
            assert_ok_evidence(&body, ok);
        }
        for bad in [0..33, 31..64] {
            assert_bad_evidence(&body, std::slice::from_ref(&bad));
        }
    }

    fn encode_witness_tlv(
        ranges: &[Range<i64>],
        obs: Option<&crate::PercussionObservations>,
        witness: Option<&crate::PeriodWitness>,
    ) -> Vec<u8> {
        let (v2, f_ext, f_obs, f_wit) = (
            consts::BEAT_EVIDENCE_VERSION_V2,
            consts::BEAT_EVIDENCE_FLAG_EXTRAPOLATED,
            consts::BEAT_EVIDENCE_FLAG_OBSERVATIONS,
            consts::BEAT_EVIDENCE_FLAG_PERIOD_WITNESS,
        );
        let flags = (u8::from(!ranges.is_empty()) * f_ext)
            | (u8::from(obs.is_some()) * f_obs)
            | (u8::from(witness.is_some()) * f_wit);
        let mut out = vec![v2, flags];
        let mut w = Writer::new(&mut out);
        if !ranges.is_empty() {
            w.write_varint(u64::try_from(ranges.len()).expect("len"));
            for range in ranges {
                let raw = u64::from_le_bytes(range.start.to_le_bytes());
                let zz = if range.start >= 0 {
                    raw << 1
                } else {
                    ((!raw) << 1) | 1
                };
                w.write_varint(zz);
                w.write_varint(range.start.abs_diff(range.end));
            }
        }
        if let Some(obs) = obs {
            w.write_bool(obs.is_available());
            w.write_varint(obs.observed_frames());
            w.write_varint(u64::try_from(obs.events().len()).expect("events len"));
            let mut prev = 0_u64;
            for ev in obs.events() {
                w.write_varint(ev.frame() - prev);
                prev = ev.frame();
                let [k, s, a] = ev.raw_voices();
                let mask = (u8::from(k > 0) * consts::PERCUSSION_VOICE_KICK)
                    | (u8::from(s > 0) * consts::PERCUSSION_VOICE_SNARE)
                    | (u8::from(a > 0) * consts::PERCUSSION_VOICE_ACCENT);
                w.write_u8(mask);
                for v in [k, s, a] {
                    if v > 0 {
                        w.write_u16(v);
                    }
                }
            }
        }
        if let Some(wit) = witness {
            w.write_f64(wit.period_seconds());
            w.write_f32(wit.coherence());
            w.write_f32(wit.spread_seconds());
            w.write_u8(wit.harmonic());
        }
        out
    }

    fn encode_grid_tlv(grid: &crate::BeatGridModel) -> Vec<u8> {
        let mut out = vec![0_u8];
        serde_json::to_writer(&mut out, grid).expect("serialize grid");
        out
    }

    fn strip_tlv_9(body: &[u8]) -> Vec<u8> {
        let (header_len, tlvs) = split_kad_tlvs(body);
        rebuild_tlvs(
            &body[..header_len],
            tlvs.iter()
                .filter(|(id, _, _)| *id != 9)
                .map(|(id, tag, data)| (*id, tag.as_str(), data.as_slice())),
        )
    }

    fn replace_grid_and_evidence(body: &[u8], grid_bytes: &[u8], ev_bytes: &[u8]) -> Vec<u8> {
        let (header_len, tlvs) = split_kad_tlvs(body);
        rebuild_tlvs(
            &body[..header_len],
            tlvs.iter().map(|(id, tag, data)| {
                let bytes = match *id {
                    1 => grid_bytes,
                    9 => ev_bytes,
                    _ => data.as_slice(),
                };
                (*id, tag.as_str(), bytes)
            }),
        )
    }

    fn confirmed_extrapolated_doc() -> TrackAnalysis {
        confirmed_extrapolated_doc_with_jitter(0.0)
    }

    fn confirmed_extrapolated_doc_with_jitter(jitter_seconds: f64) -> TrackAnalysis {
        use crate::{PercussionEvent, PercussionObservations};
        let extent = 96 * consts::PERIOD_44_1;
        let rate_f = f64::from(rate().get());
        let events: Vec<_> = (0_u32..64)
            .map(|i| {
                let jitter = if i % 2 == 0 {
                    jitter_seconds
                } else {
                    -jitter_seconds
                };
                let t = f64::from(i).mul_add(0.4995, 8.0) + jitter;
                let frame =
                    num_traits::ToPrimitive::to_u64(&(t * rate_f).round()).expect("valid frame");
                PercussionEvent::from_raw(frame, [32_000, 0, 0])
            })
            .collect();
        let mut snap = BeatSnapshot::new(
            BeatArtifact::new(
                consts::BPM,
                (16..80)
                    .map(|i| (i * consts::PERIOD_44_1, Some(0.95)))
                    .collect(),
                (16..80)
                    .step_by(4)
                    .map(|i| (i * consts::PERIOD_44_1, Some(0.95)))
                    .collect(),
            ),
            BeatState::Final,
            Vec::new(),
        );
        snap.set_observations(Some(PercussionObservations::new(events, extent, true)));
        TrackAnalysis::builder()
            .token(consts::TRACK_TOKEN.into())
            .revision(1)
            .source_sample_rate(rate())
            .media_origin(Duration::ZERO)
            .extent(extent)
            .coverage(std::iter::once(0..extent).collect())
            .fingerprint(active())
            .beat(snap)
            .build()
    }

    #[kithara::test]
    fn evidence_tlv_round_trips_observations_without_grid_and_validates_witness() {
        use crate::{BeatGridModel, PercussionEvent, PercussionObservations, PeriodWitness};
        let (v2, f_obs) = (
            consts::BEAT_EVIDENCE_VERSION_V2,
            consts::BEAT_EVIDENCE_FLAG_OBSERVATIONS,
        );
        let obs_only_doc = |obs: &PercussionObservations| {
            let mut snap = BeatSnapshot::new(
                BeatArtifact::new(0.0, Vec::new(), Vec::new()),
                BeatState::Final,
                Vec::new(),
            );
            snap.set_observations(Some(obs.clone()));
            TrackAnalysis::builder()
                .token("obs-only".into())
                .revision(1)
                .source_sample_rate(rate())
                .fingerprint(
                    AnalysisFingerprint::builder()
                        .beat(consts::BEAT_TAG)
                        .build(),
                )
                .beat(snap)
                .build()
        };
        let obs = PercussionObservations::new(
            vec![
                PercussionEvent::from_raw(100, [1_000, 0, 500]),
                PercussionEvent::from_raw(200, [0, 2_000, 0]),
            ],
            4_000,
            true,
        );
        let doc = obs_only_doc(&obs);
        for candidate in [
            obs.clone(),
            PercussionObservations::new(Vec::new(), 4_000, false),
            PercussionObservations::new(Vec::new(), 4_000, true),
        ] {
            let o_doc = obs_only_doc(&candidate);
            assert!(o_doc.grid().is_none());
            let decoded = decode(&encode(&o_doc)).expect("observation-only doc decodes");
            assert!(decoded.grid().is_none());
            assert_eq!(
                decoded.beat().and_then(BeatSnapshot::observations),
                Some(&candidate)
            );
        }

        let base = kad_body(&analysis(
            Some(steady_grid()),
            None,
            8 * consts::PERIOD_44_1,
        ));
        for bad in [
            vec![v2, f_obs, 1, 10, 1, 5, 0],
            vec![v2, f_obs, 1, 10, 1, 5, 1, 0, 0],
            vec![v2, f_obs, 0, 10, 1, 5, 1, 1, 0],
            vec![v2, f_obs, 1, 10, 2, 5, 1, 1, 0, 0, 1, 1, 0],
            vec![v2, f_obs, 1, 0, 1, 0, 1, 1, 0],
            vec![v2, f_obs, 1, 10, 1, 10, 1, 1, 0],
            vec![v2, f_obs, 1, 10, 1, 100, 1, 1, 0],
        ] {
            assert_corrupt_with_tlv(&base, 9, consts::BEAT_TAG, &bad);
        }

        let confirmed = confirmed_extrapolated_doc();
        let confirmed_witness = *confirmed
            .beat()
            .and_then(BeatSnapshot::period_witness)
            .expect("live period witness confirmed");
        let confirmed_obs = confirmed
            .beat()
            .and_then(BeatSnapshot::observations)
            .expect("observations present");
        let confirmed_ranges = evidence_ranges(&confirmed).expect("extrapolated ranges");
        assert!(!confirmed_ranges.is_empty());

        let encoded = encode(&confirmed);
        let decoded = decode(&encoded).expect("confirmed snapshot decodes");
        assert_eq!(decoded.grid(), confirmed.grid());
        assert_eq!(evidence_ranges(&decoded), Some(confirmed_ranges));
        assert_eq!(
            decoded.beat().and_then(BeatSnapshot::observations),
            Some(confirmed_obs)
        );
        assert_eq!(
            decoded.beat().and_then(BeatSnapshot::period_witness),
            Some(&confirmed_witness)
        );
        assert_eq!(
            BeatGridModel::try_from(&decoded).expect("reproject"),
            *decoded.grid().expect("grid")
        );

        let confirmed_body = kad_body(&confirmed);
        let (conf_header_len, conf_tlvs) = split_kad_tlvs(&confirmed_body);
        let rev_body = rebuild_tlvs(
            &confirmed_body[..conf_header_len],
            conf_tlvs
                .iter()
                .rev()
                .map(|(id, tag, data)| (*id, tag.as_str(), data.as_slice())),
        );
        let rev_doc = decode(&wrap_kad(&rev_body)).expect("reversed confirmed TLV decodes");
        assert_eq!(rev_doc.grid(), confirmed.grid());
        assert_eq!(evidence_ranges(&rev_doc), Some(confirmed_ranges));
        assert_eq!(
            rev_doc.beat().and_then(BeatSnapshot::observations),
            Some(confirmed_obs)
        );
        assert_eq!(
            rev_doc.beat().and_then(BeatSnapshot::period_witness),
            Some(&confirmed_witness)
        );
        assert_eq!(
            BeatGridModel::try_from(&rev_doc).expect("reproject reversed"),
            *rev_doc.grid().expect("grid")
        );

        let confirmed_without_9 = strip_tlv_9(&confirmed_body);
        let kicks = |n: u64| {
            PercussionObservations::new(
                (1..=n)
                    .map(|i| PercussionEvent::from_raw(i * 100, [1_000, 0, 0]))
                    .collect(),
                4_000,
                true,
            )
        };
        let accents_12 = PercussionObservations::new(
            (1..=12)
                .map(|i| PercussionEvent::from_raw(i * 100, [0, 0, 1_000]))
                .collect(),
            4_000,
            true,
        );
        let obs_unavail = PercussionObservations::new(Vec::new(), 4_000, false);
        let obs_empty = PercussionObservations::new(Vec::new(), 4_000, true);
        let kicks_11 = kicks(11);
        let kicks_16 = kicks(16);
        let central_only_obs = PercussionObservations::new(
            confirmed_obs.events()[24..40].to_vec(),
            confirmed_obs.observed_frames(),
            true,
        );
        let rate_f = f64::from(rate().get());
        let conflicting_obs = PercussionObservations::new(
            (0_u32..64)
                .map(|i| {
                    let jitter = if i % 2 == 0 { 0.11 } else { -0.11 };
                    let t = f64::from(i).mul_add(0.4995, 8.0) + jitter;
                    let frame =
                        num_traits::ToPrimitive::to_u64(&(t * rate_f).round()).expect("frame");
                    PercussionEvent::from_raw(frame, [32_000, 0, 0])
                })
                .collect(),
            confirmed_obs.observed_frames(),
            true,
        );
        let witness_120 = PeriodWitness::try_new(0.5, 0.95, 0.002, 1).expect("valid 120 witness");

        for bad_obs in [
            None,
            Some(&obs_unavail),
            Some(&obs_empty),
            Some(&kicks_11),
            Some(&accents_12),
        ] {
            let payload = encode_witness_tlv(&[], bad_obs, Some(&confirmed_witness));
            assert_corrupt_with_tlv(&confirmed_without_9, 9, consts::BEAT_TAG, &payload);
        }
        for unsupported_obs in [
            Some(&kicks_16),
            Some(&central_only_obs),
            Some(&conflicting_obs),
        ] {
            let payload =
                encode_witness_tlv(confirmed_ranges, unsupported_obs, Some(&confirmed_witness));
            assert_corrupt_with_tlv(&confirmed_without_9, 9, consts::BEAT_TAG, &payload);
        }
        assert_corrupt_with_tlv(
            &base,
            9,
            consts::BEAT_TAG,
            &encode_witness_tlv(&[], None, Some(&witness_120)),
        );
        assert_corrupt_with_tlv(
            &base,
            9,
            consts::BEAT_TAG,
            &encode_witness_tlv(&[], Some(&kicks_16), Some(&witness_120)),
        );
        let ext_doc = extrapolated_beat_doc();
        let ext_ranges = evidence_ranges(&ext_doc).expect("ext ranges");
        let ext_without_9 = strip_tlv_9(&kad_body(&ext_doc));
        assert_corrupt_with_tlv(
            &ext_without_9,
            9,
            consts::BEAT_TAG,
            &encode_witness_tlv(ext_ranges, Some(&kicks_16), Some(&witness_120)),
        );
        let mut bad_h = encode_witness_tlv(
            confirmed_ranges,
            Some(confirmed_obs),
            Some(&confirmed_witness),
        );
        *bad_h.last_mut().expect("harmonic byte") = 5;
        assert_corrupt_with_tlv(&confirmed_without_9, 9, consts::BEAT_TAG, &bad_h);
        let obs_only_without_9 = strip_tlv_9(&kad_body(&doc));
        assert_corrupt_with_tlv(
            &obs_only_without_9,
            9,
            consts::BEAT_TAG,
            &encode_witness_tlv(&[], Some(&kicks_16), Some(&witness_120)),
        );
        for bad_period in [1.0, 0.501] {
            let bad_witness =
                PeriodWitness::try_new(bad_period, 0.95, 0.002, 1).expect("valid witness fields");
            assert_corrupt_with_tlv(
                &confirmed_without_9,
                9,
                consts::BEAT_TAG,
                &encode_witness_tlv(confirmed_ranges, Some(confirmed_obs), Some(&bad_witness)),
            );
        }

        let exact_120_obs = PercussionObservations::new(
            (16..80)
                .map(|i| PercussionEvent::from_raw(i * consts::PERIOD_44_1, [32_000, 0, 0]))
                .collect(),
            confirmed_obs.observed_frames(),
            true,
        );
        let mut half_raw = confirmed.grid().expect("grid").as_raw().clone();
        half_raw.bpm = 60.0;
        let half_grid = BeatGridModel::try_from(half_raw).expect("valid half bpm grid");
        let half_witness = PeriodWitness::try_new(1.0, 0.95, 0.002, 2).expect("valid half witness");
        let half_body = replace_grid_and_evidence(
            &confirmed_body,
            &encode_grid_tlv(&half_grid),
            &encode_witness_tlv(confirmed_ranges, Some(&exact_120_obs), Some(&half_witness)),
        );
        assert!(matches!(
            decode(&wrap_kad(&half_body)),
            Err(BlobError::Corrupt)
        ));

        let mut double_raw = confirmed.grid().expect("grid").as_raw().clone();
        double_raw.bpm = 240.0;
        double_raw.meter = None;
        double_raw.beats = (0_i64..64)
            .map(|i| kithara_beat::GridBeat {
                ordinal: i,
                at: num_traits::ToPrimitive::to_f64(&i)
                    .expect("ord")
                    .mul_add(0.25, 8.0),
            })
            .collect();
        let double_grid = BeatGridModel::try_from(double_raw).expect("valid double bpm grid");
        let double_witness =
            PeriodWitness::try_new(0.25, 0.95, 0.002, 1).expect("valid double witness");
        let double_body = replace_grid_and_evidence(
            &confirmed_body,
            &encode_grid_tlv(&double_grid),
            &encode_witness_tlv(&[], Some(&exact_120_obs), Some(&double_witness)),
        );
        assert!(matches!(
            decode(&wrap_kad(&double_body)),
            Err(BlobError::Corrupt)
        ));

        let mut max_raw = confirmed.grid().expect("grid").as_raw().clone();
        max_raw.meter = None;
        max_raw.beats = max_raw
            .beats
            .into_iter()
            .filter(|b| (0..64).contains(&b.ordinal))
            .enumerate()
            .map(|(idx, mut beat)| {
                beat.ordinal = (i64::MAX - 63) + i64::try_from(idx).expect("idx");
                beat
            })
            .collect();
        let max_grid = BeatGridModel::try_from(max_raw).expect("valid max-ordinal grid");
        let max_body = replace_grid_and_evidence(
            &confirmed_body,
            &encode_grid_tlv(&max_grid),
            &encode_witness_tlv(&[], Some(confirmed_obs), Some(&confirmed_witness)),
        );
        assert!(matches!(
            decode(&wrap_kad(&max_body)),
            Err(BlobError::Corrupt)
        ));
    }

    #[kithara::test]
    fn evidence_tlv_rejects_forged_witness_outside_nn_search_interval() {
        use crate::{BeatGridModel, PercussionEvent, PercussionObservations, PeriodWitness};
        const FORGED_PERIOD: f64 = 0.490;

        let confirmed = confirmed_extrapolated_doc();
        let confirmed_obs = confirmed
            .beat()
            .and_then(BeatSnapshot::observations)
            .expect("observations present");
        let rate_f = f64::from(rate().get());
        let mut forged_raw = confirmed.grid().expect("grid").as_raw().clone();
        forged_raw.bpm = consts::SECONDS_PER_MINUTE / FORGED_PERIOD;
        forged_raw.meter = None;
        forged_raw.beats = (0_i64..64)
            .map(|i| kithara_beat::GridBeat {
                ordinal: i,
                at: num_traits::ToPrimitive::to_f64(&i)
                    .expect("ord")
                    .mul_add(FORGED_PERIOD, 8.0),
            })
            .collect();
        let forged_grid = BeatGridModel::try_from(forged_raw).expect("valid 2% grid");
        let forged_obs = PercussionObservations::new(
            (0_u32..64)
                .map(|i| {
                    let t = f64::from(i).mul_add(FORGED_PERIOD, 8.0);
                    let frame =
                        num_traits::ToPrimitive::to_u64(&(t * rate_f).round()).expect("frame");
                    PercussionEvent::from_raw(frame, [32_000, 0, 0])
                })
                .collect(),
            confirmed_obs.observed_frames(),
            true,
        );
        let forged_witness =
            PeriodWitness::try_new(FORGED_PERIOD, 0.95, 0.002, 1).expect("valid 2% witness");
        let forged_body = replace_grid_and_evidence(
            &kad_body(&confirmed),
            &encode_grid_tlv(&forged_grid),
            &encode_witness_tlv(&[], Some(&forged_obs), Some(&forged_witness)),
        );
        assert!(matches!(
            decode(&wrap_kad(&forged_body)),
            Err(BlobError::Corrupt)
        ));
    }

    #[kithara::test]
    fn evidence_tlv_rejects_forged_witness_quality_metrics() {
        use crate::PeriodWitness;

        let noisy_doc = confirmed_extrapolated_doc_with_jitter(0.004);
        let live_witness = *noisy_doc
            .beat()
            .and_then(BeatSnapshot::period_witness)
            .expect("live period witness confirmed");
        let live_obs = noisy_doc
            .beat()
            .and_then(BeatSnapshot::observations)
            .expect("observations present");
        let live_ranges = evidence_ranges(&noisy_doc).expect("extrapolated ranges");
        assert!(
            live_witness.coherence() < 0.9995,
            "coherence={}",
            live_witness.coherence()
        );
        assert!(
            live_witness.spread_seconds() > 0.003,
            "spread={}",
            live_witness.spread_seconds()
        );
        assert!(decode(&encode(&noisy_doc)).is_ok());

        let forged_witness = PeriodWitness::try_new(
            live_witness.period_seconds(),
            1.0,
            0.0,
            live_witness.harmonic(),
        )
        .expect("valid forged metrics");
        let payload = encode_witness_tlv(live_ranges, Some(live_obs), Some(&forged_witness));
        assert_corrupt_with_tlv(
            &strip_tlv_9(&kad_body(&noisy_doc)),
            9,
            consts::BEAT_TAG,
            &payload,
        );
    }

    #[kithara::test]
    fn evidence_tlv_rejects_excessive_sparse_span_without_unbounded_fit() {
        use crate::{PercussionEvent, PercussionObservations, PeriodWitness};

        let p = consts::PERIOD_44_1;
        let extent = 20_032 * p;
        let beats: Vec<_> = [16_u64, 47, 10_000, 10_031, 19_984, 20_015]
            .into_iter()
            .map(|ord| (ord * p, Some(0.95)))
            .collect();
        let events: Vec<_> = [16_u64..32, 10_000..10_016, 19_984..20_000]
            .into_iter()
            .flatten()
            .map(|ord| PercussionEvent::from_raw(ord * p, [32_000, 0, 0]))
            .collect();
        let obs = PercussionObservations::new(events, extent, true);
        let mut snap = BeatSnapshot::new(
            BeatArtifact::new(consts::BPM, beats, Vec::new()),
            BeatState::Final,
            Vec::new(),
        );
        snap.set_observations(Some(obs.clone()));
        let sparse_doc = TrackAnalysis::builder()
            .token(consts::TRACK_TOKEN.into())
            .revision(1)
            .source_sample_rate(rate())
            .media_origin(Duration::ZERO)
            .extent(extent)
            .coverage(std::iter::once(0..extent).collect())
            .fingerprint(active())
            .beat(snap)
            .build();
        assert!(
            sparse_doc
                .beat()
                .and_then(BeatSnapshot::period_witness)
                .is_none()
        );
        assert!(decode(&encode(&sparse_doc)).is_ok());

        let witness = PeriodWitness::try_new(0.5, 1.0, 0.0, 1).expect("valid witness");
        assert_corrupt_with_tlv(
            &strip_tlv_9(&kad_body(&sparse_doc)),
            9,
            consts::BEAT_TAG,
            &encode_witness_tlv(&[], Some(&obs), Some(&witness)),
        );

        let mut extreme_raw = sparse_doc.grid().expect("grid").as_raw().clone();
        extreme_raw.bpm = witness.bpm();
        extreme_raw.meter = None;
        let extreme_grid = crate::BeatGridModel::try_from(extreme_raw).expect("valid extreme grid");
        let extreme_snap = BeatSnapshot::new(
            BeatArtifact::new(
                consts::BPM,
                vec![
                    (0, Some(0.95)),
                    (10_000_000_000 * u64::from(rate().get()), Some(0.95)),
                ],
                Vec::new(),
            ),
            BeatState::Final,
            Vec::new(),
        );
        let extreme_doc = TrackAnalysis::builder()
            .token(consts::TRACK_TOKEN.into())
            .revision(1)
            .source_sample_rate(rate())
            .media_origin(Duration::ZERO)
            .coverage(std::iter::once(0..extent).collect())
            .fingerprint(active())
            .grid(extreme_grid.clone())
            .beat(extreme_snap)
            .build();
        assert_corrupt_with_tlv(
            &kad_body(&extreme_doc),
            9,
            consts::BEAT_TAG,
            &encode_witness_tlv(&[], Some(&obs), Some(&witness)),
        );
    }

    #[kithara::test]
    fn builder_clears_stale_evidence_on_projection_failure_and_custom_grid() {
        let stale_beat = extrapolated_beat_doc().beat().expect("beat exists").clone();
        assert!(stale_beat.evidence().is_some());
        let cov: RangeSet<u64> = std::iter::once(0..80 * consts::PERIOD_44_1).collect();
        let custom_grid = analysis(Some(steady_grid()), None, 8 * consts::PERIOD_44_1)
            .grid()
            .expect("custom grid")
            .clone();

        for (origin, custom) in [(None, None), (Some(Duration::ZERO), Some(custom_grid))] {
            let built = TrackAnalysis::builder()
                .token(consts::TRACK_TOKEN.into())
                .revision(1)
                .source_sample_rate(rate())
                .maybe_media_origin(origin)
                .extent(80 * consts::PERIOD_44_1)
                .coverage(cov.clone())
                .fingerprint(active())
                .maybe_grid(custom.clone())
                .beat(stale_beat.clone())
                .build();
            assert_eq!(built.grid(), custom.as_ref());
            assert_eq!(built.beat().and_then(BeatSnapshot::evidence), None);
            let back = decode(&encode(&built)).expect("round-trips without stale 0x09");
            assert_eq!(back.grid(), custom.as_ref());
            assert_eq!(back.beat().and_then(BeatSnapshot::evidence), None);
        }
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
