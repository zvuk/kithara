use kithara_resampler::rubato::RubatoBackend;
use kithara_test_fixtures::analysis_fixtures::analysis_pcm;
use kithara_test_utils::{bufpool::pools, kithara};

use super::{
    super::analyzer::AnalyzerBuilder,
    fixtures::{self, Artifacts, artifacts, assert_agrees, beat_detector, chunk, sine, spec},
};
use crate::{
    analyzer::{AnalysisDemand, Extent},
    beat::GridParams,
    consts,
};

fn analyse(samples: &[f32], blocks: &[(u64, usize, usize)]) -> Artifacts {
    let pools = pools();
    let mut builder = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
        .with_waveform(consts::HOLD_FOLD)
        .with_beat_detector(beat_detector(), GridParams::default());
    let mut beat = builder.take_detector();
    let mut extent = Extent::default();
    let mut analyzers = builder
        .build(
            spec().sample_rate,
            "order-harness".into(),
            0,
            AnalysisDemand::ALL,
        )
        .expect("analysis buffers fit the test region");

    for (at, from, to) in blocks {
        let part = samples.get(*from..*to).unwrap_or_default();
        analyzers
            .push(&chunk(&pools, part, *at), &mut extent, beat.as_mut())
            .expect("key estimation succeeds");
    }

    let frames = u64::try_from(samples.len() / usize::from(fixtures::consts::CH)).unwrap_or(0);
    artifacts(
        &analyzers
            .snapshot(beat.as_mut(), true, Some(frames))
            .expect("key estimation succeeds"),
    )
}

fn blocks(frames: usize, count: usize) -> Vec<(u64, usize, usize)> {
    let per = frames / count;
    (0..count)
        .map(|index| {
            let start = index * per;
            let end = if index + 1 == count {
                frames
            } else {
                start + per
            };
            let at = u64::try_from(start).unwrap_or(0);
            (
                at,
                start * usize::from(fixtures::consts::CH),
                end * usize::from(fixtures::consts::CH),
            )
        })
        .collect()
}

#[kithara::test]
fn arrival_order_does_not_change_the_artifacts(analysis_pcm: &'static [f32]) {
    let frames = 12 * usize::try_from(fixtures::consts::FIXTURES_SR).unwrap_or(1);
    let samples = sine(analysis_pcm, frames);
    let ascending = blocks(frames, 12);
    let want = analyse(samples, &ascending);
    assert!(!want.1.is_empty(), "the harness must find markers at all");

    let shuffled: Vec<_> = [7usize, 0, 11, 3, 9, 1, 5, 10, 2, 8, 4, 6]
        .iter()
        .filter_map(|index| ascending.get(*index).copied())
        .collect();
    assert_agrees(&want, &analyse(samples, &shuffled), "shuffled");

    let mut duplicated = ascending.clone();
    duplicated.extend(ascending.iter().take(4).copied());
    duplicated.extend(ascending.iter().skip(8).copied());
    assert_agrees(&want, &analyse(samples, &duplicated), "duplicated");

    // Half-block strides, so every block overlaps its neighbour.
    let per = frames / 12;
    let overlapped: Vec<(u64, usize, usize)> = (0..23)
        .map(|index| {
            let start = (index * per / 2).min(frames);
            let end = (start + per).min(frames);
            (
                u64::try_from(start).unwrap_or(0),
                start * usize::from(fixtures::consts::CH),
                end * usize::from(fixtures::consts::CH),
            )
        })
        .filter(|(_, from, to)| to > from)
        .collect();
    assert_agrees(&want, &analyse(samples, &overlapped), "overlapping");
}

#[cfg(feature = "analysis-loudness")]
mod local_peak_rms {
    use std::{f64::consts::PI, num::NonZeroU32, ops::Range};

    use kithara_platform::time::Duration;
    use kithara_resampler::rubato::RubatoBackend;
    use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
    use kithara_test_utils::{
        bufpool::{Pools, TestPools, pools, sample_buffer},
        kithara,
    };
    use num_traits::ToPrimitive;

    use crate::{
        AnalysisDemand, AnalyzerBuilder, LocalPeakRms, TrackAnalysis,
        analyzer::{Extent, TrackAnalyzers},
    };

    const RATE: u32 = 44_100;
    const CHANNELS: usize = 2;
    const HZ: f64 = 50.0;

    type Pass = TrackAnalyzers<RubatoBackend, TestPools>;

    fn rate() -> NonZeroU32 {
        NonZeroU32::new(RATE).expect("rate")
    }

    fn stereo_tone(frames: u64) -> Vec<f32> {
        let count = frames.to_usize().expect("frames");
        let mut pcm = Vec::with_capacity(count * CHANNELS);
        for frame in 0..count {
            let sample = (0.5
                * (2.0 * PI * HZ * frame.to_f64().expect("frame") / f64::from(RATE)).sin())
            .to_f32()
            .expect("sample");
            pcm.extend([sample, sample]);
        }
        pcm
    }

    fn chunk(pools: &Pools, samples: &[f32], at: u64) -> AudioChunk {
        AudioChunk::new(
            AudioChunkInfo {
                spec: AudioSpec::new(ChannelLayout::STEREO, rate()),
                frame_offset: at,
                frames: u32::try_from(samples.len() / CHANNELS).expect("chunk frames"),
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            },
            sample_buffer(pools, samples),
        )
    }

    fn open(pools: &Pools) -> Pass {
        AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
            .with_local_peak_rms()
            .build(
                rate(),
                "local-peak-rms".into(),
                0,
                AnalysisDemand::LOCAL_PEAK_RMS,
            )
            .expect("pass")
    }

    fn measure(pcm: &[f32], spans: &[Range<u64>]) -> TrackAnalysis {
        let pools = pools();
        let frames = (pcm.len() / CHANNELS).to_u64().expect("frames");
        let mut pass = open(&pools);
        for span in spans {
            let start = span.start.to_usize().expect("start") * CHANNELS;
            let end = span.end.to_usize().expect("end") * CHANNELS;
            pass.push(
                &chunk(&pools, &pcm[start..end], span.start),
                &mut Extent::default(),
                None,
            )
            .expect("PCM");
        }
        pass.settle();
        pass.snapshot(None, true, Some(frames)).expect("snapshot")
    }

    fn series(analysis: &TrackAnalysis) -> &LocalPeakRms {
        analysis.local_peak_rms().expect("local peak RMS")
    }

    fn uneven(frames: u64) -> Vec<Range<u64>> {
        let mut spans = Vec::new();
        let mut start = 0;
        for step in [64_u64, 1_024, 7, 4_096].into_iter().cycle() {
            if start >= frames {
                break;
            }
            let end = (start + step).min(frames);
            spans.push(start..end);
            start = end;
        }
        spans
    }

    fn assert_bit_exact(actual: &LocalPeakRms, expected: &LocalPeakRms) {
        assert_eq!(actual.source_sample_rate(), expected.source_sample_rate());
        assert_eq!(
            actual.processed_sample_rate(),
            expected.processed_sample_rate()
        );
        assert_eq!(actual.layout(), expected.layout());
        assert_eq!(actual.source_frames(), expected.source_frames());
        assert_eq!(actual.processed_frames(), expected.processed_frames());
        assert_eq!(actual.blocks().len(), expected.blocks().len());
        for (left, right) in actual.blocks().iter().zip(expected.blocks()) {
            assert_eq!(left.range(), right.range());
            assert_eq!(left.peak(), right.peak());
            assert_eq!(left.power(), right.power());
            assert_eq!(left.rms(), right.rms());
            assert_eq!(left.peak_dbfs(), right.peak_dbfs());
            assert_eq!(left.rms_dbfs(), right.rms_dbfs());
        }
    }

    #[kithara::test]
    fn contiguous_chunks_match_one_chunk_bit_exact() {
        let frames = u64::from(RATE) + 11_025;
        let pcm = stereo_tone(frames);
        let whole = measure(&pcm, std::slice::from_ref(&(0..frames)));
        let chunked = measure(&pcm, &uneven(frames));
        assert_bit_exact(series(&chunked), series(&whole));
        assert_eq!(series(&whole).blocks()[0].range(), 0..88_200);
        assert_eq!(
            series(&whole).processed_frames(),
            frames.checked_mul(4).expect("processed")
        );
        let tail = series(&whole).blocks().last().expect("tail");
        assert_eq!(tail.range().end, series(&whole).processed_frames());
        assert!(tail.range().end - tail.range().start < 88_200);
    }

    #[kithara::test]
    fn duplicated_contiguous_chunks_stay_bit_exact() {
        let frames = u64::from(RATE) + 11_025;
        let pcm = stereo_tone(frames);
        let whole = measure(&pcm, std::slice::from_ref(&(0..frames)));
        let mut spans = uneven(frames);
        spans.extend(uneven(frames).into_iter().take(3));
        assert_bit_exact(series(&measure(&pcm, &spans)), series(&whole));
    }
}

