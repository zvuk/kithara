#![forbid(unsafe_code)]

//! Response of each band of the graphic EQ and of Tone at each session rate.

use std::{
    f64::consts::{FRAC_1_SQRT_2, PI, SQRT_2, TAU},
    num::NonZeroU32,
};

use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit, FxSlot, eq::FilterKind,
    graphic_eq::GraphicEqConfig, tone::ToneConfig,
};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use num_traits::ToPrimitive as _;

/// Session rates in ascending order. The highest is the session ceiling. At
/// 8, 16 and 32 kHz a band sits at Nyquist, and 33 kHz clears it by little.
const RATES: [u32; 14] = [
    8_000, 16_000, 32_000, 33_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800,
    384_000, 705_600, 768_000,
];
const BLOCK: usize = 512;
/// Level of the impulse, so that the quiet floor of the filters cuts a
/// negligible part of its response.
const IMPULSE: f32 = 1_024.0;

#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

/// One band of an EQ and the design it states.
struct Band {
    slot: Box<dyn FxSlot<TestPools>>,
    index: usize,
    kind: FilterKind,
    hz: f64,
    q: f64,
    /// Largest gain in dB.
    range: f64,
    /// The parameter value of a gain in dB.
    value: fn(f64) -> f64,
    domain: (FxParamUnit, FxParamMapping),
}

fn graphic(index: usize, kind: FilterKind, hz: f64) -> Band {
    let q = if kind == FilterKind::Peaking {
        SQRT_2
    } else {
        FRAC_1_SQRT_2
    };
    Band {
        slot: Box::new(GraphicEqConfig::default()),
        index,
        kind,
        hz,
        q,
        range: 12.0,
        value: |gain| gain,
        domain: (FxParamUnit::Decibels, FxParamMapping::Linear),
    }
}

fn tone(index: usize, kind: FilterKind, hz: f64) -> Band {
    Band {
        slot: Box::new(ToneConfig::default()),
        index,
        kind,
        hz,
        q: FRAC_1_SQRT_2,
        range: 6.0,
        value: |gain| 10_f64.powf(gain / 20.0),
        domain: (FxParamUnit::Ratio, FxParamMapping::Log),
    }
}

impl Band {
    /// The gain in dB the cookbook design has at `hz`.
    fn stated(&self, gain: f64, hz: f64, rate: f64) -> f64 {
        let warp = |hz: f64| (PI * hz / rate).tan();
        let w = warp(hz) / warp(self.hz);
        let a = 10_f64.powf(gain / 40.0);
        let (square, slope) = (w * w, a.sqrt() / self.q * w);
        let (above, below) = match self.kind {
            FilterKind::LowShelf => ([a * (a - square), a * slope], [1.0 - a * square, slope]),
            FilterKind::HighShelf => ([a * (1.0 - a * square), a * slope], [a - square, slope]),
            _ => (
                [1.0 - square, w * a / self.q],
                [1.0 - square, w / (a * self.q)],
            ),
        };
        let [above, below] = [above, below].map(|[re, im]| f64::hypot(re, im));
        20.0 * (above / below).log10()
    }
}

fn play(effect: &mut dyn DeckEffect, side: Side, input: &[f32]) -> Vec<f32> {
    let silence = [0.0; BLOCK];
    let mut out = vec![0.0; input.len()];
    let mut other = [0.0; BLOCK];
    for (dry, wet) in input.chunks(BLOCK).zip(out.chunks_mut(BLOCK)) {
        let (silence, other) = (&silence[..dry.len()], &mut other[..dry.len()]);
        match side {
            Side::Left => effect.process([dry, silence], [wet, &mut *other]),
            Side::Right => effect.process([silence, dry], [&mut *other, wet]),
        }
        assert!(other.iter().all(|sample| *sample == 0.0), "no crosstalk");
    }
    out
}

/// The gain in dB that the impulse response `response` has at `hz`.
fn gain_at(response: &[f32], hz: f64, rate: f64) -> f64 {
    let (sin, cos) = (TAU * hz / rate).sin_cos();
    let (mut re, mut im, mut turn) = (0.0, 0.0, (1.0, 0.0));
    for sample in response {
        let sample = f64::from(*sample);
        re += sample * turn.0;
        im += sample * turn.1;
        turn = (turn.0 * cos - turn.1 * sin, turn.0 * sin + turn.1 * cos);
    }
    20.0 * (f64::hypot(re, im) / f64::from(IMPULSE)).log10()
}

/// Each band declares its range and starts flat.
///
/// One effect plays from 8 kHz up to 768 kHz and back down. At each rate the
/// band has the gain of its cookbook design at the centre, an octave to each
/// side and both ends of the spectrum, on both channels and at a small gain
/// too. A centre at or above Nyquist passes the signal bit for bit, and so
/// does a gain of 0 dB. A band that shapes the signal has a tail. It ends in
/// silence. A rate that puts the centre above Nyquist ends it at once, and it
/// does not come back with the first rate.
#[kithara::test]
#[case::graphic_31(graphic(1, FilterKind::LowShelf, 31.0))]
#[case::graphic_62(graphic(2, FilterKind::Peaking, 62.0))]
#[case::graphic_125(graphic(3, FilterKind::Peaking, 125.0))]
#[case::graphic_250(graphic(4, FilterKind::Peaking, 250.0))]
#[case::graphic_500(graphic(5, FilterKind::Peaking, 500.0))]
#[case::graphic_1k(graphic(6, FilterKind::Peaking, 1_000.0))]
#[case::graphic_2k(graphic(7, FilterKind::Peaking, 2_000.0))]
#[case::graphic_4k(graphic(8, FilterKind::Peaking, 4_000.0))]
#[case::graphic_8k(graphic(9, FilterKind::Peaking, 8_000.0))]
#[case::graphic_16k(graphic(10, FilterKind::HighShelf, 16_000.0))]
#[case::tone_low(tone(0, FilterKind::LowShelf, 100.0))]
#[case::tone_mid(tone(1, FilterKind::Peaking, 1_000.0))]
#[case::tone_high(tone(2, FilterKind::HighShelf, 8_000.0))]
fn each_band_states_its_gain_at_every_rate(#[case] band: Band) {
    let declared = &band.slot.parameters()[band.index];
    let domain = declared.descriptor();
    let shape = (domain.unit(), domain.mapping(), declared.initial());
    assert_eq!(
        shape,
        (band.domain.0, Some(band.domain.1), (band.value)(0.0))
    );
    for (end, gain) in [
        (domain.range().start(), -band.range),
        (domain.range().end(), band.range),
    ] {
        assert!(
            (end - (band.value)(gain)).abs() < 1e-12,
            "{end} for {gain} dB"
        );
    }

    let hertz = |rate| NonZeroU32::new(rate).expect("a nonzero rate");
    let [lowest, .., highest] = RATES.map(hertz);
    let walk = RATES.iter().chain(RATES.iter().rev());
    let gains = [
        (band.range, Side::Left),
        (-band.range, Side::Right),
        (3.0, Side::Left),
        (0.25, Side::Right),
        (0.0, Side::Left),
    ];
    for (gain, side) in gains {
        let mut effect = band
            .slot
            .prepare(lowest, highest, &pools())
            .expect("prepared");
        let (index, value) = (band.index, (band.value)(gain));
        effect.set(FxParamChange { index, value });
        let second = vec![0.0; lowest.get().to_usize().expect("frames")];
        let _ = play(&mut *effect, side, &second);
        for &rate in walk.clone() {
            effect.update_sample_rate(hertz(rate));
            let rate = f64::from(rate);
            let frames = (8.0 / band.hz * rate).ceil().to_usize().expect("frames");
            let mut impulse = vec![0.0; frames.max(BLOCK)];
            impulse[0] = IMPULSE;
            let response = play(&mut *effect, side, &impulse);
            if gain == 0.0 || band.hz >= rate / 2.0 {
                assert_eq!(response, impulse, "{} Hz passes at {rate}", band.hz);
                continue;
            }
            let probes = [0.0, 0.5 * band.hz, band.hz, 2.0 * band.hz, 0.499 * rate];
            for hz in probes.into_iter().filter(|hz| *hz < 0.5 * rate) {
                let stated = band.stated(gain, hz, rate);
                let measured = gain_at(&response, hz, rate);
                assert!(
                    (measured - stated).abs() <= 0.03,
                    "{gain} dB at {} Hz and {rate}: {measured} dB for {stated} at {hz}",
                    band.hz
                );
            }
        }
        let reached = band.hz < f64::from(lowest.get()) / 2.0;
        for silence in [&second[..], &[]] {
            effect.update_sample_rate(hertz(48_000));
            let _ = play(&mut *effect, side, &[IMPULSE]);
            assert_eq!(effect.tail_exhausted(), gain == 0.0, "{gain} dB rings");
            if reached && silence.is_empty() {
                continue;
            }
            effect.update_sample_rate(lowest);
            let _ = play(&mut *effect, side, silence);
            assert!(effect.tail_exhausted(), "{gain} dB: the tail goes on");
            effect.update_sample_rate(hertz(48_000));
            let after = play(&mut *effect, side, &[0.0; BLOCK]);
            assert_eq!(after, [0.0; BLOCK], "{gain} dB: the tail comes back");
        }
    }
}

/// A rate change does not disturb a steady signal: the raised low shelf keeps
/// its level from the first frame at the new rate.
#[kithara::test]
#[case::graphic(graphic(1, FilterKind::LowShelf, 31.0))]
#[case::tone(tone(0, FilterKind::LowShelf, 100.0))]
fn a_rate_change_keeps_the_level_of_a_raised_band(#[case] band: Band) {
    let [from, to] = [48_000, 44_100].map(|rate| NonZeroU32::new(rate).expect("a nonzero rate"));
    let mut effect = band.slot.prepare(from, from, &pools()).expect("prepared");
    let (index, value) = (band.index, (band.value)(band.range));
    effect.set(FxParamChange { index, value });
    let risen = 0.1 * 10_f64.powf(band.range / 20.0);
    let _ = play(&mut *effect, Side::Left, &vec![0.1; 48_000]);
    effect.update_sample_rate(to);
    for sample in play(&mut *effect, Side::Left, &[0.1; BLOCK]) {
        let drift = (f64::from(sample) - risen).abs();
        assert!(drift <= 1e-5, "{sample} for {risen}");
    }
}

/// A Tone knob moves a steady level from the frame of its edit without a step.
/// Back at the centre each sample passes bit for bit, a signed zero too. A
/// rate change before the edits leaves no trace.
#[kithara::test]
#[case::as_prepared(48_000, 48_000)]
#[case::raised_rate(44_100, 192_000)]
#[case::lowered_rate(192_000, 44_100)]
fn a_tone_knob_glides_and_returns_to_its_exact_centre(#[case] prepared: u32, #[case] played: u32) {
    let [prepared, played] =
        [prepared, played].map(|rate| NonZeroU32::new(rate).expect("a nonzero rate"));
    let glide = (played.get() / 8).to_usize().expect("frames");
    let steady = vec![0.4_f32; glide];
    let signed: Vec<_> = [-0.0_f32, 0.25, 0.0, -0.25]
        .into_iter()
        .cycle()
        .take(BLOCK)
        .collect();
    let bits = |plane: &[f32]| plane.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
    for index in 0..3 {
        for end in [0.51, 1.9] {
            let turned = |prepared| {
                let slot = ToneConfig::default();
                let mut effect = slot
                    .prepare(prepared, prepared.max(played), &pools())
                    .expect("prepared");
                effect.update_sample_rate(played);
                let mut heard = play(&mut *effect, Side::Left, &steady[..1]);
                for value in [end, 1.0] {
                    effect.set(FxParamChange { index, value });
                    heard.extend(play(&mut *effect, Side::Left, &steady));
                }
                let centred = play(&mut *effect, Side::Left, &signed);
                assert_eq!(bits(&centred), bits(&signed), "the exact centre");
                heard
            };
            let heard = turned(prepared);
            assert_ne!(heard[1..9], steady[..8], "a glide from the edit");
            let steps = heard.windows(2).map(|pair| (pair[1] - pair[0]).abs());
            let step = steps.fold(0.0, f32::max);
            assert!(step <= 0.002, "band {index}: a sample moved by {step}");
            assert_eq!(
                bits(&heard),
                bits(&turned(played)),
                "a trace of {prepared} Hz"
            );
        }
    }
}
