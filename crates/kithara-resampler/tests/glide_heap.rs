#![cfg(all(feature = "resample-glide", not(target_arch = "wasm32")))]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot, VecKey};
use kithara_resampler::{
    Resampler, ResamplerBackend, ResamplerMode, ResamplerOptions, ResamplerSettings,
    glide::GlideBackend,
};
use kithara_sample::Sample;
use kithara_test_utils::{
    kithara,
    memory::{Counting, measure},
};
use num_traits::ToPrimitive;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Pool)]
struct GlidePools {
    history: PoolSlot<VecKey<i128, 8>>,
    positions: PoolSlot<VecKey<(usize, f64), 8>>,
    output: PoolSlot<VecKey<Sample<i64>, 8>>,
}

#[kithara::test(native)]
fn typed_exact_span_reuses_storage_across_cutoff_changes() {
    let config = PoolConfig::builder().max_buffers(64).build();
    let pools = GlidePools::builder(OverallBudget(4 * 1024 * 1024))
        .history(config)
        .positions(config)
        .output(config)
        .build()
        .expect("Glide pools");
    let settings = ResamplerSettings::builder()
        .channels(NonZeroUsize::new(2).expect("stereo"))
        .mode(ResamplerMode::VariableRatio {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            initial_ratio: 1.0,
            glide: None,
        })
        .options(ResamplerOptions::builder().chunk_size(128).build())
        .pools(pools)
        .build();
    let backend = GlideBackend::new().for_sample::<Sample<i64>>();
    let mut stream = backend.build(&settings).expect("typed stream");
    let inputs = [1_i64 << 60, (1_i64 << 60) + 1]
        .map(|code| [Sample::<i64>::new(code).expect("level"); 128]);
    let mut outputs = [[Sample::<i64>::new(0).expect("silence"); 128]; 2];
    for frames in [128, 97, 64, 32, 127, 128] {
        let mut dst = outputs.each_mut().map(|plane| &mut plane[..frames]);
        let (result, heap) = measure(|| {
            stream.process_exact_span(
                &inputs.each_ref().map(<[Sample<i64>; 128]>::as_slice),
                &mut dst,
            )
        });
        result.expect("exact span");
        assert_eq!(heap.peak, 0);
        let [left, right] = dst;
        for (a, b) in left.iter().zip(right.iter()) {
            assert_eq!(b.get() - a.get(), 1, "adjacent levels at {frames} frames");
        }
    }
    stream.reset();
    assert_eq!(stream.output_delay(), 0);
    let scale = 2.0_f64.powi(60);
    let tones = [1_500.0, 18_000.0].map(|hz| {
        std::array::from_fn::<_, 128, _>(|i| {
            let time = i.to_f64().expect("frame") / 48_000.0;
            let value = (std::f64::consts::TAU * hz * time).sin() * scale;
            Sample::<i64>::new(value.round().to_i64().expect("bounded tone")).expect("sample")
        })
    });
    let src = tones.each_ref().map(<[Sample<i64>; 128]>::as_slice);
    for _ in 0..2 {
        let mut dst = outputs.each_mut().map(|plane| &mut plane[..64]);
        let (result, heap) = measure(|| stream.process_exact_span(&src, &mut dst));
        result.expect("downsample");
        assert_eq!(heap.peak, 0);
    }
    let [pass, stop] = outputs.map(|plane| {
        plane[..64]
            .iter()
            .map(|x| (x.get().to_f64().expect("level") / scale).powi(2))
            .sum::<f64>()
            / 64.0
    });
    assert!((0.49..0.51).contains(&pass), "1.5 kHz power {pass}");
    assert!(stop < pass * 0.02, "18 kHz power {stop}");
}
