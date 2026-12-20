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
