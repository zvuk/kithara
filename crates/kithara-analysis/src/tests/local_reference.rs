use std::num::NonZeroU32;

use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_fixtures::analysis_fixtures::{LocalPeakCase, local_peak_cases};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
};

use crate::{AnalysisDemand, AnalyzerBuilder, LocalPeakRms, analyzer::Extent};

fn measure(samples: &[f32], step: usize) -> LocalPeakRms {
    let pools = pools();
    let rate = NonZeroU32::new(44_100).expect("fixed rate");
    let spec = AudioSpec::new(ChannelLayout::STEREO, rate);
    let mut pass = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_local_peak_rms()
        .build(
            rate,
            "ffmpeg-local".into(),
            0,
            AnalysisDemand::LOCAL_PEAK_RMS,
        )
        .expect("local pass");
    for (index, pcm) in samples.chunks(step * 2).enumerate() {
        let frames = pcm.len() / 2;
        let chunk = AudioChunk::new(
            AudioChunkInfo {
                spec,
                frame_offset: u64::try_from(index * step).expect("fixture offset"),
                frames: u32::try_from(frames).expect("fixture frames"),
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            },
            sample_buffer(&pools, pcm),
        );
        pass.push(&chunk, &mut Extent::default(), None)
            .expect("fixture PCM");
    }
    pass.settle();
    pass.snapshot(None, true, Some(45_100))
        .expect("local snapshot")
        .local_peak_rms()
        .expect("selected series")
        .clone()
}

#[kithara::test]
fn local_blocks_match_ffmpeg_double_with_exact_tail_and_mapping(
    local_peak_cases: [LocalPeakCase; 3],
) {
    for (kind, (samples, reference)) in local_peak_cases.into_iter().enumerate() {
        let series = measure(&samples, 45_100);
        assert_eq!(series.source_sample_rate().get(), 44_100);
        assert_eq!(series.processed_sample_rate().get(), 176_400);
        assert_eq!(series.processed_frames(), 180_400);
        assert_eq!(series.blocks().len(), 3);
        for (index, (block, (peak, power))) in series.blocks().iter().zip(reference).enumerate() {
            let start = u64::try_from(index).expect("block index") * 88_200;
            assert_eq!(block.range(), start..(start + 88_200).min(180_400));
            for (actual, expected) in [
                (block.peak(), peak),
                (block.power(), power),
                (block.rms(), power.sqrt()),
            ] {
                assert!(
                    (actual - expected).abs() <= 1e-9 * expected.abs(),
                    "fixture {kind} block {index}: {actual} != {expected}"
                );
            }
        }
        assert_eq!(
            series,
            measure(&samples, 997),
            "chunking preserves the filter and sums"
        );
    }
}
