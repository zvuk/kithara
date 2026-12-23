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

/// Gains in dB for a band that must bypass. +3 dB is the rounded DC
/// failure. The other values are interior and end gains of the domain.
const BYPASS_GAINS: [f64; 6] = [3.0, -3.0, 6.0, -6.0, 12.0, -12.0];

/// Rate the EQ prepares at, rate it plays at, the curve, the tone in hertz
/// and the dB the curve lifts that tone.
const SHAPES: [(u32, u32, Curve, f64, f64); 16] = [
    (48_000, 48_000, &[(1, 12.0)], 31.0, 6.0),
    (48_000, 48_000, &[(2, 12.0)], 62.0, 12.0),
    (48_000, 48_000, &[(3, 12.0)], 125.0, 12.0),
    (192_000, 192_000, &[(2, 12.0)], 62.0, 12.0),
    (384_000, 384_000, &[(3, 12.0)], 125.0, 12.0),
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

/// A preamp change, then silence that retires the filter history and a resumed
/// signal give the same output in blocks of any size. A second preamp change
/// glides while the tail is exhausted, so a block that ends there must not end
/// the glide. Only the 513-frame block spans resumption without such an end.
#[kithara::test]
fn graphic_eq_glides_alike_across_silence_in_any_block_size() {
    const FRAMES: usize = 8_000;
    const SILENCE: usize = 1_100;
    const SILENCE_FRAMES: usize = 3_200;
    let changes: [(usize, Curve); 2] = [(1_000, &[(0, 12.0)]), (3_000, &[(0, -12.0)])];
    let mut left = tone(1_000.0, RATE, FRAMES);
    let mut right = tone(8_000.0, RATE, FRAMES);
    left[SILENCE..SILENCE + SILENCE_FRAMES].fill(0.0);
    right[SILENCE..SILENCE + SILENCE_FRAMES].fill(0.0);
    let render_in = |block: usize| {
        let slot = GraphicEqConfig::default();
        let mut eq = slot.prepare(RATE, MAX_RATE, &pools()).expect("prepared");
        let mut out = [vec![0.0; FRAMES], vec![0.0; FRAMES]];
        let [out_left, out_right] = &mut out;
        let mut pending = changes.iter().peekable();
        let mut start = 0;
        let mut exhausted = false;
        while start < FRAMES {
            while let Some((_, curve)) = pending.next_if(|(at, _)| *at == start) {
                set(&mut *eq, curve);
            }
            let due = pending.peek().map_or(FRAMES, |(at, _)| *at);
            let end = FRAMES.min(start + block).min(due);
            let span = start..end;
            let input = [&left[span.clone()], &right[span.clone()]];
            eq.process(input, [&mut out_left[span.clone()], &mut out_right[span]]);
            if end > SILENCE && end <= SILENCE + SILENCE_FRAMES {
                exhausted |= eq.tail_exhausted();
            }
            start = end;
        }
        (out, exhausted)
    };
    let (reference, exhausted) = render_in(1);
    assert!(exhausted, "the tail is not exhausted during the silence");
    for block in [7, 16, 17, 64, 513] {
        let (output, _) = render_in(block);
        let pairs = reference.iter().flatten().zip(output.iter().flatten());
        let drift = pairs.fold(0.0_f32, |drift, (a, b)| drift.max((a - b).abs()));
        assert!(drift <= 1e-6, "{block}-frame blocks drift by {drift}");
    }
}

/// At 192 kHz the 31 Hz shelf cannot hold its design in `f32`: the sums of
/// its coefficients cancel, so a raised band loses the gain it states. The
/// band passes a 31 Hz tone and a steady level unchanged at every gain.
#[kithara::test]
fn graphic_eq_passes_the_lowest_band_unchanged_at_192_khz() {
    let rate = NonZeroU32::new(192_000).expect("a nonzero rate");
    let settle = frames(rate, 0.1);
    let rms = |plane: &[f32]| {
        let power: f32 = plane.iter().map(|s| s * s).sum();
        (power / plane.len().to_f32().expect("frames")).sqrt()
    };
    for value in [12.0, -12.0] {
        let mut eq = GraphicEqConfig::default()
            .prepare(rate, MAX_RATE, &pools())
            .expect("prepared");
        set(&mut *eq, &[(1, value)]);
        let input = tone(31.0, rate, settle + frames(rate, 0.2));
        let silence = vec![0.0; input.len()];
        let [left, right] = render(&mut *eq, [&input, &silence]);
        let lifted = db(rms(&left[settle..]) / rms(&input[settle..]));
        assert!(
            lifted.abs() <= 0.3,
            "31 Hz at {rate} from {value} dB: {lifted} dB"
        );
        assert!(right.iter().all(|s| *s == 0.0), "31 Hz stays left");
        let level = vec![AMPLITUDE.to_f32().expect("bounded"); settle + frames(rate, 0.2)];
        let [steady, _] = render(&mut *eq, [&level, &level]);
        let gained = db(rms(&steady[settle..]) / AMPLITUDE.to_f32().expect("bounded"));
        assert!(
            gained.abs() <= 0.25,
            "a level at {rate} from {value} dB: {gained} dB"
        );
    }
}

/// At 352800 Hz the 62 Hz band cannot hold every gain after its
/// coefficients round to `f32`. At +3 dB the rounded design keeps 0.95 of
/// the DC gain it states. The band passes a 62 Hz tone and a steady level
/// unchanged at every gain, also after a rate change and during a live
/// glide.
#[kithara::test]
fn graphic_eq_passes_the_62_hz_band_unchanged_at_352800_hz() {
    let played = NonZeroU32::new(352_800).expect("a nonzero rate");
    let settle = frames(played, 0.1);
    let rms = |plane: &[f32]| {
        let power: f32 = plane.iter().map(|s| s * s).sum();
        (power / plane.len().to_f32().expect("frames")).sqrt()
    };
    let assert_bypass = |eq: &mut dyn DeckEffect, value: f64| {
        let level = vec![AMPLITUDE.to_f32().expect("bounded"); settle + frames(played, 0.2)];
        let [steady, _] = render(eq, [&level, &level]);
        let gained = db(rms(&steady[settle..]) / AMPLITUDE.to_f32().expect("bounded"));
        assert!(
            gained.abs() <= 0.25,
            "a level at {played} from {value} dB: {gained} dB"
        );
        let input = tone(62.0, played, settle + frames(played, 0.2));
        let silence = vec![0.0; input.len()];
        let [left, _] = render(eq, [&input, &silence]);
        let lifted = db(rms(&left[settle..]) / rms(&input[settle..]));
        assert!(
            lifted.abs() <= 0.3,
            "62 Hz at {played} from {value} dB: {lifted} dB"
        );
    };
    for prepared in [played, RATE] {
        for value in BYPASS_GAINS {
            let mut eq = GraphicEqConfig::default()
                .prepare(prepared, MAX_RATE, &pools())
                .expect("prepared");
            set(&mut *eq, &[(2, value)]);
            eq.update_sample_rate(played);
            assert_bypass(&mut *eq, value);
        }
    }

    for value in [3.0, -3.0] {
        let mut eq = GraphicEqConfig::default()
            .prepare(played, MAX_RATE, &pools())
            .expect("prepared");
        let steady = vec![AMPLITUDE.to_f32().expect("bounded"); settle + frames(played, 0.2)];
        let [before, _] = render(&mut *eq, [&steady[..settle], &steady[..settle]]);
        set(&mut *eq, &[(2, value)]);
        let [after, _] = render(&mut *eq, [&steady[settle..], &steady[settle..]]);
        let output = [before, after].concat();
        let step = output
            .windows(2)
            .fold(0.0_f32, |step, pair| step.max((pair[1] - pair[0]).abs()));
        let last = output.last().copied().expect("a frame");
        let gained = db(last) - db(AMPLITUDE.to_f32().expect("bounded"));
        assert!(step <= 0.005, "{played}: a sample moved by {step}");
        assert!(
            gained.abs() <= 0.25,
            "a live level at {played} from {value} dB: {gained} dB"
        );

        let mut eq = GraphicEqConfig::default()
            .prepare(played, MAX_RATE, &pools())
            .expect("prepared");
        let input = tone(62.0, played, settle + frames(played, 0.2));
        let silence = vec![0.0; input.len()];
        let _ = render(&mut *eq, [&input[..settle], &silence[..settle]]);
        set(&mut *eq, &[(2, value)]);
        let [left, right] = render(&mut *eq, [&input[settle..], &silence[settle..]]);
        let tail = frames(played, 0.1);
        let lifted = db(rms(&left[tail..]) / rms(&input[settle + tail..]));
        assert!(
            lifted.abs() <= 0.3,
            "a live 62 Hz tone at {played} from {value} dB: {lifted} dB"
        );
        assert!(right.iter().all(|s| *s == 0.0), "62 Hz stays left");
    }

    let mut eq = GraphicEqConfig::default()
        .prepare(played, MAX_RATE, &pools())
        .expect("prepared");
    set(&mut *eq, &[(2, 12.0)]);
    eq.update_sample_rate(RATE);
    let settle = frames(RATE, 0.1);
    let input = tone(62.0, RATE, settle + frames(RATE, 0.2));
    let silence = vec![0.0; input.len()];
    let [left, right] = render(&mut *eq, [&input, &silence]);
    let lifted = db(rms(&left[settle..]) / rms(&input[settle..]));
    assert!(
        (lifted - 12.0).abs() <= 0.3,
        "62 Hz at {RATE} after {played}: {lifted} dB"
    );
    assert!(right.iter().all(|s| *s == 0.0), "62 Hz stays left");
}

/// A band that was raised and then returns to its flat gain keeps the design
/// of that gain, so its section never drops its history and no sample steps.
/// The level is high so that a dropped history shows as a step.
#[kithara::test]
fn graphic_eq_returns_a_raised_band_to_flat_without_a_step() {
    for rate in [44_100, 48_000, 96_000, 192_000, 384_000] {
        let rate = NonZeroU32::new(rate).expect("a nonzero rate");
        let steady = vec![0.4_f32; frames(rate, 0.1)];
        for index in 1..=10 {
            for value in [12.0, -12.0] {
                let mut eq = GraphicEqConfig::default()
                    .prepare(rate, MAX_RATE, &pools())
                    .expect("prepared");
                set(&mut *eq, &[(index, value)]);
                let _ = render(&mut *eq, [&steady, &steady]);
                set(&mut *eq, &[(index, 0.0)]);
                let [flat, _] = render(&mut *eq, [&steady, &steady]);
                let step = flat
                    .windows(2)
                    .fold(0.0_f32, |step, pair| step.max((pair[1] - pair[0]).abs()));
                assert!(
                    step <= 0.005,
                    "{rate} Hz band {index} from {value} dB: a sample moved by {step}"
                );
            }
        }
    }
}
