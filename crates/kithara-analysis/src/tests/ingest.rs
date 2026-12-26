use std::num::NonZeroU32;

use kithara_resampler::rubato::RubatoBackend;
use kithara_test_fixtures::analysis_fixtures::analysis_pcm;
use kithara_test_utils::{
    bufpool::{Pools, TestPools, pools},
    kithara,
};

use super::{
    super::analyzer::AnalyzerBuilder,
    fixtures::{self, beat_detector, chunk, sine_from, spec},
};
use crate::{
    BeatAnalysisConfig,
    analyzer::{AnalysisDemand, Extent, Ingest},
    beat::GridParams,
};

fn builder(pools: &Pools) -> AnalyzerBuilder<RubatoBackend, TestPools> {
    AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
        .with_waveform(NonZeroU32::MIN)
        .with_beat_config(
            BeatAnalysisConfig::builder()
                .resampler_backend(RubatoBackend::default())
                .target_rate(fixtures::consts::FIXTURES_SR / 10)
                .detector_window_seconds(1)
                .detector_overlap_seconds(0)
                .build(),
        )
        .with_beat_detector(beat_detector(), GridParams::default())
}

#[kithara::test]
fn a_range_the_beat_pass_turned_down_is_told_apart_from_one_it_has(analysis_pcm: &'static [f32]) {
    let second = usize::try_from(fixtures::consts::FIXTURES_SR).unwrap_or(1);
    let step = u64::try_from(second).unwrap_or(1);
    let pools = pools();
    let mut builder = builder(&pools);
    let mut detector = builder.take_detector();
    let mut extent = Extent::default();
    let mut pass = builder
        .build(
            spec().sample_rate,
            "ingest-harness".into(),
            0,
            AnalysisDemand::ALL,
        )
        .expect("analysis buffers fit the test region");

    // Offering a range twice tells the outcomes apart, since the second offer
    // is new to nobody.
    let read =
        |at: u64, seconds: usize| chunk(&pools, sine_from(analysis_pcm, at, seconds * second), at);
    assert_eq!(
        pass.push(&read(0, 2), &mut extent, detector.as_mut())
            .expect("key estimation succeeds"),
        Ingest::Accepted
    );
    assert_eq!(
        pass.push(&read(0, 2), &mut extent, None)
            .expect("key estimation succeeds"),
        Ingest::Covered
    );

    let mut at = 2 * step;
    loop {
        assert!(at < 60 * step, "the hold is bounded");
        pass.push(&read(at, 1), &mut extent, None)
            .expect("key estimation succeeds");
        if pass
            .push(&read(at, 1), &mut extent, None)
            .expect("key estimation succeeds")
            == Ingest::Deferred
        {
            break;
        }
        at = at.saturating_add(step);
    }

    assert_eq!(
        pass.push(&read(0, 2), &mut extent, None)
            .expect("key estimation succeeds"),
        Ingest::Covered,
        "a range every consumer has stays covered"
    );
}

#[cfg(feature = "analysis-loudness")]
pub(crate) mod local_peak_rms {
    use std::{
        f64::consts::PI,
        num::{NonZeroU32, NonZeroU64},
        ops::Range,
    };

    use kithara_platform::time::Duration;
    use kithara_resampler::rubato::RubatoBackend;
    use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout, FrameCoverage};
    use kithara_test_utils::{
        bufpool::{Pools, TestPools, pools, sample_buffer},
        kithara,
    };
    use num_traits::ToPrimitive;

    use super::super::fixtures::FakeReader;
    use crate::{
        AnalysisDemand, AnalysisOutcome, AnalysisWorker, AnalysisWorkerConfig, AnalyzerBuilder,
        LocalPeakRms, PassError, TrackAnalysis,
        analyzer::{Extent, Ingest, TrackAnalyzers},
    };

    pub(crate) const RATE: u32 = 44_100;
    const PROCESSED: u32 = 176_400;
    const BLOCK: u64 = 88_200;
    pub(crate) const CHANNELS: usize = 2;
    const HZ: f64 = 50.0;
    const AMP: f32 = 1.5;
    const TOL_DB: f64 = 0.1;

    type Pass = TrackAnalyzers<RubatoBackend, TestPools>;

    fn rate() -> NonZeroU32 {
        NonZeroU32::new(RATE).expect("rate")
    }

    fn source_frames(seconds_num: u64, seconds_den: u64) -> u64 {
        u64::from(RATE) * seconds_num / seconds_den
    }

    pub(crate) fn stereo_tone(frames: u64, amp: f32, invert_right: bool) -> Vec<f32> {
        let count = frames.to_usize().expect("frames");
        let mut pcm = Vec::with_capacity(count * CHANNELS);
        for frame in 0..count {
            let sample = (f64::from(amp)
                * (2.0 * PI * HZ * frame.to_f64().expect("frame") / f64::from(RATE)).sin())
            .to_f32()
            .expect("sample");
            pcm.push(sample);
            pcm.push(if invert_right { -sample } else { sample });
        }
        pcm
    }

    pub(crate) fn chunk(pools: &Pools, samples: &[f32], at: u64) -> AudioChunk {
        let frames = samples.len() / CHANNELS;
        AudioChunk::new(
            AudioChunkInfo {
                spec: AudioSpec::new(ChannelLayout::STEREO, rate()),
                frame_offset: at,
                frames: u32::try_from(frames).expect("chunk frames"),
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            },
            sample_buffer(pools, samples),
        )
    }

    fn builder(pools: &Pools) -> AnalyzerBuilder<RubatoBackend, TestPools> {
        AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone()).with_local_peak_rms()
    }

    pub(crate) fn open(pools: &Pools) -> Pass {
        builder(pools)
            .build(
                rate(),
                "local-peak-rms".into(),
                0,
                AnalysisDemand::LOCAL_PEAK_RMS,
            )
            .expect("pass")
    }

    fn push(pass: &mut Pass, pools: &Pools, pcm: &[f32], span: Range<u64>) {
        let start = span.start.to_usize().expect("start") * CHANNELS;
        let end = span.end.to_usize().expect("end") * CHANNELS;
        pass.push(
            &chunk(pools, &pcm[start..end], span.start),
            &mut Extent::default(),
            None,
        )
        .expect("PCM");
    }

    fn finish(pass: &mut Pass, frames: u64) -> TrackAnalysis {
        pass.settle();
        pass.snapshot(None, true, Some(frames)).expect("snapshot")
    }

    fn measure(pcm: &[f32]) -> TrackAnalysis {
        let pools = pools();
        let frames = (pcm.len() / CHANNELS).to_u64().expect("frames");
        let mut pass = open(&pools);
        push(&mut pass, &pools, pcm, 0..frames);
        finish(&mut pass, frames)
    }

    pub(crate) fn series(analysis: &TrackAnalysis) -> &LocalPeakRms {
        analysis.local_peak_rms().expect("local peak RMS")
    }

    fn source_stats(pcm: &[f32], span: Range<u64>) -> (f64, f64) {
        let start = span.start.to_usize().expect("start") * CHANNELS;
        let end = span.end.to_usize().expect("end") * CHANNELS;
        let samples = &pcm[start..end];
        let peak = samples
            .iter()
            .map(|sample| f64::from(*sample).abs())
            .fold(0.0, f64::max);
        let power = samples
            .iter()
            .map(|sample| f64::from(*sample).powi(2))
            .sum::<f64>()
            / samples.len().to_f64().expect("samples");
        (peak, power)
    }

    fn assert_db(actual: f64, expected: f64, what: &str) {
        let db = 20.0 * (actual / expected).log10();
        assert!(
            expected > 0.0 && actual > 0.0 && db.abs() <= TOL_DB,
            "{what}: {actual} vs {expected} ({db} dB)"
        );
    }

    fn assert_power_db(actual: f64, expected: f64, what: &str) {
        let db = 10.0 * (actual / expected).log10();
        assert!(
            expected > 0.0 && actual > 0.0 && db.abs() <= TOL_DB,
            "{what}: {actual} vs {expected} ({db} dB)"
        );
    }

    fn processed_frames(source: u64) -> u64 {
        source.checked_mul(4).expect("processed frames")
    }

    fn assert_identity(series: &LocalPeakRms, frames: u64) {
        assert_eq!(series.source_sample_rate(), rate());
        assert_eq!(
            series.processed_sample_rate(),
            NonZeroU32::new(PROCESSED).expect("processed")
        );
        assert_eq!(series.layout(), ChannelLayout::STEREO);
        assert_eq!(series.source_frames(), frames);
        assert_eq!(series.processed_frames(), processed_frames(frames));
        let covered = series.coverage().frames();
        assert_eq!(covered, frames, "coverage uses the source clock");
    }

    fn assert_series_blocks(series: &LocalPeakRms, pcm: &[f32]) {
        let mut expect_start = 0;
        for (index, block) in series.blocks().iter().enumerate() {
            let range = block.range();
            assert_eq!(range.start, expect_start, "block {index} start");
            let width = range.end - range.start;
            let full = width == BLOCK;
            let tail = range.end == series.processed_frames() && width < BLOCK;
            assert!(full || tail, "block {index} bounds {range:?}");
            let source = range.start / 4..range.end / 4;
            let (peak, power) = source_stats(pcm, source);
            assert_db(block.peak(), peak, &format!("block {index} peak"));
            assert_power_db(block.power(), power, &format!("block {index} power"));
            expect_start = range.end;
        }
        assert_eq!(expect_start, series.processed_frames());
    }

    fn assert_same_blocks(actual: &LocalPeakRms, expected: &LocalPeakRms) {
        assert_eq!(actual.blocks(), expected.blocks());
    }

    fn overlaps(range: Range<u64>, other: Range<u64>) -> bool {
        range.start < other.end && other.start < range.end
    }

    fn offer(pass: &mut Pass, pools: &Pools, audio: &AudioChunk, via_ring: bool) -> Ingest {
        let mut extent = Extent::default();
        if !via_ring {
            return pass.push(audio, &mut extent, None).expect("direct PCM");
        }
        let (mut writer, mut reader) = crate::producer::ring::open(pools, 4_096, 2).expect("ring");
        let mut out = pools.get::<f32>();
        assert!(writer.push(&audio.meta, &audio.samples[..]));
        let span = reader.pop(&mut out).expect("span");
        pass.push_ingest(&out[..], span, &mut extent, None)
            .expect("ring PCM")
    }

    fn try_ingest(
        pass: &mut Pass,
        pools: &Pools,
        audio: &AudioChunk,
        extent: &mut Extent,
        via_ring: bool,
    ) -> Result<Ingest, PassError> {
        if !via_ring {
            return pass.push(audio, extent, None);
        }
        let (mut writer, mut reader) = crate::producer::ring::open(pools, 4_096, 2).expect("ring");
        let mut out = pools.get::<f32>();
        assert!(writer.push(&audio.meta, &audio.samples[..]));
        let span = reader.pop(&mut out).expect("span");
        pass.push_ingest(&out[..], span, extent, None)
    }

    #[kithara::test]
    fn rejected_media_origin_does_not_set_the_beat_origin() {
        let pools = pools();
        let pcm = stereo_tone(1_024, 0.5, false);
        let mut bad = chunk(&pools, &pcm, 0);
        bad.meta.media_origin = Some(Duration::from_nanos(10_000));
        bad.meta.visible_origin = Some(Duration::from_millis(10));
        let valid = chunk(&pools, &pcm, 0);
        let demand = AnalysisDemand::BEAT | AnalysisDemand::LOCAL_PEAK_RMS;
        for via_ring in [false, true] {
            let mut pass = super::builder(&pools)
                .with_local_peak_rms()
                .build(rate(), "origins".into(), 0, demand)
                .expect("combined pass");
            assert_eq!(
                offer(&mut pass, &pools, &bad, via_ring),
                Ingest::ForeignClock
            );
            assert_eq!(pass.visible_origin(), None);
            assert_eq!(pass.covered_frames(), 0);
            assert_eq!(offer(&mut pass, &pools, &valid, via_ring), Ingest::Accepted);
            assert_eq!(pass.visible_origin(), valid.meta.visible_origin);
        }
    }

    #[kithara::test]
    fn trimmed_media_resumes_without_covering_priming() {
        let pools = pools();
        let pcm = stereo_tone(128, 0.5, false);
        let origin = AudioSpec::mono(rate()).duration_for(1_024).expect("origin");
        let at = |samples: &[f32], start| {
            let mut audio = chunk(&pools, samples, start);
            audio.meta.media_origin = Some(origin);
            audio.meta.visible_origin = Some(origin);
            audio
        };
        let bars = std::iter::once(1_024..1_152).collect();
        let preparation = crate::WeightedPreparation::new(7, bars).expect("bar");
        let built = builder(&pools).with_weighted_loudness(preparation);
        let expected = measure(&pcm);
        for (via_ring, start) in [(false, 1_024), (true, 1_024), (false, 529), (true, 529)] {
            let mut pass = built
                .build(rate(), "trimmed".into(), 0, AnalysisDemand::ALL)
                .expect("combined pass");
            let last = at(&pcm[128..], 1_088);
            assert_eq!(offer(&mut pass, &pools, &last, via_ring), Ingest::Deferred);
            assert_eq!(pass.ordered_next(), Some(0));
            let priming = usize::try_from(1_024 - start).expect("priming frames");
            let mut first_pcm = vec![2.0; priming * CHANNELS];
            first_pcm.extend_from_slice(&pcm[..128]);
            let first = at(&first_pcm, start);
            assert_eq!(offer(&mut pass, &pools, &first, via_ring), Ingest::Accepted);
            let checkpoint = pass
                .progress(None, false, NonZeroU64::MIN, Some(1_152))
                .expect("checkpoint");
            let mut bytes = Vec::new();
            checkpoint.write_to(&mut bytes).expect("write checkpoint");
            let checkpoint =
                crate::AnalysisProgress::try_from((bytes.as_slice(), &built.fingerprint()))
                    .expect("read checkpoint");
            let mut pass = built
                .restore(&checkpoint, NonZeroU64::MIN)
                .expect("restore");
            assert_eq!(pass.ordered_next(), Some(1_088));
            assert_eq!(offer(&mut pass, &pools, &last, via_ring), Ingest::Accepted);
            let analysis = finish(&mut pass, 1_152);
            assert_eq!(analysis.missing(), vec![0..start]);
            assert_eq!(series(&analysis).mapping_offset(), 1_024);
            assert_same_blocks(series(&analysis), series(&expected));
            let weighted = analysis.weighted_loudness().expect("prepared powers");
            assert_eq!(weighted.covered_frames(), 0);
            assert_eq!(weighted.bars()[0].power(), None);
            assert!(analysis.loudness().is_none());
        }
    }

    #[kithara::test]
    fn rejected_nonfinite_or_oversized_trimmed_chunk_leaves_pass_unchanged() {
        let pools = pools();
        let origin = AudioSpec::mono(rate()).duration_for(1_024).expect("origin");
        let valid = chunk(&pools, &stereo_tone(512, 0.5, false), 0);
        let built = builder(&pools);
        for bad in [f32::NAN, f32::INFINITY] {
            let mut pcm = stereo_tone(1_024, 0.5, false);
            pcm[0] = bad;
            for via_ring in [false, true] {
                let mut pass = built
                    .build(
                        rate(),
                        "rejected-trimmed".into(),
                        0,
                        AnalysisDemand::LOCAL_PEAK_RMS,
                    )
                    .expect("pass");
                let mut audio = chunk(&pools, &pcm, 1_024);
                audio.meta.media_origin = Some(origin);
                audio.meta.visible_origin = Some(origin);
                let mut extent = Extent::restore(0, 0);
                assert!(try_ingest(&mut pass, &pools, &audio, &mut extent, via_ring).is_err());
                assert_eq!(extent.frames(), Some(0));
                assert_eq!(pass.visible_origin(), None);
                assert_eq!(pass.covered_frames(), 0);
                assert_eq!(pass.ordered_next(), Some(0));
                assert!(
                    pass.snapshot(None, false, Some(2_048))
                        .expect("snapshot")
                        .local_peak_rms()
                        .is_none()
                );
                let progress = pass
                    .progress(None, false, NonZeroU64::MIN, Some(2_048))
                    .expect("progress");
                built.restore(&progress, NonZeroU64::MIN).expect("restore");
                assert_eq!(
                    try_ingest(&mut pass, &pools, &valid, &mut extent, via_ring)
                        .expect("valid PCM"),
                    Ingest::Accepted
                );
            }
        }
        let mut pass = built
            .build(
                rate(),
                "oversized-trimmed".into(),
                0,
                AnalysisDemand::LOCAL_PEAK_RMS,
            )
            .expect("pass");
        let mut oversized = chunk(
            &pools,
            &stereo_tone(32, 0.5, false),
            crate::consts::LOCAL_MAX_SOURCE_FRAMES - 16,
        );
        oversized.meta.media_origin = Some(Duration::ZERO);
        let mut extent = Extent::restore(0, 0);
        assert!(pass.push(&oversized, &mut extent, None).is_err());
        assert_eq!(pass.covered_frames(), 0);
        assert_eq!(pass.ordered_next(), Some(0));
        assert_eq!(extent.frames(), Some(0));
        assert_eq!(
            pass.push(&valid, &mut extent, None).expect("valid PCM"),
            Ingest::Accepted
        );
    }

    #[kithara::test]
    fn trimmed_local_combined_pass_backfills_raw_prefix_across_chunks_and_checkpoints() {
        let pools = pools();
        let origin_frames = 1_024;
        let total = u64::from(RATE) + origin_frames;
        let origin = AudioSpec::new(ChannelLayout::STEREO, rate())
            .duration_for(origin_frames)
            .expect("origin");
        let mut pcm = vec![2.0; origin_frames.to_usize().expect("origin") * CHANNELS];
        pcm.extend(stereo_tone(u64::from(RATE), 0.5, false));
        let bars = vec![origin_frames..total];
        let preparation = crate::WeightedPreparation::new(7, bars).expect("bar");
        let built = builder(&pools).with_weighted_loudness(preparation);
        let mut baseline = built
            .build(rate(), "backfill-baseline".into(), 0, AnalysisDemand::ALL)
            .expect("baseline pass");
        let mut whole = chunk(&pools, &pcm, 0);
        whole.meta.media_origin = Some(origin);
        whole.meta.visible_origin = Some(Duration::ZERO);
        assert_eq!(
            baseline
                .push(&whole, &mut Extent::default(), None)
                .expect("baseline PCM"),
            Ingest::Accepted
        );
        let expected = finish(&mut baseline, total);
        let at = |span: Range<u64>| {
            let start = span.start.to_usize().expect("start") * CHANNELS;
            let end = span.end.to_usize().expect("end") * CHANNELS;
            let mut audio = chunk(&pools, &pcm[start..end], span.start);
            audio.meta.media_origin = Some(origin);
            audio.meta.visible_origin = Some(Duration::ZERO);
            audio
        };
        let mut pass = built
            .build(rate(), "backfill".into(), 0, AnalysisDemand::ALL)
            .expect("combined pass");
        assert_eq!(
            pass.push(&at(1_024..9_844), &mut Extent::default(), None)
                .expect("trimmed PCM"),
            Ingest::Accepted
        );
        assert_eq!(pass.ordered_next(), Some(9_844));
        assert_eq!(
            pass.push(&at(0..512), &mut Extent::default(), None)
                .expect("raw prefix"),
            Ingest::Accepted
        );
        let checkpoint = pass
            .progress(None, false, NonZeroU64::MIN, Some(total))
            .expect("prefix checkpoint");
        let mut bytes = Vec::new();
        checkpoint.write_to(&mut bytes).expect("write checkpoint");
        let checkpoint =
            crate::AnalysisProgress::try_from((bytes.as_slice(), &built.fingerprint()))
                .expect("read checkpoint");
        let mut pass = built
            .restore(&checkpoint, NonZeroU64::MIN)
            .expect("two-run restore");
        assert_eq!(
            pass.push(&at(512..4_096), &mut Extent::default(), None)
                .expect("raw continuation"),
            Ingest::Accepted
        );
        let checkpoint = pass
            .progress(None, false, NonZeroU64::MIN, Some(total))
            .expect("merged checkpoint");
        assert!(!checkpoint.analysis().is_complete());
        assert_eq!(
            checkpoint
                .analysis()
                .weighted_loudness()
                .expect("weighted")
                .covered_frames(),
            4_096
        );
        let mut bytes = Vec::new();
        checkpoint.write_to(&mut bytes).expect("write checkpoint");
        let checkpoint =
            crate::AnalysisProgress::try_from((bytes.as_slice(), &built.fingerprint()))
                .expect("read checkpoint");
        let mut pass = built
            .restore(&checkpoint, NonZeroU64::MIN)
            .expect("merged restore");
        assert!(
            !pass
                .snapshot(None, false, Some(9_844))
                .expect("merged snapshot")
                .is_complete()
        );
        assert_eq!(
            pass.push(&at(4_096..9_844), &mut Extent::default(), None)
                .expect("covered media"),
            Ingest::Accepted
        );
        assert_eq!(
            pass.push(&at(9_844..total), &mut Extent::default(), None)
                .expect("tail PCM"),
            Ingest::Accepted
        );
        let analysis = finish(&mut pass, total);
        assert!(analysis.is_complete());
        assert_eq!(analysis.local_peak_rms(), expected.local_peak_rms());
        assert_eq!(analysis.weighted_loudness(), expected.weighted_loudness());
        assert_eq!(analysis.loudness(), expected.loudness());
    }

    #[kithara::test]
    fn trailing_partial_frame_admits_only_whole_frames_on_combined_pass() {
        let pools = pools();
        let frames = 512;
        let pcm = stereo_tone(frames, 0.5, false);
        let mut samples = pcm.clone();
        samples.push(0.75);
        let bars = vec![0..frames];
        let preparation = crate::WeightedPreparation::new(7, bars).expect("bar");
        let built = builder(&pools).with_weighted_loudness(preparation);
        let mut expected_pass = built
            .build(rate(), "whole-frames".into(), 0, AnalysisDemand::ALL)
            .expect("whole pass");
        expected_pass
            .push(&chunk(&pools, &pcm, 0), &mut Extent::default(), None)
            .expect("whole PCM");
        let expected = finish(&mut expected_pass, frames);
        let mut pass = built
            .build(rate(), "partial-frame".into(), 0, AnalysisDemand::ALL)
            .expect("combined pass");
        let audio = AudioChunk::new(
            AudioChunkInfo {
                spec: AudioSpec::new(ChannelLayout::STEREO, rate()),
                frame_offset: 0,
                frames: u32::try_from(frames).expect("chunk frames"),
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            },
            sample_buffer(&pools, &samples),
        );
        assert_eq!(
            pass.push(&audio, &mut Extent::default(), None)
                .expect("partial PCM"),
            Ingest::Accepted
        );
        let analysis = finish(&mut pass, frames);
        assert_eq!(analysis.local_peak_rms(), expected.local_peak_rms());
        assert_eq!(analysis.weighted_loudness(), expected.weighted_loudness());
        assert_eq!(analysis.loudness(), expected.loudness());
    }

    #[kithara::test]
    fn short_stereo_pcm_leaves_the_pass_unchanged() {
        let pools = pools();
        let frames = source_frames(1, 2);
        let pcm = stereo_tone(frames, 0.5, false);
        let mut short = chunk(&pools, &pcm[..pcm.len() - CHANNELS], 0);
        short.meta.frames = 22_050;
        let mut pass = open(&pools);
        let mut extent = Extent::restore(0, 0);
        let next = pass.ordered_next();
        assert!(pass.push(&short, &mut extent, None).is_err());
        assert_eq!(extent.frames(), Some(0));
        assert_eq!(pass.visible_origin(), None);
        assert_eq!(pass.covered_frames(), 0);
        assert_eq!(pass.ordered_next(), next);
        let valid = chunk(&pools, &pcm, 0);
        assert!(matches!(
            pass.push(&valid, &mut extent, None),
            Ok(Ingest::Accepted)
        ));
        assert_eq!(extent.frames(), Some(frames));
        assert_same_blocks(series(&finish(&mut pass, frames)), series(&measure(&pcm)));
    }

    #[kithara::test]
    fn stereo_44100_series_uses_processed_half_second_blocks_and_the_actual_tail() {
        let frames = source_frames(5, 4);
        let pcm = stereo_tone(frames, 0.5, false);
        let analysis = measure(&pcm);
        let measured = series(&analysis);
        assert_identity(measured, frames);
        assert_eq!(measured.processed_frames(), 220_500);
        assert_eq!(measured.blocks()[0].range(), 0..BLOCK);
        assert_eq!(measured.blocks()[1].range(), BLOCK..2 * BLOCK);
        assert_eq!(measured.blocks()[2].range(), 2 * BLOCK..220_500);
        assert_eq!(
            measured.blocks()[2].range().end - measured.blocks()[2].range().start,
            44_100
        );
        assert_series_blocks(measured, &pcm);
        assert!(analysis.energy().is_none());
        assert!(analysis.loudness().is_none());
    }

    #[kithara::test]
    fn above_unity_low_frequency_tone_keeps_peak_above_zero_dbfs() {
        let frames = source_frames(1, 1);
        let pcm = stereo_tone(frames, AMP, false);
        let analysis = measure(&pcm);
        let measured = series(&analysis);
        assert_identity(measured, frames);
        assert_eq!(measured.processed_frames(), u64::from(PROCESSED));
        let block = &measured.blocks()[0];
        assert_eq!(block.range(), 0..BLOCK);
        assert!(block.peak() > 1.0, "peak {}", block.peak());
        assert!(block.peak_dbfs().expect("peak log") > 0.0);
        let (peak, power) = source_stats(&pcm, 0..frames);
        assert_db(block.peak(), peak, "above unity peak");
        assert_power_db(block.power(), power, "above unity power");
        assert_db(block.peak(), f64::from(AMP), "analytic peak");
        assert_power_db(
            block.power(),
            f64::from(AMP).powi(2) / 2.0,
            "analytic power",
        );
    }

    #[kithara::test]
    fn antiphase_stereo_keeps_unweighted_peak_and_power() {
        let frames = source_frames(1, 1);
        let phase = measure(&stereo_tone(frames, 0.5, false));
        let anti_pcm = stereo_tone(frames, 0.5, true);
        let anti = measure(&anti_pcm);
        let phased = &series(&phase).blocks()[0];
        let inverted = &series(&anti).blocks()[0];
        assert_db(inverted.peak(), phased.peak(), "antiphase peak");
        assert_power_db(inverted.power(), phased.power(), "antiphase power");
        let (peak, power) = source_stats(&anti_pcm, 0..frames);
        assert_db(inverted.peak(), peak, "antiphase source peak");
        assert_power_db(inverted.power(), power, "antiphase source power");
    }

    #[kithara::test]
    fn later_quiet_blocks_drop_after_an_early_loud_block() {
        let half = source_frames(1, 2);
        let frames = half * 4;
        let mut pcm = stereo_tone(half, 0.9, false);
        pcm.extend(stereo_tone(half * 3, 0.1, false));
        let analysis = measure(&pcm);
        let measured = series(&analysis);
        assert_eq!(measured.blocks().len(), 4);
        let loud = measured.blocks()[0].peak();
        let quiet = measured.blocks()[3].peak();
        assert!(loud > 0.8, "early peak {loud}");
        assert!(quiet < 0.2, "block 3 peak {quiet}");
        assert!(quiet < loud / 2.0, "local peak kept the early maximum");
        let (peak, power) = source_stats(&pcm, half * 3..frames);
        assert_db(quiet, peak, "block 3 peak");
        assert_power_db(measured.blocks()[3].power(), power, "block 3 power");
    }

    #[kithara::test]
    fn silence_keeps_zero_power_and_unavailable_logs() {
        let frames = source_frames(1, 1);
        let pcm = vec![0.0; frames.to_usize().expect("frames") * CHANNELS];
        let analysis = measure(&pcm);
        let measured = series(&analysis);
        assert_eq!(measured.blocks().len(), 2);
        for block in measured.blocks() {
            assert_eq!(block.peak(), 0.0);
            assert_eq!(block.power(), 0.0);
            assert_eq!(block.rms(), 0.0);
            assert_eq!(block.peak_dbfs(), None);
            assert_eq!(block.rms_dbfs(), None);
        }
    }

    #[kithara::test]
    fn quiet_blocks_remain_in_the_published_series() {
        let half = source_frames(1, 2);
        let mut pcm = stereo_tone(half, 0.5, false);
        pcm.extend(stereo_tone(half, 0.001, false));
        let analysis = measure(&pcm);
        let measured = series(&analysis);
        assert_eq!(measured.blocks().len(), 2);
        assert!(measured.blocks()[1].rms_dbfs().expect("quiet log") < -50.0);
        assert_eq!(measured.blocks()[1].range(), BLOCK..2 * BLOCK);
    }

    #[kithara::test]
    fn nan_and_infinite_samples_fail_instead_of_inventing_silence() {
        let frames = source_frames(1, 2);
        let mut pcm = stereo_tone(frames, 0.5, false);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            pcm[0] = bad;
            let pools = pools();
            let mut pass = open(&pools);
            assert!(
                pass.push(&chunk(&pools, &pcm, 0), &mut Extent::default(), None)
                    .is_err(),
                "nonfinite {bad}"
            );
            let snapshot = pass
                .snapshot(None, false, Some(frames))
                .expect("snapshot after refusal");
            if let Some(measured) = snapshot.local_peak_rms() {
                assert!(
                    measured.blocks().is_empty(),
                    "nonfinite input published local blocks"
                );
            }
            pcm[0] = 0.5;
        }
    }

    #[kithara::test]
    fn a_source_hole_leaves_missing_blocks_without_zero_evidence() {
        let half = source_frames(1, 2);
        let frames = half * 4;
        let pcm = stereo_tone(frames, 0.5, false);
        let pools = pools();
        let mut pass = open(&pools);
        push(&mut pass, &pools, &pcm, 0..half);
        let later_at = half * 2;
        let later = pass
            .push(
                &chunk(
                    &pools,
                    &pcm[later_at.to_usize().expect("later") * CHANNELS..],
                    later_at,
                ),
                &mut Extent::default(),
                None,
            )
            .expect("later island");
        assert!(matches!(later, Ingest::Deferred | Ingest::Accepted));
        let hole = pass
            .snapshot(None, false, Some(frames))
            .expect("hole snapshot");
        assert!(
            hole.missing()
                .iter()
                .any(|gap| gap.start <= half && gap.end >= later_at)
        );
        if let Some(measured) = hole.local_peak_rms() {
            let hole_processed = BLOCK..2 * BLOCK;
            for block in measured.blocks() {
                assert!(
                    !overlaps(block.range(), hole_processed.clone()),
                    "hole block {:?}",
                    block.range()
                );
                assert_ne!(block.power(), 0.0, "manufactured silence");
            }
            let coverage = measured.coverage();
            if coverage.frontier() <= frames {
                assert!(!coverage.covers(&(half..later_at)));
            } else {
                assert!(!coverage.covers(&hole_processed));
            }
        }

        push(&mut pass, &pools, &pcm, half..later_at);
        if later == Ingest::Deferred {
            push(&mut pass, &pools, &pcm, later_at..frames);
        }
        assert_same_blocks(series(&finish(&mut pass, frames)), series(&measure(&pcm)));
    }

    #[kithara::test]
    fn a_settled_source_hole_does_not_claim_the_full_processed_count() {
        let prefix = source_frames(1, 2) + 100;
        let total = source_frames(2, 1);
        let pcm = stereo_tone(prefix, 0.5, false);
        let pools = pools();
        let mut pass = open(&pools);
        push(&mut pass, &pools, &pcm, 0..prefix);
        let analysis = finish(&mut pass, total);
        assert!(!analysis.is_complete());
        let measured = series(&analysis);
        assert_eq!(measured.source_frames(), prefix);
        assert_eq!(measured.processed_frames(), prefix * 4);
        assert_eq!(measured.measured_frames(), BLOCK);
        assert_eq!(measured.blocks().len(), 1);
        let mut bytes = Vec::new();
        analysis.write_to(&mut bytes).expect("incomplete document");
        let restored = TrackAnalysis::try_from(bytes.as_slice()).expect("partial coverage");
        assert_eq!(restored.local_peak_rms(), Some(measured));
    }

    #[kithara::test]
    fn checkpoint_restore_matches_an_uninterrupted_pass() {
        let frames = source_frames(5, 4);
        let pcm = stereo_tone(frames, 0.6, false);
        let uninterrupted = measure(&pcm);
        let pools = pools();
        let built = builder(&pools);
        let split = 10_000;
        let mut first = open(&pools);
        push(&mut first, &pools, &pcm, 0..split);
        let progress = first
            .progress(None, false, NonZeroU64::MIN, Some(frames))
            .expect("checkpoint");
        let resume = progress.decode_resume().expect("decode").expect("resume");
        let loudness = resume.loudness.expect("loudness resume");
        assert!(loudness.local.is_some(), "LocalResume rides LoudnessResume");
        let mut encoded = Vec::new();
        progress.write_to(&mut encoded).expect("checkpoint bytes");
        let progress =
            crate::AnalysisProgress::try_from((encoded.as_slice(), &built.fingerprint()))
                .expect("tagged checkpoint read");
        let mut resumed = built.restore(&progress, NonZeroU64::MIN).expect("restore");
        push(&mut resumed, &pools, &pcm, split..frames);
        assert_same_blocks(
            series(&finish(&mut resumed, frames)),
            series(&uninterrupted),
        );
    }

    #[kithara::test]
    fn one_resumed_pass_publishes_loudness_and_local_blocks() {
        let frames = source_frames(5, 4);
        let pcm = stereo_tone(frames, 0.6, false);
        let pools = pools();
        let built = builder(&pools).with_weighted_loudness(
            crate::WeightedPreparation::new(1, std::iter::once(0..frames).collect()).expect("bar"),
        );
        let mut pass = built
            .build(rate(), "shared-local".into(), 0, AnalysisDemand::ALL)
            .expect("shared pass");
        push(&mut pass, &pools, &pcm, 0..10_000);
        let checkpoint = pass
            .progress(None, false, NonZeroU64::MIN, Some(frames))
            .expect("shared checkpoint");
        let mut restored = built
            .restore(&checkpoint, NonZeroU64::MIN)
            .expect("shared state");
        push(&mut restored, &pools, &pcm, 10_000..frames);
        let analysis = finish(&mut restored, frames);
        assert!(analysis.loudness().is_some());
        assert!(analysis.weighted_loudness().is_some());
        assert_same_blocks(series(&analysis), series(&measure(&pcm)));
    }

    #[kithara::test]
    fn local_combined_loudness_keeps_loud_priming_with_silent_media() {
        let pools = pools();
        let frames = 529 + u64::from(RATE);
        let mut pcm = vec![2.0; 529 * CHANNELS];
        pcm.resize(usize::try_from(frames).expect("frames") * CHANNELS, 0.0);
        let origin = AudioSpec::new(ChannelLayout::STEREO, rate())
            .duration_for(529)
            .expect("origin");
        for prepared in [false, true] {
            let baseline = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone()).with_loudness();
            let baseline = if prepared {
                baseline.with_weighted_loudness(
                    crate::WeightedPreparation::new(1, std::iter::once(0..frames).collect())
                        .expect("bar"),
                )
            } else {
                baseline
            };
            let mut direct = baseline
                .build(rate(), "raw-loudness".into(), 0, AnalysisDemand::LOUDNESS)
                .expect("raw pass");
            let mut audio = chunk(&pools, &pcm, 0);
            audio.meta.media_origin = Some(origin);
            direct
                .push(&audio, &mut Extent::default(), None)
                .expect("raw PCM");
            let expected = finish(&mut direct, frames);
            let built = baseline.with_local_peak_rms();
            let mut pass = built
                .build(rate(), "combined-priming".into(), 0, AnalysisDemand::ALL)
                .expect("combined pass");
            let mut priming = chunk(&pools, &pcm[..529 * CHANNELS], 0);
            priming.meta.media_origin = Some(origin);
            pass.push(&priming, &mut Extent::default(), None)
                .expect("priming");
            let checkpoint = pass
                .progress(None, false, NonZeroU64::MIN, Some(frames))
                .expect("priming checkpoint");
            let mut pass = built
                .restore(&checkpoint, NonZeroU64::MIN)
                .expect("priming restore");
            let mut media = chunk(&pools, &pcm[529 * CHANNELS..], 529);
            media.meta.media_origin = Some(origin);
            pass.push(&media, &mut Extent::default(), None)
                .expect("silent media");
            let analysis = finish(&mut pass, frames);
            let summary = analysis.loudness().expect("combined summary");
            assert_eq!(
                analysis.fingerprint().loudness(),
                expected.fingerprint().loudness()
            );
            let expected = expected.loudness().expect("raw summary");
            assert_eq!(summary.true_peak_dbtp(), expected.true_peak_dbtp());
            assert!((summary.integrated_lufs() - expected.integrated_lufs()).abs() <= 0.0001);
            assert!(summary.true_peak_dbtp() >= 20.0 * 2.0_f32.log10());
            assert_eq!(series(&analysis).blocks().len(), 2);
            assert!(
                series(&analysis)
                    .blocks()
                    .iter()
                    .all(|block| block.peak() == 0.0 && block.power() == 0.0)
            );
        }
    }

    #[kithara::test]
    fn local_media_zero_skips_priming_and_survives_checkpoint_storage() {
        let content = stereo_tone(source_frames(5, 4), 0.5, false);
        let mut pcm = vec![2.0; 529 * CHANNELS];
        pcm.extend_from_slice(&content);
        let total = u64::try_from(pcm.len() / CHANNELS).expect("frames");
        let pools = pools();
        let built = builder(&pools);
        let mut pass = open(&pools);
        let origin = AudioSpec::new(ChannelLayout::STEREO, rate())
            .duration_for(529)
            .expect("media zero");
        let mut first = chunk(&pools, &pcm[..10_000 * CHANNELS], 0);
        let mut fractional = chunk(&pools, &pcm[..100], 0);
        fractional.meta.media_origin = Some(Duration::from_nanos(10_000));
        assert_eq!(
            pass.push(&fractional, &mut Extent::default(), None)
                .expect("fractional origin"),
            Ingest::ForeignClock
        );
        first.meta.media_origin = Some(origin);
        pass.push(&first, &mut Extent::default(), None)
            .expect("primed input");
        let checkpoint = pass
            .progress(None, false, NonZeroU64::MIN, Some(total))
            .expect("checkpoint");
        let mut bytes = Vec::new();
        checkpoint.write_to(&mut bytes).expect("checkpoint storage");
        let checkpoint =
            crate::AnalysisProgress::try_from((bytes.as_slice(), &built.fingerprint()))
                .expect("checkpoint read");
        let mut resumed = built
            .restore(&checkpoint, NonZeroU64::MIN)
            .expect("priming state");
        let mut last = chunk(&pools, &pcm[10_000 * CHANNELS..], 10_000);
        last.meta.media_origin = Some(origin);
        resumed
            .push(&last, &mut Extent::default(), None)
            .expect("content");
        let analysis = finish(&mut resumed, total);
        let measured = series(&analysis);
        assert_eq!(measured.mapping_offset(), 529);
        assert_eq!(measured.source_frame(0), Some((529, 0)));
        assert_same_blocks(measured, series(&measure(&content)));
    }

    #[kithara::test(tokio)]
    async fn cancellation_of_a_local_pass_keeps_the_existing_terminal_contract() {
        let pools = pools();
        let worker =
            AnalysisWorker::new(AnalysisWorkerConfig::for_builder(builder(&pools)).build());
        let (_rx, _producer, pass) = worker
            .open(
                "cancel-local".into(),
                rate(),
                0,
                AnalysisDemand::LOCAL_PEAK_RMS,
            )
            .expect("pass");
        pass.cancel_token().cancel();
        let completion = worker.start(pass, Box::new(FakeReader::empty()));
        assert!(matches!(
            completion.outcome().await,
            AnalysisOutcome::Cancelled { last: None }
        ));
    }

    #[kithara::test]
    fn producer_ring_ingest_publishes_the_same_series() {
        let frames = source_frames(5, 4);
        let pcm = stereo_tone(frames, 0.5, false);
        let direct = measure(&pcm);
        let pools = pools();
        let mut pass = open(&pools);
        let (mut writer, mut reader) =
            crate::producer::ring::open(&pools, 16_384, 8).expect("ring");
        let mut out = pools.get::<f32>();
        let step = 4_096;
        let mut at = 0;
        while at < frames {
            let end = (at + step).min(frames);
            let start = at.to_usize().expect("start") * CHANNELS;
            let stop = end.to_usize().expect("end") * CHANNELS;
            let info = AudioChunkInfo {
                spec: AudioSpec::new(ChannelLayout::STEREO, rate()),
                frame_offset: at,
                frames: u32::try_from(end - at).expect("chunk"),
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            };
            assert!(writer.push(&info, &pcm[start..stop]));
            let span = reader.pop(&mut out).expect("span");
            pass.push_ingest(&out[..], span, &mut Extent::default(), None)
                .expect("ingest");
            at = end;
        }
        assert_same_blocks(series(&finish(&mut pass, frames)), series(&direct));
    }

    #[kithara::test(tokio)]
    async fn worker_path_publishes_local_peak_rms() {
        let frames = source_frames(5, 4);
        let pcm = stereo_tone(frames, 0.5, false);
        let direct = measure(&pcm);
        let pools = pools();
        let worker =
            AnalysisWorker::new(AnalysisWorkerConfig::for_builder(builder(&pools)).build());
        let (_rx, _producer, completion) = worker
            .analyze(
                Box::new(FakeReader::chunked(&pools, &pcm, 5)),
                "local-peak-rms".into(),
                rate(),
                0,
                AnalysisDemand::LOCAL_PEAK_RMS,
            )
            .expect("pass");
        let analysis = match completion.outcome().await {
            AnalysisOutcome::Complete(progress) => progress.analysis().clone(),
            other => panic!("worker outcome {other:?}"),
        };
        assert_identity(series(&analysis), frames);
        assert_same_blocks(series(&analysis), series(&direct));
    }
}
