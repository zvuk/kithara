#![forbid(unsafe_code)]

//! Public graphic EQ contract.
//!
//! A band raised by 12 dB lifts a tone at its centre by 12 dB. A shelf lifts
//! a tone at its corner by half that. A 1 kHz tone reads on the 1 kHz band
//! and follows its gain and the preamp. Silence then ends the tail. A live
//! curve moves a steady signal without a step. After the switch rests, no
//! level from before the rest reads again.

use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_effects::{
    DeckEffect, FxParamChange, FxSlot, Switch,
    graphic_eq::{BANDS, GraphicEqConfig, band_levels},
};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive as _;

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");
const BLOCK: usize = 512;
/// Frames a tone plays before its level counts.
const SETTLE: usize = 4_800;
/// Frames whose level counts: more than six periods of the lowest band.
const MEASURE: usize = 9_600;
const AMPLITUDE: f64 = 0.1;
/// Each band centre and the dB a 12 dB raise of that band gives a tone there.
const SHAPES: [(f64, f64); BANDS] = [
    (31.0, 6.0),
    (62.0, 12.0),
    (125.0, 12.0),
    (250.0, 12.0),
    (500.0, 12.0),
    (1_000.0, 12.0),
    (2_000.0, 12.0),
    (4_000.0, 12.0),
    (8_000.0, 12.0),
    (16_000.0, 6.0),
];
/// The 1 kHz band in the levels.
const KILOHERTZ: usize = 5;

fn tone(hz: f64, rate: NonZeroU32, frames: usize) -> Vec<f32> {
    let rate = f64::from(rate.get());
    let sample = |n: usize| AMPLITUDE * (TAU * hz * n.to_f64().expect("frame") / rate).sin();
    (0..frames)
        .map(|n| sample(n).to_f32().expect("bounded"))
        .collect()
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

#[kithara::test]
fn graphic_eq_shapes_tones_and_reads_band_peaks() {
    let silence = vec![0.0; SETTLE + MEASURE];
    for (band, (hz, gain)) in SHAPES.into_iter().enumerate() {
        let slot = GraphicEqConfig::default();
        let mut eq = slot.prepare(RATE, RATE, &pools()).expect("prepared");
        set(&mut *eq, &[(band + 1, 12.0)]);
        let input = tone(hz, RATE, SETTLE + MEASURE);
        let [left, right] = render(&mut *eq, [&input, &silence]);
        let rms = |plane: &[f32]| {
            let power = plane.iter().map(|s| s * s).sum::<f32>();
            (power / MEASURE.to_f32().expect("frames")).sqrt()
        };
        let reference = AMPLITUDE.to_f32().expect("bounded") * std::f32::consts::FRAC_1_SQRT_2;
        let lift = db(rms(&left[SETTLE..]) / reference);
        assert!((lift - gain).abs() <= 0.3, "{hz} Hz lifts {lift} dB");
        assert!(right.iter().all(|s| *s == 0.0), "{hz} Hz stays left");
    }

    let (writer, reader) = band_levels();
    let slot = GraphicEqConfig::builder().levels(writer).build();
    let mut eq = slot.prepare(RATE, RATE, &pools()).expect("prepared");
    let input = tone(1_000.0, RATE, SETTLE + MEASURE);
    let mut flat = None;
    for (changes, lift) in [
        (vec![], 0.0),
        (vec![(KILOHERTZ + 1, 6.0)], 6.0),
        (vec![(0, -6.0)], 0.0),
    ] {
        set(&mut *eq, &changes);
        let _ = render(&mut *eq, [&silence[..SETTLE], &input[..SETTLE]]);
        let _ = reader.take();
        let _ = render(&mut *eq, [&silence[SETTLE..], &input[SETTLE..]]);
        let levels = reader.take();
        let peak = levels[KILOHERTZ];
        let dominates = (0..BANDS).all(|band| band == KILOHERTZ || levels[band] < peak);
        assert!(dominates, "{levels:?}");
        let flat = *flat.get_or_insert(peak);
        assert!(
            (db(peak / flat) - lift).abs() <= 0.25,
            "{changes:?}: {levels:?}"
        );
    }

    let drained = (0..100).any(|_| {
        let _ = render(&mut *eq, [&silence[..BLOCK], &silence[..BLOCK]]);
        eq.tail_exhausted()
    });
    assert!(drained, "silence ends the tail");
}

/// One batch raises the preamp and every band by 12 dB on a steady signal.
/// The output rises from 0.1 to 1.58 without a step.
#[kithara::test]
fn graphic_eq_moves_a_live_curve_without_a_step() {
    let mut eq = GraphicEqConfig::default()
        .prepare(RATE, RATE, &pools())
        .expect("prepared");
    let steady = vec![AMPLITUDE.to_f32().expect("bounded"); SETTLE + MEASURE];
    let [before, _] = render(&mut *eq, [&steady[..SETTLE], &steady[..SETTLE]]);
    let raise: Vec<_> = (0..=BANDS).map(|index| (index, 12.0)).collect();
    set(&mut *eq, &raise);
    let [after, _] = render(&mut *eq, [&steady[SETTLE..], &steady[SETTLE..]]);
    let output = [before, after].concat();
    let step = output
        .windows(2)
        .fold(0.0_f32, |step, pair| step.max((pair[1] - pair[0]).abs()));
    let risen = output.last().copied().unwrap_or_default();
    assert!(
        (db(risen) - db(0.1) - 24.0).abs() <= 0.25,
        "rose to {risen}"
    );
    assert!(step <= 0.005, "a sample moved by {step}");
}

/// A low tone plays at 32 kHz, then the switch turns off, drains silence and
/// turns on again. The fresh read holds no level from before that rest. The
/// 16 kHz band sits at half the rate and reads zero.
#[kithara::test]
fn a_rested_graphic_eq_reads_no_earlier_levels() {
    let rate = NonZeroU32::new(32_000).expect("a nonzero rate");
    let (writer, reader) = band_levels();
    let slot = Switch::new(GraphicEqConfig::builder().levels(writer).build());
    let mut eq = slot.prepare(rate, rate, &pools()).expect("prepared");
    let enabled = BANDS + 1;
    let low = tone(31.0, rate, SETTLE);
    let silence = vec![0.0; SETTLE];
    set(&mut *eq, &[(enabled, 1.0)]);
    let _ = render(&mut *eq, [&low, &low]);
    let playing = reader.take();
    assert!(playing[0] > 0.0 && playing[BANDS - 1] == 0.0, "{playing:?}");
    set(&mut *eq, &[(enabled, 0.0)]);
    let _ = render(&mut *eq, [&silence, &silence]);
    assert!(eq.tail_exhausted(), "the switch rests");
    set(&mut *eq, &[(enabled, 1.0)]);
    let _ = render(&mut *eq, [&silence[..BLOCK], &silence[..BLOCK]]);
    assert_eq!(reader.take(), [0.0; BANDS], "levels from before the rest");
}
