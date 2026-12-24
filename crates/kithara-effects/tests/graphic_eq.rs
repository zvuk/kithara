#![forbid(unsafe_code)]

//! Public graphic EQ contract.
//!
//! The preamp scales the whole curve. A live curve moves a steady signal
//! without a step, an edit sounds on its own frame, and the block size does
//! not change the output. `master_eq.rs` holds the response of each band.

use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_effects::{DeckEffect, FxParamChange, FxSlot, graphic_eq::GraphicEqConfig};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive as _;

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");
const MAX_RATE: NonZeroU32 = NonZeroU32::new(384_000).expect("a nonzero rate");
const BLOCK: usize = 512;
const AMPLITUDE: f64 = 0.1;

type Curve = &'static [(usize, f64)];

fn tone(hz: f64, rate: NonZeroU32, frames: usize) -> Vec<f32> {
    let rate = f64::from(rate.get());
    let sample = |n: usize| AMPLITUDE * (TAU * hz * n.to_f64().expect("frame") / rate).sin();
    (0..frames)
        .map(|n| sample(n).to_f32().expect("bounded"))
        .collect()
}

fn frames(rate: NonZeroU32, seconds: f64) -> usize {
    (f64::from(rate.get()) * seconds)
        .to_usize()
        .expect("frames")
}

fn render(eq: &mut dyn DeckEffect, [left, right]: [&[f32]; 2]) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0; left.len()], vec![0.0; right.len()]];
    let [out_left, out_right] = &mut out;
    let planes = left.chunks(BLOCK).zip(right.chunks(BLOCK));
    let outputs = out_left.chunks_mut(BLOCK).zip(out_right.chunks_mut(BLOCK));
    for ((l, r), (wet_l, wet_r)) in planes.zip(outputs) {
        eq.process([l, r], [wet_l, wet_r]);
    }
    out
}

fn db(ratio: f32) -> f64 {
    20.0 * f64::from(ratio).log10()
}

fn set(eq: &mut dyn DeckEffect, changes: &[(usize, f64)]) {
    for &(index, value) in changes {
        eq.set(FxParamChange { index, value });
    }
}

/// The largest move of `plane` from one sample to the next.
fn step(plane: &[f32]) -> f32 {
    let steps = plane.windows(2).map(|w| (w[1] - w[0]).abs());
    steps.fold(0.0, f32::max)
}

/// The sharpest bend of `plane` at one sample. A step bends it by its height,
/// and a glide by the change of its slope.
fn bend(plane: &[f32]) -> f32 {
    let bends = plane.windows(3).map(|w| (w[0] - 2.0 * w[1] + w[2]).abs());
    bends.fold(0.0, f32::max)
}

/// One batch raises the preamp and every band by 12 dB on a steady signal,
/// and another returns them to 0 dB. The output rises and falls without a
/// step or a sharp bend. The preamp and the 31 Hz shelf alone move it by as
/// much, also at a high rate.
#[kithara::test]
fn graphic_eq_moves_a_live_curve_without_a_step() {
    for (rate, moved) in [(44_100, 0..=10), (48_000, 0..=10), (384_000, 0..=1)] {
        let rate = NonZeroU32::new(rate).expect("a nonzero rate");
        let mut eq = GraphicEqConfig::default()
            .prepare(rate, MAX_RATE, &pools())
            .expect("prepared");
        let steady = vec![AMPLITUDE.to_f32().expect("bounded"); frames(rate, 0.25)];
        let mut output = Vec::new();
        for (gain, risen) in [(0.0, 0.0), (12.0, 24.0), (0.0, 0.0)] {
            let curve: Vec<_> = moved.clone().map(|index| (index, gain)).collect();
            set(&mut *eq, &curve);
            output.extend(render(&mut *eq, [&steady, &steady]).concat());
            output.truncate(output.len() - steady.len());
            let rose = db(output[output.len() - 1]) - db(0.1);
            assert!((rose - risen).abs() <= 0.25, "{rate}: rose {rose} dB");
        }
        let (step, bend) = (step(&output), bend(&output));
        assert!(step <= 0.005, "{rate}: a sample moved by {step}");
        assert!(bend <= 0.0012, "{rate}: a bend of {bend}");
    }
}

/// A curve change at frame 1 000 and a second one mid-glide at frame 3 001
/// sound on their frames and give the same output in blocks of any size.
#[kithara::test]
fn graphic_eq_glides_alike_in_any_block_size() {
    const FRAMES: usize = 6_000;
    let changes: [(usize, Curve); 2] = [
        (1_000, &[(0, -6.0), (2, 12.0), (6, -12.0)]),
        (3_001, &[(2, -12.0), (10, 12.0)]),
    ];
    let low = tone(62.0, RATE, FRAMES).into_iter();
    let left: Vec<_> = low
        .zip(tone(1_000.0, RATE, FRAMES))
        .map(|(a, b)| a + b)
        .collect();
    let right = tone(8_000.0, RATE, FRAMES);
    let render_in = |block: usize, changes: &[(usize, Curve)]| {
        let slot = GraphicEqConfig::default();
        let mut eq = slot.prepare(RATE, MAX_RATE, &pools()).expect("prepared");
        let mut out = [vec![0.0; FRAMES], vec![0.0; FRAMES]];
        let [out_left, out_right] = &mut out;
        let mut pending = changes.iter().peekable();
        let mut start = 0;
        while start < FRAMES {
            while let Some((_, curve)) = pending.next_if(|(at, _)| *at == start) {
                set(&mut *eq, curve);
            }
            let due = pending.peek().map_or(FRAMES, |(at, _)| *at);
            let end = FRAMES.min(start + block).min(due);
            let span = start..end;
            let input = [&left[span.clone()], &right[span.clone()]];
            eq.process(input, [&mut out_left[span.clone()], &mut out_right[span]]);
            start = end;
        }
        out
    };
    let reference = render_in(1, &changes);
    for (edits, (at, _)) in changes.iter().enumerate() {
        let without = render_in(1, &changes[..edits]);
        let differs = reference[0]
            .iter()
            .zip(&without[0])
            .position(|(a, b)| a != b);
        assert_eq!(differs, Some(*at), "the edit sounds on its frame");
    }
    for block in [7, 16, 17, 64, 513] {
        let output = render_in(block, &changes);
        let pairs = reference.iter().flatten().zip(output.iter().flatten());
        let drift = pairs.fold(0.0_f32, |drift, (a, b)| drift.max((a - b).abs()));
        assert!(drift <= 1e-6, "{block}-frame blocks drift by {drift}");
    }
}

/// A band that was raised and then returns to its flat gain moves no sample
/// by a step and does not bend, from the last frame before the edit. The level
/// is high so that a dropped history shows. Then the input passes bit for bit.
#[kithara::test]
fn graphic_eq_returns_a_raised_band_to_flat_without_a_step() {
    for rate in [44_100, 48_000, 96_000, 192_000, 384_000] {
        let rate = NonZeroU32::new(rate).expect("a nonzero rate");
        let steady = vec![0.4_f32; frames(rate, 0.125)];
        let clicks: Vec<_> = [0.4, -0.3, 0.2].into_iter().cycle().take(BLOCK).collect();
        for index in 1..=10 {
            for value in [12.0, -12.0] {
                let mut eq = GraphicEqConfig::default()
                    .prepare(rate, MAX_RATE, &pools())
                    .expect("prepared");
                set(&mut *eq, &[(index, value)]);
                let [moved, _] = render(&mut *eq, [&steady, &steady]);
                set(&mut *eq, &[(index, 0.0)]);
                let [flat, _] = render(&mut *eq, [&steady, &steady]);
                let output = [&moved[moved.len() - 2..], &flat].concat();
                let (step, bend) = (step(&output), bend(&output));
                assert!(
                    step <= 0.005 && bend <= 0.0001,
                    "{rate} Hz band {index} from {value} dB: a step of {step}, a bend of {bend}"
                );
                let [passed, _] = render(&mut *eq, [&clicks, &clicks]);
                assert_eq!(passed, clicks, "{rate} Hz band {index} from {value} dB");
            }
        }
    }
}
