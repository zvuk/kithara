use kithara_test_utils::{bufpool::pools, kithara};

use super::{Fft, FftLen, ShortTime};

#[kithara::test]
fn edits_follow_completed_hops_across_empty_and_partial_blocks() {
    let fft = Fft::new(FftLen::new(16).expect("valid length")).expect("FFT setup");
    let mut kernel = ShortTime::new(fft, &pools()).expect("stream buffers fit");
    let mut calls = 0_usize;
    let mut processed = 0_usize;
    for frames in [0, 1, 2, 1, 4, 3, 1, 0, 19] {
        kernel
            .process(&vec![0.25; frames], &mut vec![0.0; frames], |_| {
                calls = calls.saturating_add(1);
            })
            .expect("equal slices");
        processed = processed.saturating_add(frames);
        assert_eq!(calls, processed / 4);
    }
    kernel.reset();
    kernel
        .process(&[0.0; 3], &mut [1.0; 3], |_| {
            calls = calls.saturating_add(1);
        })
        .expect("equal slices");
    assert_eq!(calls, processed / 4);
}

#[kithara::test]
fn rebinding_edit_planes_preserves_the_spectrum_and_hop_clock() {
    let fft = Fft::new(FftLen::new(16).expect("valid length")).expect("FFT setup");
    let mut kernel = ShortTime::new(fft, &pools()).expect("stream buffers fit");
    let input = [0.25; 32];
    let mut expected = [0.0; 32];
    kernel
        .process(&input, &mut expected, |_| {})
        .expect("equal slices");

    for _ in 0..2 {
        kernel.reset();
        let mut output = [0.0; 32];
        let mut calls = 0_usize;
        for (input, output) in input.chunks(7).zip(output.chunks_mut(7)) {
            kernel
                .process(input, output, |mut planes: [&mut [f32]; 2]| {
                    assert_eq!(planes[0].len(), 9);
                    assert_eq!(planes[1].len(), 9);
                    planes.swap(0, 1);
                    planes[0] = &mut [];
                    planes[1] = &mut [];
                    assert!(planes.iter().all(|plane| plane.is_empty()));
                    calls = calls.saturating_add(1);
                })
                .expect("rebinding cannot replace the owned spectrum");
        }
        assert_eq!(calls, 8);
        assert_eq!(output, expected);
    }
}
