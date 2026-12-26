use std::num::NonZeroU32;

use kithara_test_utils::kithara;

use super::Dynamics;

fn recover(state: &mut Dynamics, hz: u32, bpm: u32, millis: u32, blocks: &[u32]) -> f64 {
    let seconds = 30.0 / f64::from(bpm);
    let initial = state.reduction.applied();
    let frames = hz * millis / 1000;
    let mut elapsed = 0;
    for block in blocks.iter().cycle() {
        state.set_half_beat(seconds);
        let end = frames.min(elapsed + block);
        for _ in elapsed..end {
            let _ = state.gain(0.1, 1.0).expect("below threshold");
        }
        elapsed = end;
        let expected = initial * 10.0_f64.powf(-f64::from(elapsed) / (f64::from(hz) * seconds));
        assert!((state.reduction.applied() - expected).abs() < 1e-9);
        if elapsed == frames {
            break;
        }
    }
    state.reduction.applied()
}

#[kithara::test]
#[case(44_100)]
#[case(48_000)]
#[case(96_000)]
fn master_release_tracks_elapsed_beats_across_blocks(#[case] hz: u32) {
    let rate = NonZeroU32::new(hz).expect("fixture rate");
    for blocks in [&[64][..], &[37, 64, 13, 50, 1, 63]] {
        for (bpm, millis, expected) in [
            (100, 300, 0.60),
            (125, 240, 0.60),
            (150, 200, 0.60),
            (100, 150, 1.90),
        ] {
            let mut state = Dynamics::new(rate).expect("fixture dynamics");
            for _ in 0..hz / 2 {
                let _ = state.gain(1.0, 1.0).expect("full reduction");
            }
            assert!((state.reduction.applied() - 6.0).abs() < 0.05);
            let residual = recover(&mut state, hz, bpm, millis, blocks);
            assert!((residual - expected).abs() <= 0.05);
            if millis == 150 {
                let after = recover(&mut state, hz, 150, 200, blocks);
                assert!((after - 0.19).abs() <= 0.05);
            }
        }
    }
}
