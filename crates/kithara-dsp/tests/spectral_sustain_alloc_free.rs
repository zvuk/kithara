#![cfg(all(not(target_arch = "wasm32"), feature = "spectrum"))]
#![forbid(unsafe_code)]

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_dsp::spectrum::{Fft, FftLen, HopFraction, SpectralSustain, SpectrumError};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive;

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

fn tone(len: usize) -> Vec<f32> {
    const TONE_GAIN: f32 = 0.5;
    const TONE_STEP: f32 = 0.07;

    (0..len)
        .map(|n| (n.to_f32().expect("frame index fits f32") * TONE_STEP).sin() * TONE_GAIN)
        .collect()
}

#[kithara::test(native)]
fn spectral_sustain_never_allocates_after_construction() {
    const BLOCKS: [usize; 8] = [0_usize, 1, 7, 255, 256, 257, 1024, 4096];
    const HOPS: [HopFraction; 2] = [HopFraction::Half, HopFraction::Quarter];
    const LENGTHS: [usize; 3] = [2048_usize, 4096, 8192];
    const SCRUB: usize = 16_384;
    const SCRUB_FRAMES: usize = 1024;
    const SEED: u64 = 1;
    const WINDOW: usize = 8192;

    let region = pools();
    let mut kernels = Vec::with_capacity(LENGTHS.len() * HOPS.len());
    for &len in &LENGTHS {
        for hop_fraction in HOPS {
            let fft = Fft::new(FftLen::new(len).expect("FFT length")).expect("FFT builds");
            kernels
                .push(SpectralSustain::new(fft, hop_fraction, SEED, &region).expect("kernel fits"));
        }
    }
    let window = tone(WINDOW);
    let scrub_source = tone(SCRUB);
    let mut output = vec![0.0_f32; WINDOW];
    assert_no_alloc(|| {
        for kernel in &mut kernels {
            let len = kernel.size().get();
            let window_n = window.get(..len).expect("window covers the FFT");
            let hops = len / kernel.hop();
            for _ in 0..hops {
                kernel.step_hop(window_n).expect("hop window matches");
            }
            for frames in BLOCKS {
                let out = output.get_mut(..frames).expect("output covers the block");
                kernel.process(window_n, out).expect("block fits");
            }
            kernel
                .process_with(
                    output
                        .get_mut(..SCRUB_FRAMES)
                        .expect("output covers the scrub block"),
                    |offset, frame| {
                        let end = offset.saturating_add(frame.len());
                        if let Some(src) = scrub_source.get(offset..end) {
                            frame.copy_from_slice(src);
                        }
                    },
                )
                .expect("scrub fits");
            assert_eq!(
                kernel.process(
                    window.get(..15).expect("short window"),
                    output.get_mut(..16).expect("short output"),
                ),
                Err(SpectrumError::Shape)
            );
            kernel.reset();
            let out = output.get_mut(..len).expect("output covers the FFT");
            kernel.process(window_n, out).expect("reset process");
        }
    });
    assert!(output.iter().all(|sample| sample.is_finite()));
    assert!(output.iter().any(|sample| *sample != 0.0));
}
