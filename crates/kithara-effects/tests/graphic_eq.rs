#![forbid(unsafe_code)]

//! Public graphic EQ contract.
//!
//! A band raised by 12 dB lifts a tone at its centre by 12 dB. A shelf lifts
//! a tone at its corner by half that. The preamp scales the whole curve. A
//! band that the rate cannot hold at every gain passes its tone unchanged,
//! also after a rate change. Silence then ends the tail. A live curve moves
//! a steady signal without a step, and the block size does not change the
//! output.

use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_effects::{DeckEffect, FxParamChange, FxSlot, graphic_eq::GraphicEqConfig};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive as _;

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");
const MAX_RATE: NonZeroU32 = NonZeroU32::new(384_000).expect("a nonzero rate");
const BLOCK: usize = 512;
const AMPLITUDE: f64 = 0.1;

/// Parameter indices and their values in dB.
type Curve = &'static [(usize, f64)];

/// Rate the EQ prepares at, rate it plays at, the curve, the tone in hertz
/// and the dB the curve lifts that tone.
const SHAPES: [(u32, u32, Curve, f64, f64); 14] = [
    (48_000, 48_000, &[(1, 12.0)], 31.0, 6.0),
    (48_000, 48_000, &[(2, 12.0)], 62.0, 12.0),
    (48_000, 48_000, &[(3, 12.0)], 125.0, 12.0),
    (48_000, 48_000, &[(4, 12.0)], 250.0, 12.0),
    (48_000, 48_000, &[(5, 12.0)], 500.0, 12.0),
    (48_000, 48_000, &[(6, 12.0)], 1_000.0, 12.0),
    (48_000, 48_000, &[(7, 12.0)], 2_000.0, 12.0),
    (48_000, 48_000, &[(8, 12.0)], 4_000.0, 12.0),
    (48_000, 48_000, &[(9, 12.0)], 8_000.0, 12.0),
    (48_000, 48_000, &[(10, 12.0)], 16_000.0, 6.0),
    (48_000, 48_000, &[(6, 6.0), (0, -6.0)], 1_000.0, 0.0),
    (32_000, 32_000, &[(10, 12.0)], 12_000.0, 0.0),
    (48_000, 384_000, &[(1, 12.0)], 31.0, 0.0),
    (384_000, 48_000, &[(1, 12.0)], 31.0, 6.0),
];

fn tone(hz: f64, rate: NonZeroU32, frames: usize) -> Vec<f32> {
    let rate = f64::from(rate.get());
    let sample = |n: usize| AMPLITUDE * (TAU * hz * n.to_f64().expect("frame") / rate).sin();
    (0..frames)
        .map(|n| sample(n).to_f32().expect("bounded"))
        .collect()
}

/// Frames of `seconds` at `rate`.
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

/// Each row sets its curve at rest, changes the rate and plays its tone on
/// the left for 0.1 s before 0.2 s count.
#[kithara::test]
fn graphic_eq_shapes_tones_at_each_rate() {
    let mut last = None;
    for (prepared, played, curve, hz, lift) in SHAPES {
        let prepared = NonZeroU32::new(prepared).expect("a nonzero rate");
        let played = NonZeroU32::new(played).expect("a nonzero rate");
        let slot = GraphicEqConfig::default();
        let mut eq = slot
            .prepare(prepared, MAX_RATE, &pools())
            .expect("prepared");
        set(&mut *eq, curve);
        eq.update_sample_rate(played);
        let settle = frames(played, 0.1);
        let input = tone(hz, played, settle + frames(played, 0.2));
        let silence = vec![0.0; input.len()];
        let [left, right] = render(&mut *eq, [&input, &silence]);
        let rms = |plane: &[f32]| {
            let power = plane.iter().map(|s| s * s).sum::<f32>();
            (power / plane.len().to_f32().expect("frames")).sqrt()
        };
        let lifted = db(rms(&left[settle..]) / rms(&input[settle..]));
        assert!(
            (lifted - lift).abs() <= 0.3,
            "{hz} Hz at {played}: {lifted} dB"
        );
        assert!(right.iter().all(|s| *s == 0.0), "{hz} Hz stays left");
        last = Some(eq);
    }

    let mut eq = last.expect("a row");
    let silence = [0.0; BLOCK];
    let drained = (0..100).any(|_| {
        let _ = render(&mut *eq, [&silence, &silence]);
        eq.tail_exhausted()
    });
    assert!(drained, "silence ends the tail");
}

/// At 48 kHz one batch raises the preamp and every band by 12 dB on a steady
/// signal, and the output rises without a step. At 384 kHz the 31 Hz shelf
/// passes the signal unchanged at every gain: a batch that raises the preamp
/// and that shelf lifts the signal by the preamp alone, also without a step.
#[kithara::test]
fn graphic_eq_moves_a_live_curve_without_a_step() {
    let every: Vec<_> = (0..=10).map(|index| (index, 12.0)).collect();
    let low: Curve = &[(0, 12.0), (1, 12.0)];
    for (rate, curve, rise) in [(48_000, &every[..], 24.0), (384_000, low, 12.0)] {
        let rate = NonZeroU32::new(rate).expect("a nonzero rate");
        let mut eq = GraphicEqConfig::default()
            .prepare(rate, MAX_RATE, &pools())
            .expect("prepared");
        let settle = frames(rate, 0.1);
        let steady = vec![AMPLITUDE.to_f32().expect("bounded"); settle + frames(rate, 0.2)];
        let [before, _] = render(&mut *eq, [&steady[..settle], &steady[..settle]]);
        set(&mut *eq, curve);
        let [after, _] = render(&mut *eq, [&steady[settle..], &steady[settle..]]);
        let output = [before, after].concat();
        let step = output
            .windows(2)
            .fold(0.0_f32, |step, pair| step.max((pair[1] - pair[0]).abs()));
        let risen = output.last().copied().unwrap_or_default();
        let risen = db(risen) - db(0.1);
        assert!(step <= 0.005, "{rate}: a sample moved by {step}");
        assert!((risen - rise).abs() <= 0.25, "{rate}: rose {risen} dB");
    }
}

/// A curve change at frame 1 000 and a second one mid-glide at frame 3 000
/// give the same output in blocks of any size.
#[kithara::test]
fn graphic_eq_glides_alike_in_any_block_size() {
    const FRAMES: usize = 6_000;
    let changes: [(usize, Curve); 2] = [
        (1_000, &[(0, -6.0), (2, 12.0), (6, -12.0)]),
        (3_000, &[(2, -12.0), (10, 12.0)]),
    ];
    let low = tone(62.0, RATE, FRAMES).into_iter();
    let left: Vec<_> = low
        .zip(tone(1_000.0, RATE, FRAMES))
        .map(|(a, b)| a + b)
        .collect();
    let right = tone(8_000.0, RATE, FRAMES);
    let render_in = |block: usize| {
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
    let reference = render_in(1);
    for block in [7, 16, 17, 64, 513] {
        let output = render_in(block);
        let pairs = reference.iter().flatten().zip(output.iter().flatten());
        let drift = pairs.fold(0.0_f32, |drift, (a, b)| drift.max((a - b).abs()));
        assert!(drift <= 1e-6, "{block}-frame blocks drift by {drift}");
    }
}
