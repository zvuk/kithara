use std::{f64::consts::PI, num::NonZeroU32};

use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
};
use num_traits::ToPrimitive;

use crate::{AnalysisDemand, AnalyzerBuilder, LocalPeakRms, analyzer::Extent};

/// `FFmpeg` 9.1, `libswresample` 7.6.100. Native `f32`, stereo, 44100 Hz, 45100 frames.
/// `aresample=176400:resampler=swr:filter_size=64:phase_shift=10:linear_interp=1:`
/// `exact_rational=1:cutoff=0.97:filter_type=kaiser:kaiser_beta=9:internal_sample_fmt=dblp`
/// Output: `pcm_f64le`. Blocks: 88200, 88200, 4000 frames. Power divides by `B*C`.
/// The fixed relative tolerance is 1e-9, below the required 0.1 dB gate.
const REFERENCES: [[(f64, f64); 3]; 3] = [
    [
        (1.5004654041210534, 1.1250012409393872),
        (0.12557340793354954, 0.007812522252811958),
        (0.12500054536377742, 0.007788459710562465),
    ],
    [(1.0, 2.7971349312383964e-5), (0.0, 0.0), (0.0, 0.0)],
    [
        (0.9972038269042969, 0.4515264209708317),
        (0.9972038269042969, 0.4515964102034589),
        (2.4083373213418025, 0.4545727464070414),
    ],
];

fn measure(kind: usize, step: usize) -> LocalPeakRms {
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
    let samples: Vec<f32> = (0..45_100)
        .flat_map(|frame| {
            let n = f64::from(frame);
            let value = match kind {
                0 => {
                    (2.0 * PI * 1000.0 * n / 44_100.0).sin()
                        * if frame < 22_050 { 1.5 } else { 0.125 }
                }
                1 => {
                    if frame == 0 {
                        1.0
                    } else {
                        0.0
                    }
                }
                _ => (2.0 * PI * 21_000.0 * n / 44_100.0).sin(),
            }
            .to_f32()
            .expect("finite fixture");
            [value, if kind == 0 { -value } else { value }]
        })
        .collect();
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
fn local_blocks_match_ffmpeg_double_with_exact_tail_and_mapping() {
    for (kind, reference) in REFERENCES.iter().enumerate() {
        let series = measure(kind, 45_100);
        assert_eq!(series.source_sample_rate().get(), 44_100);
        assert_eq!(series.processed_sample_rate().get(), 176_400);
        assert_eq!(series.processed_frames(), 180_400);
        assert_eq!(series.blocks().len(), 3);
        for (index, (block, &(peak, power))) in series.blocks().iter().zip(reference).enumerate() {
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
            measure(kind, 997),
            "chunking preserves the filter and sums"
        );
    }
}
