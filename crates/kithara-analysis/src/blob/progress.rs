use crate::{
    AnalysisFingerprint, AnalysisProgress, TrackAnalysis,
    blob::{BlobError, Reader, Writer},
    progress::AnalysisResume,
};

impl AnalysisProgress {
    pub(crate) fn write_to(&self, out: &mut Vec<u8>) -> Result<(), BlobError> {
        let mut analysis = Vec::new();
        self.analysis().write_to(&mut analysis)?;

        let mut resume = Vec::new();
        if let Some(state) = self.resume() {
            state.write_to(&mut resume)?;
        }
        let mut writer = Writer::new(out);
        writer.write_header(*b"KAP\0", 0);
        writer.write_len(analysis.len());
        writer.write_bytes(&analysis);
        writer.write_len(resume.len());
        writer.write_bytes(&resume);
        Ok(())
    }
}

impl TryFrom<(&[u8], &AnalysisFingerprint)> for AnalysisProgress {
    type Error = BlobError;

    fn try_from((bytes, fingerprint): (&[u8], &AnalysisFingerprint)) -> Result<Self, Self::Error> {
        let mut reader = Reader::new(bytes);
        reader.read_header(*b"KAP\0", 0)?;
        let analysis = narrow(
            &TrackAnalysis::try_from(reader.read_section()?)?,
            fingerprint,
        )?;
        let resume = match reader.read_section()? {
            [] => None,
            bytes => Some(AnalysisResume::try_from(bytes)?),
        };
        reader.finish()?;
        let progress = Self::new(analysis, resume);
        progress.validate_resume()?;
        Ok(progress)
    }
}

/// Part of a stored snapshot that `active` analyzers still produce. Drops
/// artifacts stored under other tags. Returns a miss if empty, unless neither
/// side names any analyzer.
fn narrow(
    stored: &TrackAnalysis,
    active: &AnalysisFingerprint,
) -> Result<TrackAnalysis, BlobError> {
    let tags = stored.fingerprint();
    let fingerprint = AnalysisFingerprint::builder()
        .maybe_waveform(served(tags.waveform(), active.waveform()))
        .maybe_beat(served(tags.beat(), active.beat()))
        .maybe_key(served(tags.key(), active.key()))
        .maybe_energy(served(tags.energy(), active.energy()))
        .maybe_weighted_loudness(served(tags.weighted_loudness(), active.weighted_loudness()))
        .maybe_local_peak_rms(served(tags.local_peak_rms(), active.local_peak_rms()))
        .maybe_loudness(served(tags.loudness(), active.loudness()))
        .maybe_bounds(served(tags.bounds(), active.bounds()))
        .build();
    let nothing_served = fingerprint == AnalysisFingerprint::default();
    let blank = *tags == AnalysisFingerprint::default()
        && stored.waveform().is_none()
        && stored.beat().is_none()
        && stored.grid().is_none()
        && stored.key().is_none()
        && stored.energy().is_none()
        && stored.loudness().is_none()
        && stored.weighted_loudness().is_none()
        && stored.local_peak_rms().is_none()
        && stored.active_bounds().is_none();
    if nothing_served && !(blank && *active == AnalysisFingerprint::default()) {
        return Err(BlobError::Fingerprint);
    }
    Ok(TrackAnalysis::builder()
        .token(stored.token().clone())
        .revision(stored.revision())
        .source_sample_rate(stored.source_sample_rate())
        .maybe_media_origin(stored.media_origin())
        .maybe_extent(stored.extent())
        .settled(stored.is_settled())
        .coverage(stored.coverage().clone())
        .maybe_waveform(
            stored
                .waveform()
                .filter(|_| fingerprint.waveform().is_some())
                .cloned(),
        )
        .maybe_beat(
            stored
                .beat()
                .filter(|_| fingerprint.beat().is_some())
                .cloned(),
        )
        .maybe_key(stored.key().filter(|_| fingerprint.key().is_some()))
        .maybe_weighted_loudness(
            fingerprint
                .weighted_loudness()
                .and_then(|_| stored.weighted_loudness())
                .cloned(),
        )
        .maybe_local_peak_rms(
            fingerprint
                .local_peak_rms()
                .and_then(|_| stored.local_peak_rms())
                .cloned(),
        )
        .maybe_loudness(
            stored
                .loudness()
                .filter(|_| fingerprint.loudness().is_some()),
        )
        .maybe_active_bounds(
            stored
                .active_bounds()
                .filter(|_| fingerprint.bounds().is_some()),
        )
        .maybe_energy(
            stored
                .energy()
                .filter(|_| fingerprint.energy().is_some())
                .cloned(),
        )
        .maybe_grid(
            stored
                .grid()
                .filter(|_| fingerprint.beat().is_some())
                .cloned(),
        )
        .maybe_grid_confidence(
            stored
                .grid_confidence()
                .filter(|_| fingerprint.beat().is_some()),
        )
        .fingerprint(fingerprint)
        .build_snapshot())
}

/// The stored tag when `active` is the configuration that wrote it.
fn served<'a>(stored: Option<&'a str>, active: Option<&str>) -> Option<&'a str> {
    stored.filter(|tag| active == Some(*tag))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use kithara_key::KeyEstimator;
    use kithara_platform::time::Duration;
    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;
    use rangemap::RangeSet;

    use super::*;
    use crate::{
        AnalysisToken, BeatArtifact, BeatSnapshot, BeatState, Bucket, KeyEstimate, Mode,
        MusicalKey, PitchClass, Waveform,
        artifact::{LocalPeakRms, LocalPeakRmsBlock},
    };

    fn analysis(settled: bool) -> TrackAnalysis {
        TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token(AnalysisToken::from("progress-codec"))
            .revision(7)
            .source_sample_rate(std::num::NonZeroU32::MIN)
            .extent(64)
            .coverage(RangeSet::new())
            .fingerprint(AnalysisFingerprint::default())
            .settled(settled)
            .build()
    }

    fn resumable() -> AnalysisProgress {
        AnalysisProgress::new(
            analysis(false),
            Some(AnalysisResume::capture(
                NonZeroU64::MIN,
                None,
                None,
                None,
                None,
                None,
            )),
        )
    }

    #[kithara::test]
    fn codec_round_trips_settled_and_resumable_progress() {
        for want in [AnalysisProgress::new(analysis(true), None), resumable()] {
            let mut bytes = Vec::new();
            want.write_to(&mut bytes).expect("encodes");
            let got =
                AnalysisProgress::try_from((bytes.as_slice(), &AnalysisFingerprint::default()))
                    .expect("decodes");
            assert_eq!(got.analysis().revision(), want.analysis().revision());
            assert_eq!(got.is_resumable(), want.is_resumable());
            assert_eq!(got.analysis().is_settled(), want.analysis().is_settled());
        }
    }

    #[kithara::test]
    fn v1_progress_and_resume_refuse_legacy_and_reserved_flags() {
        let mut bytes = Vec::new();
        resumable().write_to(&mut bytes).unwrap();
        assert_eq!(&bytes[..6], b"KAP\0\x01\0");
        let mut reader = Reader::new(&bytes);
        reader.read_header(*b"KAP\0", 0).unwrap();
        reader.read_section().unwrap();
        let resume = reader.read_section().unwrap();
        assert_eq!(&resume[..6], b"KAR\0\x01\0");
        let mut reserved = resume.to_vec();
        reserved[6] = 2;
        assert!(matches!(
            AnalysisResume::try_from(reserved.as_slice()),
            Err(BlobError::Corrupt)
        ));
        let mut oversized = resume.to_vec();
        oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            AnalysisResume::try_from(oversized.as_slice()),
            Err(BlobError::TooLarge)
        ));
        assert!(matches!(
            AnalysisResume::try_from(0x4b41_5205u32.to_le_bytes().as_slice()),
            Err(BlobError::Version {
                found: 0x4b41_5205,
                expected: 1
            })
        ));
        bytes[6] = 1;
        assert!(matches!(
            AnalysisProgress::try_from((bytes.as_slice(), &AnalysisFingerprint::default())),
            Err(BlobError::Corrupt)
        ));
        assert!(matches!(
            AnalysisProgress::try_from((
                0x4b41_5001u32.to_le_bytes().as_slice(),
                &AnalysisFingerprint::default()
            )),
            Err(BlobError::Version {
                found: 0x4b41_5001,
                expected: 1
            })
        ));
    }

    #[kithara::test]
    fn codec_rejects_wrong_version_truncation_and_trailing_bytes() {
        let mut bytes = Vec::new();
        resumable().write_to(&mut bytes).expect("encodes");

        let mut wrong = bytes.clone();
        wrong[0] = wrong[0].wrapping_add(1);
        assert!(matches!(
            AnalysisProgress::try_from((wrong.as_slice(), &AnalysisFingerprint::default())),
            Err(BlobError::Version { .. })
        ));
        assert!(matches!(
            AnalysisProgress::try_from((
                &bytes[..bytes.len().saturating_sub(1)],
                &AnalysisFingerprint::default(),
            )),
            Err(BlobError::Corrupt)
        ));

        bytes.push(0xff);
        assert!(matches!(
            AnalysisProgress::try_from((bytes.as_slice(), &AnalysisFingerprint::default())),
            Err(BlobError::Corrupt)
        ));

        for (name, runs, windows, valid) in [
            ("valid beat state", &[(0, 2), (3, 4)][..], &[0, 1][..], true),
            ("overlapping runs", &[(0, 2), (1, 4)][..], &[][..], false),
            ("empty run", &[(2, 2)][..], &[][..], false),
            ("descending windows", &[][..], &[1, 0][..], false),
        ] {
            let mut beat = Vec::new();
            let mut writer = Writer::new(&mut beat);
            writer.write_bool(false);
            writer.write_len(runs.len());
            for &(start, end) in runs {
                writer.write_u64(start);
                writer.write_u64(end);
                writer.write_samples(&[0.5]);
            }
            writer.write_len(1);
            writer.write_u64(0);
            writer.write_u64(8);
            writer.write_len(windows.len());
            for &index in windows {
                writer.write_u64(index);
                writer.write_len(0);
                writer.write_len(0);
            }
            writer.write_len(0);
            writer.write_bool(false);

            let progress = AnalysisProgress::new(
                analysis(false),
                Some(AnalysisResume::capture(
                    NonZeroU64::MIN,
                    None,
                    Some(&beat),
                    None,
                    None,
                    None,
                )),
            );
            let mut bytes = Vec::new();
            progress.write_to(&mut bytes).expect("encodes");
            let decoded =
                AnalysisProgress::try_from((bytes.as_slice(), &AnalysisFingerprint::default()));
            if valid {
                assert!(decoded.is_ok(), "{name}: {decoded:?}");
            } else {
                assert!(matches!(decoded, Err(BlobError::Corrupt)), "{name}");
            }
        }
    }

    #[kithara::test]
    fn a_damaged_key_resume_section_is_a_miss() {
        let pools = kithara_test_utils::bufpool::pools();
        let estimator = KeyEstimator::new(44_100, &pools).expect("the estimator fits");
        let mut state = Vec::new();
        estimator.write_state(&mut state);
        let mut nan_sum = state.clone();
        nan_sum[4..12].copy_from_slice(&f64::NAN.to_le_bytes());
        let mut foreign = state;
        let version = u32::from_le_bytes([foreign[0], foreign[1], foreign[2], foreign[3]]);
        foreign[..4].copy_from_slice(&(version + 1).to_le_bytes());

        for (name, key) in [("a non-finite sum", nan_sum), ("another version", foreign)] {
            let progress = AnalysisProgress::new(
                analysis(false),
                Some(AnalysisResume::capture(
                    NonZeroU64::MIN,
                    None,
                    None,
                    Some(&key),
                    None,
                    None,
                )),
            );
            let mut bytes = Vec::new();
            progress.write_to(&mut bytes).expect("encodes");
            let decoded =
                AnalysisProgress::try_from((bytes.as_slice(), &AnalysisFingerprint::default()));
            assert!(
                matches!(decoded, Err(BlobError::Corrupt | BlobError::Version { .. })),
                "{name}: a checkpoint whose key state is unreadable is a miss, got {decoded:?}"
            );
        }
    }

    fn beat() -> BeatArtifact {
        BeatArtifact::new(
            128.0,
            vec![(0, Some(0.9)), (10_000, Some(0.75))],
            Vec::new(),
        )
    }

    fn wave() -> Waveform {
        Waveform::try_new(vec![Bucket::new([0.5; 4], [0.5; 4])], NonZeroU64::MIN)
            .expect("hand-built buckets are valid")
    }

    fn tagged(wave: &str, beat: &str, key: &str) -> AnalysisFingerprint {
        AnalysisFingerprint::builder()
            .waveform(wave)
            .beat(beat)
            .key(key)
            .build()
    }

    fn stored(tags: AnalysisFingerprint, key: KeyEstimate) -> TrackAnalysis {
        TrackAnalysis::builder()
            .token(crate::consts::TRACK_TOKEN.into())
            .revision(3)
            .source_sample_rate(std::num::NonZeroU32::MIN)
            .extent(1_000)
            .settled(true)
            .fingerprint(tags)
            .waveform(wave())
            .beat(BeatSnapshot::new(beat(), BeatState::Final, Vec::new()))
            .key(key)
            .build()
    }

    /// A settled snapshot as the local cache stores and reads it back.
    fn cached(
        analysis: TrackAnalysis,
        active: &AnalysisFingerprint,
    ) -> Result<TrackAnalysis, BlobError> {
        let mut bytes = Vec::new();
        AnalysisProgress::try_from(analysis)?.write_to(&mut bytes)?;
        AnalysisProgress::try_from((bytes.as_slice(), active)).map(TrackAnalysis::from)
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

    #[kithara::test]
    fn stale_fingerprint_is_a_miss() {
        let tags = tagged("wave:fold1:v2", crate::consts::BEAT_TAG, "key:test:v1");
        assert!(matches!(
            cached(
                stored(tags, a_minor()),
                &tagged("other-wave", "other-beat", "other-key")
            ),
            Err(BlobError::Fingerprint)
        ));
    }

    #[kithara::test]
    fn a_foreign_beat_tag_leaves_the_matching_waveform() {
        let got = cached(
            stored(
                tagged("wave:fold1:v2", "beat:another-model:v1", "key:test:v1"),
                a_minor(),
            ),
            &tagged("wave:fold1:v2", crate::consts::BEAT_TAG, "key:test:v1"),
        )
        .expect("the waveform and key tags still match");

        assert_eq!(got.waveform(), Some(&wave()));
        assert!(got.beat().is_none(), "another beat model is a beat miss");
        assert_eq!(got.fingerprint().beat(), None);
        assert_eq!(got.fingerprint().waveform(), Some("wave:fold1:v2"));
    }

    #[kithara::test]
    fn a_key_round_trips_under_its_own_tag() {
        let tags = |key: &str| tagged("wave:fold1:v2", crate::consts::BEAT_TAG, key);
        let want = stored(tags("key:test:v1"), a_minor());

        let got = cached(want.clone(), want.fingerprint()).expect("decodes");
        assert_eq!(got.key(), Some(a_minor()));
        assert_eq!(got.fingerprint(), want.fingerprint());

        let other =
            cached(want, &tags("key:other:v1")).expect("the beat and waveform tags still match");
        assert_eq!(other.key(), None, "another key configuration is a key miss");
        assert_eq!(other.fingerprint().key(), None);
        assert_eq!(other.fingerprint().beat(), Some(crate::consts::BEAT_TAG));
        assert_eq!(
            other.beat().map(BeatSnapshot::artifact),
            Some(&beat()),
            "the beat result stays usable"
        );
    }

    #[kithara::test]
    fn a_foreign_local_peak_rms_tag_is_a_local_miss() {
        let series = LocalPeakRms::new(
            std::num::NonZeroU32::new(100).expect("rate"),
            ChannelLayout::MONO,
            0,
            50,
            vec![LocalPeakRmsBlock::new(0..200, 0.5, 0.1).expect("block")],
        )
        .expect("series");
        let tags = |local: &str| {
            AnalysisFingerprint::builder()
                .waveform("wave:fold1:v2")
                .beat(crate::consts::BEAT_TAG)
                .key("key:test:v1")
                .local_peak_rms(local)
                .build()
        };
        let mut coverage = RangeSet::new();
        coverage.insert(0..50);
        let want = TrackAnalysis::builder()
            .token(crate::consts::TRACK_TOKEN.into())
            .revision(3)
            .source_sample_rate(std::num::NonZeroU32::new(100).expect("rate"))
            .extent(50)
            .settled(true)
            .coverage(coverage)
            .fingerprint(tags(crate::consts::LOCAL_METHOD))
            .waveform(wave())
            .beat(BeatSnapshot::new(beat(), BeatState::Final, Vec::new()))
            .key(a_minor())
            .local_peak_rms(series)
            .build();

        let got = cached(want.clone(), want.fingerprint()).expect("decodes");
        assert!(got.local_peak_rms().is_some());
        assert_eq!(
            got.fingerprint().local_peak_rms(),
            Some(crate::consts::LOCAL_METHOD)
        );

        let other = cached(want, &tags("other-profile:v1"))
            .expect("the beat, waveform and key tags still match");
        assert!(
            other.local_peak_rms().is_none(),
            "another local profile is a local miss"
        );
        assert_eq!(other.fingerprint().local_peak_rms(), None);
        assert_eq!(other.waveform(), Some(&wave()));
    }
}
