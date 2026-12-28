#![cfg(all(feature = "resample-glide", not(target_arch = "wasm32")))]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot, VecKey};
use kithara_resampler::{
    ResamplerBackend, ResamplerMode, ResamplerOptions, ResamplerSettings, glide::GlideBackend,
};
use kithara_sample::Sample;
use kithara_test_utils::{
    kithara,
    memory::{Counting, measure},
};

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
}
