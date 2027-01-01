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
    let mut beat = builder
        .take_detector()
        .expect("the fixture detector builds");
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
    use std::ops::Range;

    use kithara_test_fixtures::analysis_fixtures::LocalPcm;
    use kithara_test_utils::{bufpool::pools, kithara};
    use num_traits::ToPrimitive;

    use super::super::ingest::local_peak_rms::{CHANNELS, RATE, chunk, open, series};
    use crate::{TrackAnalysis, analyzer::Extent};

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

    #[kithara::test]
    fn contiguous_chunks_match_one_chunk_bit_exact() {
        let frames = u64::from(RATE) + 11_025;
        let pcm = LocalPcm::Half.frames(frames);
        let whole = measure(&pcm, std::slice::from_ref(&(0..frames)));
        let chunked = measure(&pcm, &uneven(frames));
        assert_eq!(series(&chunked), series(&whole));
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
        let pcm = LocalPcm::Half.frames(frames);
        let whole = measure(&pcm, std::slice::from_ref(&(0..frames)));
        let mut spans = uneven(frames);
        spans.extend(uneven(frames).into_iter().take(3));
        assert_eq!(series(&measure(&pcm, &spans)), series(&whole));
    }
}
