use std::num::{NonZeroU32, NonZeroU64};

use kithara_platform::time::Duration;
#[cfg(feature = "analysis-waveform")]
use kithara_resampler::NoResamplerBackend;
#[cfg(all(feature = "beat-nn", feature = "analysis-waveform"))]
use kithara_resampler::rubato::RubatoBackend;
use kithara_signal::ChannelLayout;
use kithara_test_utils::{bufpool::pools, kithara};
use kithara_waveform::{AnalysisParams, WaveformAnalyzer};
use rangemap::RangeSet;

use super::{AnalysisFile, AnalysisFileError, AnalysisFileSpec, AnalysisFileUpdate};
use crate::{
    AnalysisFingerprint, AnalysisProgress, KeyEstimate, Mode, MusicalKey, PitchClass,
    TrackAnalysis,
    artifact::{LocalPeakRms, LocalPeakRmsBlock},
    blob::Writer,
    progress::AnalysisResume,
};
#[cfg(feature = "analysis-waveform")]
use crate::{AnalyzerBuilder, Bucket, Waveform};

mod consts {
    pub(super) use crate::archive::file::consts::{HEADER_FIELDS_LEN, INDEX_ENTRY_LEN};

    pub(super) const ARCHIVE_EXTENT: u64 = 64;
    pub(super) const ARCHIVE_CHUNK_FRAMES: u64 = 16;
}

fn header_len() -> usize {
    consts::HEADER_FIELDS_LEN
        + 1
        + [fingerprint().beat(), fingerprint().waveform()]
            .into_iter()
            .flatten()
            .map(|tag| 5 + tag.len())
            .sum::<usize>()
}

fn rate(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap_or(NonZeroU32::MIN)
}

fn chunk_frames(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or(NonZeroU64::MIN)
}

fn fingerprint() -> AnalysisFingerprint {
    AnalysisFingerprint::builder()
        .beat("beat:test:v1")
        .waveform("wave:test:v1")
        .build()
}

fn spec() -> AnalysisFileSpec {
    AnalysisFileSpec::new(
        rate(48_000),
        consts::ARCHIVE_EXTENT,
        chunk_frames(consts::ARCHIVE_CHUNK_FRAMES),
        fingerprint(),
    )
    .expect("fixture spec is valid")
}

fn analysis(revision: u64, ranges: &[(u64, u64)], settled: bool) -> TrackAnalysis {
    analysis_with(
        revision,
        rate(48_000),
        Some(consts::ARCHIVE_EXTENT),
        fingerprint(),
        ranges,
        settled,
    )
}

fn analysis_with(
    revision: u64,
    source_sample_rate: NonZeroU32,
    extent: Option<u64>,
    fingerprint: AnalysisFingerprint,
    ranges: &[(u64, u64)],
    settled: bool,
) -> TrackAnalysis {
    let mut coverage = RangeSet::new();
    for &(start, frames) in ranges {
        coverage.insert(start..start + frames);
    }
    TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token("archive:test".into())
        .revision(revision)
        .source_sample_rate(source_sample_rate)
        .maybe_extent(extent)
        .coverage(coverage)
        .fingerprint(fingerprint)
        .settled(settled)
        .maybe_waveform(None)
        .maybe_beat(None)
        .build()
}

fn progress(analysis: TrackAnalysis, chunk_frames: NonZeroU64) -> AnalysisProgress {
    let resume = if analysis.is_settled() {
        None
    } else {
        let waveform = analysis.fingerprint().waveform().map(|_| {
            let analyzer = WaveformAnalyzer::new(
                analysis.source_sample_rate().get(),
                AnalysisParams::default(),
                &pools(),
            )
            .expect("valid archive sample rate");
            let mut out = Vec::new();
            analyzer.write_resume(&mut out);
            out
        });
        let beat = || {
            let mut out = Vec::new();
            let mut writer = Writer::new(&mut out);
            writer.write_bool(false);
            for _ in 0..4 {
                writer.write_len(0);
            }
            writer.write_bool(false);
            out
        };
        let beat = analysis.fingerprint().beat().map(|_| beat());
        Some(AnalysisResume::capture(
            chunk_frames,
            waveform.as_deref(),
            beat.as_deref(),
            None,
            None,
            None,
        ))
    };
    AnalysisProgress::new(analysis, resume)
}

fn default_progress(analysis: TrackAnalysis) -> AnalysisProgress {
    progress(analysis, chunk_frames(consts::ARCHIVE_CHUNK_FRAMES))
}

#[kithara::test]
fn compact_v1_archive_has_dynamic_tags() {
    let progress = default_progress(analysis(1, &[(0, 64)], true));
    let mut bytes = Vec::new();
    apply(
        &mut bytes,
        &AnalysisFile::create(&spec(), &progress).unwrap(),
    );
    assert_eq!(&bytes[..6], b"KAF\0\x01\0");
    assert!(bytes.len() < 3_000);
}

pub(crate) fn apply(bytes: &mut Vec<u8>, update: &AnalysisFileUpdate) {
    if let Some(initial) = update.initial_bytes() {
        assert!(bytes.is_empty(), "only create supplies initial bytes");
        bytes.extend_from_slice(initial);
    }

    let payload = update.payload();
    let payload_start = usize::try_from(payload.offset()).expect("fixture offset fits usize");
    let payload_end = payload_start
        .checked_add(payload.bytes().len())
        .expect("fixture payload end fits usize");
    if payload_end > bytes.len() {
        bytes.resize(payload_end, 0);
    }
    bytes[payload_start..payload_end].copy_from_slice(payload.bytes());

    for patch in update.patches() {
        let start = usize::try_from(patch.offset()).expect("fixture offset fits usize");
        let end = start
            .checked_add(patch.bytes().len())
            .expect("fixture patch end fits usize");
        bytes
            .get_mut(start..end)
            .expect("fixture patch stays inside committed length")
            .copy_from_slice(patch.bytes());
    }

    let final_len = usize::try_from(update.final_len()).expect("fixture length fits usize");
    bytes.truncate(final_len);
    assert_eq!(bytes.len(), final_len);
}

fn create_bytes(analysis: TrackAnalysis) -> Vec<u8> {
    let progress = default_progress(analysis);
    let update = AnalysisFile::create(&spec(), &progress).expect("create succeeds");
    let mut bytes = Vec::new();
    apply(&mut bytes, &update);
    bytes
}

#[kithara::test(native, cfg(all(feature = "beat-nn", feature = "analysis-waveform")))]
fn effective_application_fingerprint_fits_the_compact_header() {
    let fingerprint = AnalyzerBuilder::<RubatoBackend, _>::new(pools())
        .with_beat()
        .with_waveform(NonZeroU32::MIN)
        .fingerprint();
    assert!(
        fingerprint.beat().is_some_and(|value| value.len() <= 64),
        "active tags must remain short and hardware agnostic"
    );
    let snapshot = analysis_with(
        1,
        rate(48_000),
        Some(consts::ARCHIVE_EXTENT),
        fingerprint.clone(),
        &[(0, consts::ARCHIVE_EXTENT)],
        true,
    );
    let spec = AnalysisFileSpec::new(
        rate(48_000),
        consts::ARCHIVE_EXTENT,
        chunk_frames(consts::ARCHIVE_CHUNK_FRAMES),
        fingerprint.clone(),
    )
    .expect("effective application fingerprint fits the header");
    let update = AnalysisFile::create(&spec, &default_progress(snapshot))
        .expect("effective application checkpoint is encoded");
    let mut bytes = Vec::new();
    apply(&mut bytes, &update);

    AnalysisFile::parse(&bytes, &fingerprint).expect("effective application checkpoint restores");
}

#[kithara::test]
fn partial_unsettled_snapshot_round_trips() {
    let bytes = create_bytes(analysis(1, &[(0, consts::ARCHIVE_CHUNK_FRAMES)], false));
    let file = AnalysisFile::parse(&bytes, &fingerprint()).expect("file restores");

    assert_eq!(file.spec().source_sample_rate(), rate(48_000));
    assert_eq!(file.spec().extent(), consts::ARCHIVE_EXTENT);
    assert_eq!(
        file.spec().chunk_frames(),
        chunk_frames(consts::ARCHIVE_CHUNK_FRAMES)
    );
    assert_eq!(file.latest().analysis().revision(), 1);
    assert!(!file.latest().analysis().is_settled());
    assert!(file.latest().is_resumable());
    assert_eq!(
        file.latest()
            .analysis()
            .coverage()
            .iter()
            .collect::<Vec<_>>(),
        [&(0..consts::ARCHIVE_CHUNK_FRAMES)]
    );
    assert_eq!(&bytes[header_len()..header_len() + 4], &[1, 0, 0, 0]);
}

#[kithara::test]
fn unknown_extent_cannot_size_the_fixed_index() {
    let snapshot = analysis_with(1, rate(48_000), None, fingerprint(), &[(0, 16)], false);

    assert!(matches!(
        AnalysisFileSpec::for_analysis(&snapshot, chunk_frames(consts::ARCHIVE_CHUNK_FRAMES)),
        Err(AnalysisFileError::UnknownExtent)
    ));
}

#[kithara::test]
fn restored_layout_exposes_exact_configured_chunk_duration() {
    let extent = 3_072_000;
    let persisted_spec =
        AnalysisFileSpec::new(rate(48_000), extent, chunk_frames(768_000), fingerprint())
            .expect("fixture spec is valid");
    let snapshot = analysis_with(
        1,
        rate(48_000),
        Some(extent),
        fingerprint(),
        &[(0, 768_000)],
        false,
    );
    let progress = progress(snapshot, chunk_frames(768_000));
    let update = AnalysisFile::create(&persisted_spec, &progress).expect("create succeeds");
    let mut bytes = Vec::new();
    apply(&mut bytes, &update);

    let restored = AnalysisFile::parse(&bytes, &fingerprint()).expect("file restores");
    assert!(
        restored
            .spec()
            .matches_chunk_duration(Duration::from_secs(16))
    );
    assert!(
        !restored
            .spec()
            .matches_chunk_duration(Duration::from_secs(8))
    );
}

#[kithara::test]
fn updates_replace_latest_snapshot_and_preserve_completed_index_entries() {
    let first = analysis(1, &[(0, 16), (32, 16)], false);
    let mut bytes = create_bytes(first);
    let first_len = bytes.len();
    let payload_offset = header_len() + 4 * consts::INDEX_ENTRY_LEN;
    let first_entry = bytes[header_len()..header_len() + consts::INDEX_ENTRY_LEN].to_vec();

    let file = AnalysisFile::parse(&bytes, &fingerprint()).expect("first generation restores");
    let second_progress = default_progress(analysis(2, &[(0, 48)], false));
    let second = file
        .update(&second_progress)
        .expect("second generation builds");
    assert!(second.initial_bytes().is_none());
    assert_eq!(
        second.payload().offset(),
        u64::try_from(payload_offset).expect("fixture offset fits u64")
    );
    assert_eq!(
        second.final_len(),
        second.payload().offset()
            + u64::try_from(second.payload().bytes().len()).expect("fixture length fits u64")
    );
    assert!(
        second.final_len() < u64::try_from(first_len).expect("fixture length fits u64"),
        "replacing a smaller latest snapshot truncates stale payload bytes"
    );
    let (header_patch, index_patches) = second
        .patches()
        .split_last()
        .expect("every generation ends with a header patch");
    assert_eq!(header_patch.offset(), 0);
    let index_start = u64::try_from(header_len()).expect("header length fits u64");
    assert!(
        index_patches
            .iter()
            .all(|patch| patch.offset() >= index_start)
    );
    apply(&mut bytes, &second);

    assert_eq!(
        &bytes[header_len()..header_len() + consts::INDEX_ENTRY_LEN],
        first_entry
    );

    let file = AnalysisFile::parse(&bytes, &fingerprint()).expect("second generation restores");
    let first_two_entries =
        bytes[header_len()..header_len() + 2 * consts::INDEX_ENTRY_LEN].to_vec();
    let third_progress = default_progress(analysis(3, &[(0, consts::ARCHIVE_EXTENT)], true));
    let third = file
        .update(&third_progress)
        .expect("third generation builds");
    assert_eq!(third.payload().offset(), second.payload().offset());
    apply(&mut bytes, &third);

    assert_eq!(
        &bytes[header_len()..header_len() + 2 * consts::INDEX_ENTRY_LEN],
        first_two_entries
    );
    let restored = AnalysisFile::parse(&bytes, &fingerprint()).expect("latest generation restores");
    assert_eq!(restored.latest().analysis().revision(), 3);
    assert!(restored.latest().analysis().is_settled());
    assert!(!restored.latest().is_resumable());
    assert_eq!(
        restored
            .latest()
            .analysis()
            .coverage()
            .iter()
            .collect::<Vec<_>>(),
        [&(0..consts::ARCHIVE_EXTENT)]
    );
    assert_eq!(&bytes[header_len()..header_len() + 4], &[1, 1, 1, 1]);
}

#[kithara::test]
fn update_rejects_stale_revision() {
    let bytes = create_bytes(analysis(7, &[(0, 16)], false));
    let file = AnalysisFile::parse(&bytes, &fingerprint()).expect("file restores");

    for incoming in [6, 7] {
        let incoming_progress = default_progress(analysis(incoming, &[(0, 16)], false));
        assert!(matches!(
            file.update(&incoming_progress),
            Err(AnalysisFileError::StaleRevision {
                stored: 7,
                incoming: value,
            }) if value == incoming
        ));
    }
}

#[kithara::test]
fn parse_rejects_fingerprint_axis_extent_and_chunk_drift() {
    const SOURCE_SAMPLE_RATE_FIELD: usize = 20;
    const EXTENT_FIELD: usize = 28;
    const CHUNK_FRAMES_FIELD: usize = 36;

    let bytes = create_bytes(analysis(1, &[(0, 16)], false));
    assert_eq!(
        &bytes[SOURCE_SAMPLE_RATE_FIELD..SOURCE_SAMPLE_RATE_FIELD + 4],
        &48_000_u32.to_le_bytes()
    );
    assert_eq!(
        &bytes[EXTENT_FIELD..EXTENT_FIELD + 8],
        &consts::ARCHIVE_EXTENT.to_le_bytes()
    );
    assert_eq!(
        &bytes[CHUNK_FRAMES_FIELD..CHUNK_FRAMES_FIELD + 8],
        &consts::ARCHIVE_CHUNK_FRAMES.to_le_bytes()
    );
    let other_fingerprint = AnalysisFingerprint::builder()
        .beat("beat:other")
        .waveform("wave:other")
        .build();
    assert!(matches!(
        AnalysisFile::parse(&bytes, &other_fingerprint),
        Err(AnalysisFileError::Config)
    ));

    let mut wrong_axis = bytes.clone();
    wrong_axis[SOURCE_SAMPLE_RATE_FIELD..SOURCE_SAMPLE_RATE_FIELD + 4]
        .copy_from_slice(&44_100_u32.to_le_bytes());
    assert!(matches!(
        AnalysisFile::parse(&wrong_axis, &fingerprint()),
        Err(AnalysisFileError::Corrupt)
    ));

    let mut wrong_extent = bytes.clone();
    wrong_extent[EXTENT_FIELD..EXTENT_FIELD + 8]
        .copy_from_slice(&(consts::ARCHIVE_EXTENT + consts::ARCHIVE_CHUNK_FRAMES).to_le_bytes());
    assert!(matches!(
        AnalysisFile::parse(&wrong_extent, &fingerprint()),
        Err(AnalysisFileError::Corrupt)
    ));

    let mut wrong_chunk_size = bytes.clone();
    wrong_chunk_size[CHUNK_FRAMES_FIELD..CHUNK_FRAMES_FIELD + 8]
        .copy_from_slice(&8_u64.to_le_bytes());
    assert!(matches!(
        AnalysisFile::parse(&wrong_chunk_size, &fingerprint()),
        Err(AnalysisFileError::Corrupt)
    ));
}

#[kithara::test]
fn a_narrowed_pass_reads_back_under_the_full_fingerprint() {
    let full = AnalysisFingerprint::builder()
        .beat("beat:test:v1")
        .waveform("wave:test:v1")
        .key("key:test:v1")
        .build();
    let a_minor = KeyEstimate::new(
        MusicalKey {
            tonic: PitchClass::A,
            mode: Mode::Minor,
        },
        0.9,
    )
    .expect("a fixture strength is in range");
    let stored = |key: &str| {
        let mut coverage = RangeSet::new();
        coverage.insert(0..consts::ARCHIVE_EXTENT);
        let progress = default_progress(
            TrackAnalysis::builder()
                .token("archive:test".into())
                .revision(1)
                .source_sample_rate(rate(48_000))
                .extent(consts::ARCHIVE_EXTENT)
                .coverage(coverage)
                .fingerprint(AnalysisFingerprint::builder().key(key).build())
                .settled(true)
                .key(a_minor)
                .build(),
        );
        let spec = AnalysisFileSpec::for_analysis(
            progress.analysis(),
            chunk_frames(consts::ARCHIVE_CHUNK_FRAMES),
        )
        .expect("the pass knows its extent");
        let mut bytes = Vec::new();
        apply(
            &mut bytes,
            &AnalysisFile::create(&spec, &progress).expect("create succeeds"),
        );
        bytes
    };

    let file = AnalysisFile::parse(&stored("key:test:v1"), &full)
        .expect("a key-only pass is part of what the full configuration produces");
    assert_eq!(file.latest().analysis().key(), Some(a_minor));
    assert!(matches!(
        AnalysisFile::parse(&stored("key:other:v1"), &full),
        Err(AnalysisFileError::Config)
    ));
}

#[kithara::test]
fn update_rejects_axis_extent_and_fingerprint_drift() {
    let bytes = create_bytes(analysis(1, &[(0, 16)], false));
    let file = AnalysisFile::parse(&bytes, &fingerprint()).expect("file restores");
    let wrong_snapshots = [
        analysis_with(
            2,
            rate(44_100),
            Some(consts::ARCHIVE_EXTENT),
            fingerprint(),
            &[(0, 16)],
            false,
        ),
        analysis_with(
            2,
            rate(48_000),
            Some(consts::ARCHIVE_EXTENT + 1),
            fingerprint(),
            &[(0, 16)],
            false,
        ),
        analysis_with(
            2,
            rate(48_000),
            Some(consts::ARCHIVE_EXTENT),
            AnalysisFingerprint::builder()
                .beat("beat:other")
                .waveform("wave:other")
                .build(),
            &[(0, 16)],
            false,
        ),
    ];

    for wrong in &wrong_snapshots {
        let wrong = default_progress(wrong.clone());
        assert!(matches!(
            file.update(&wrong),
            Err(AnalysisFileError::Config)
        ));
    }
}

#[kithara::test]
fn update_rejects_completed_chunk_regression() {
    let bytes = create_bytes(analysis(1, &[(0, 32)], false));
    let file = AnalysisFile::parse(&bytes, &fingerprint()).expect("file restores");

    let regressed = default_progress(analysis(2, &[(16, 32)], false));
    assert!(matches!(
        file.update(&regressed),
        Err(AnalysisFileError::CoverageRegression { chunk: 0 })
    ));
}

#[kithara::test]
fn parser_rejects_truncation_corrupt_offsets_and_index_flags() {
    const PAYLOAD_END_FIELD: usize = 68;
    const LATEST_PAYLOAD_OFFSET_FIELD: usize = 76;
    const HEADER_VERSION: u32 = 1;

    let bytes = create_bytes(analysis(1, &[(0, 16)], false));
    for cut in [
        0,
        16,
        48,
        consts::HEADER_FIELDS_LEN,
        header_len() - 3,
        header_len() - 1,
        bytes.len() - 1,
    ] {
        assert!(
            matches!(
                AnalysisFile::parse(&bytes[..cut], &fingerprint()),
                Err(AnalysisFileError::Corrupt)
            ),
            "cut at {cut}"
        );
    }

    for corrupt_later_field in [false, true] {
        let mut wrong_version = bytes.clone();
        wrong_version[4..6].copy_from_slice(&2u16.to_le_bytes());
        if corrupt_later_field {
            wrong_version[8] = 2;
        }
        assert!(matches!(
            AnalysisFile::parse(&wrong_version, &fingerprint()),
            Err(AnalysisFileError::Version { found, expected })
                if found == HEADER_VERSION + 1 && expected == HEADER_VERSION
        ));
    }

    for (name, range, value) in [
        ("settled byte", 8..9, 2),
        ("reserved flags", 6..8, 2),
        ("geometry padding", 24..28, 1),
        ("zero sample rate", 20..24, 0),
        ("zero chunk size", 36..44, 0),
        ("revision disagreement", 12..20, 0),
        ("settled disagreement", 8..9, 1),
    ] {
        let mut corrupt = bytes.clone();
        corrupt[range].fill(value);
        assert!(
            matches!(
                AnalysisFile::parse(&corrupt, &fingerprint()),
                Err(AnalysisFileError::Corrupt)
            ),
            "{name}"
        );
    }

    let mut corrupt_latest = bytes.clone();
    corrupt_latest[LATEST_PAYLOAD_OFFSET_FIELD..LATEST_PAYLOAD_OFFSET_FIELD + 8]
        .copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(matches!(
        AnalysisFile::parse(&corrupt_latest, &fingerprint()),
        Err(AnalysisFileError::Corrupt)
    ));

    let mut invalid_entry = bytes.clone();
    invalid_entry[header_len()] = 2;
    assert!(matches!(
        AnalysisFile::parse(&invalid_entry, &fingerprint()),
        Err(AnalysisFileError::Corrupt)
    ));

    let mut trailing = bytes.clone();
    trailing.push(0);
    let trailing_len = u64::try_from(trailing.len()).expect("fixture length fits u64");
    trailing[PAYLOAD_END_FIELD..PAYLOAD_END_FIELD + 8].copy_from_slice(&trailing_len.to_le_bytes());
    assert!(matches!(
        AnalysisFile::parse(&trailing, &fingerprint()),
        Err(AnalysisFileError::Corrupt)
    ));
}

#[kithara::test]
fn parser_rejects_index_coverage_disagreement() {
    let mut bytes = create_bytes(analysis(1, &[(0, 16)], false));
    bytes[header_len()..header_len() + consts::INDEX_ENTRY_LEN].fill(0);

    assert!(matches!(
        AnalysisFile::parse(&bytes, &fingerprint()),
        Err(AnalysisFileError::Corrupt)
    ));
}

#[kithara::test(cfg(feature = "analysis-waveform"))]
fn a_stored_waveform_is_served_only_for_its_requested_factor() {
    let fingerprint = |fold| {
        AnalyzerBuilder::<NoResamplerBackend, _>::new(pools())
            .with_waveform(fold)
            .fingerprint()
    };
    let native = fingerprint(NonZeroU32::MIN);
    let folded = fingerprint(NonZeroU32::new(4).unwrap());
    assert_eq!(native.waveform(), Some("wave:fold1:v4"));
    assert_eq!(folded.waveform(), Some("wave:fold4:v4"));
    let waveform = Waveform::try_new(
        vec![Bucket::new([0.5; 4], [0.5; 4])],
        NonZeroU64::new(1024).unwrap(),
    )
    .unwrap();
    let snapshot = TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token("archive:test".into())
        .revision(1)
        .source_sample_rate(rate(48_000))
        .extent(consts::ARCHIVE_EXTENT)
        .fingerprint(native.clone())
        .settled(true)
        .waveform(waveform)
        .build();
    let spec = AnalysisFileSpec::new(
        rate(48_000),
        consts::ARCHIVE_EXTENT,
        chunk_frames(consts::ARCHIVE_CHUNK_FRAMES),
        native.clone(),
    )
    .unwrap();
    let update = AnalysisFile::create(&spec, &default_progress(snapshot)).unwrap();
    let mut bytes = Vec::new();
    apply(&mut bytes, &update);
    let served = AnalysisFile::parse(&bytes, &native).unwrap();
    assert_eq!(served.latest().analysis().waveform().unwrap().len(), 1);
    assert!(matches!(
        AnalysisFile::parse(&bytes, &folded),
        Err(AnalysisFileError::Config)
    ));
}

#[kithara::test]
fn local_peak_rms_archive_round_trips_and_rejects_tag_mismatch() {
    const EXTENT: u64 = 24_000;

    let series = LocalPeakRms::new(
        rate(48_000),
        ChannelLayout::STEREO,
        0,
        EXTENT,
        vec![LocalPeakRmsBlock::new(0..96_000, 0.25, 0.01).expect("first half-second")],
    )
    .expect("series");
    let fingerprint = AnalysisFingerprint::builder()
        .beat("beat:test:v1")
        .waveform("wave:test:v1")
        .local_peak_rms(crate::consts::LOCAL_METHOD)
        .build();
    let mut coverage = RangeSet::new();
    coverage.insert(0..EXTENT);
    let snapshot = TrackAnalysis::builder()
        .token("archive:test".into())
        .revision(1)
        .source_sample_rate(rate(48_000))
        .extent(EXTENT)
        .coverage(coverage)
        .fingerprint(fingerprint.clone())
        .settled(true)
        .local_peak_rms(series)
        .build();
    let spec = AnalysisFileSpec::new(
        rate(48_000),
        EXTENT,
        chunk_frames(consts::ARCHIVE_CHUNK_FRAMES),
        fingerprint.clone(),
    )
    .expect("spec");
    let progress = default_progress(snapshot);
    let mut bytes = Vec::new();
    apply(
        &mut bytes,
        &AnalysisFile::create(&spec, &progress).expect("create"),
    );
    let restored = AnalysisFile::parse(&bytes, &fingerprint).expect("parse");
    assert_eq!(
        restored.latest().analysis().fingerprint().local_peak_rms(),
        Some(crate::consts::LOCAL_METHOD)
    );
    assert_eq!(
        restored
            .latest()
            .analysis()
            .local_peak_rms()
            .expect("series")
            .blocks()[0]
            .peak(),
        0.25
    );

    let other = AnalysisFingerprint::builder()
        .beat("beat:test:v1")
        .waveform("wave:test:v1")
        .local_peak_rms("other-profile:v1")
        .build();
    assert!(matches!(
        AnalysisFile::parse(&bytes, &other),
        Err(AnalysisFileError::Config)
    ));
}
