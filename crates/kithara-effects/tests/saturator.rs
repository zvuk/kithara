#![forbid(unsafe_code)]

//! Public saturator contract.
//!
//! One Drive glides from an exact bypass to 12 dB into a soft curve. On the
//! peaky reference mix the crest factor falls as Drive rises and the sample
//! peak never rises; at full Drive every in-band fold-back of a full-scale
//! sine up to 10 kHz stays 80 dB under its fundamental.

use std::{f64::consts::TAU, fmt::Debug, num::NonZeroU32};

use kithara_dsp::spectrum::{Fft, FftLen};
use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit, FxPrepareError, FxSlot,
    saturator::{Drive, Saturator, SaturatorConfig, SaturatorError},
};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive;

const FS: u32 = 48_000;
const REGULAR: [usize; 1] = [64];
const IRREGULAR: [usize; 8] = [0, 1, 37, 64, 13, 50, 3, 257];
const AMPLITUDE: f64 = 0.5;
/// Three seconds of the reference mix: it repeats every second.
const MIX_FRAMES: usize = 144_000;
/// Two full periods of the reference mix for the five-drive crest-factor sweep:
/// one second for the 0.3 s power matcher to settle plus one settled cycle.
const CREST_MIX_FRAMES: usize = 2 * FS as usize;
const MIX_TONES: [f64; 4] = [80.0, 320.0, 997.0, 3_001.0];
/// The cosines align every whole second; the render starts half a second
/// before an alignment, where the mix is quiet.
const MIX_START_SECONDS: f64 = 0.5;
const SPECIFIED_DRIVES: [f64; 5] = [0.0, 0.25, 0.5, 0.75, 1.0];
const CREST_DROP_DB: f64 = 0.5;
/// The reference mix plays this many frames at full level, then 18 dB lower.
const LOUD_FRAMES: usize = 48_000;
const QUIET_GAIN: f32 = 0.125_892_54;
/// One and a half seconds after the drop the quiet mix is measured for half
/// a second.
const RECOVERED_AT: usize = 120_000;
const RECOVERED_DB: f64 = 1.0;
/// Frames per second of every rate on the 100 Hz grid divided by this give a
/// whole number of grid periods for the settle and for the measured window.
const ALIAS_WINDOWS_PER_SECOND: usize = 4;
/// Width of the tone band each fold-back case sweeps.
const ALIAS_BAND_HZ: u32 = 1_000;
const GRID_HZ: u32 = 100;
const TOP_TONE_HZ: u32 = 10_000;
const BAND_LOW_HZ: u32 = 20;
const BAND_HIGH_HZ: u32 = 20_000;
const FOLD_BACK_DBC: f64 = -80.0;
/// Full Drive leaves a third harmonic far above this on every in-band tone.
const THIRD_HARMONIC_DBC: f64 = -30.0;
/// Full Drive keeps a full-scale fundamental well above this amplitude.
const MIN_FUNDAMENTAL: f64 = 0.1;
/// Full-resolution transform of a quarter-second window, zero-padded.
const FFT_FRAMES: usize = 16_384;
/// Bins on each side of a harmonic hidden by the main lobe of the combined
/// window.
const HARMONIC_GUARD_BINS: usize = 12;
/// Blackman-Harris four-term weights.
const BLACKMAN_HARRIS: [f64; 4] = [0.358_75, 0.488_29, 0.141_28, 0.011_68];
/// Drive this small leaves the curve linear while the signal still runs
/// through both filters.
const NEAR_ZERO_DRIVE: f64 = 1.0e-6;
/// Drive this small leaves the curve almost linear; any steady Drive above
/// zero plays only the shaped output, never a comb of it with the input.
const SMALL_DRIVE: f64 = 1.0 / 128.0;
const FLAT_TONES_HZ: [f64; 6] = [100.0, 1_000.0, 4_000.0, 10_000.0, 16_000.0, 18_000.0];
const FLAT_DB: f64 = 0.25;
/// A glide from full to zero Drive settles into bypass this long after it
/// starts: 62 ms of glide, then the 20 ms fade to the input.
const GLIDE_SECONDS: f64 = 0.082;
/// A Drive already inside its settling step of zero fades into bypass within
/// this time, without the 62 ms glide.
const FADE_SECONDS: f64 = 0.021;
/// Low tone for the click checks: its waveform changes so little per frame
/// that a step in the output dominates the frame-to-frame difference.
const CLICK_TONE_HZ: f64 = 80.0;
const GLIDE_TOLERANCE_SECONDS: f64 = 0.0015;
const ONSET_AT: usize = 256;
/// The anti-alias filters carry the impulse peak at most this many frames late.
const ONSET_PEAK_FRAMES: usize = 8;
/// Silent frames within which the tail retires: the filters within
/// milliseconds, the level matching back on the power floor within seconds.
const TAIL_BUDGET: usize = 5 * 48_000;
/// One second: a Drive glide settles in 62 ms.
const RELAX: usize = 48_000;
const WARMUP: usize = 4_800;
const HOLD: usize = 9_600;
/// Headroom of a stepped render's normalized second difference over the
/// largest one any of its Drives renders when held from the start.
const STEP_MARGIN: f64 = 1.25;
/// Frames on each side of a sample that set its local peak: one period of
/// the 997 Hz probe.
const LOCAL_PEAK_FRAMES: usize = 48;
/// Frames rendered while a full Drive glides to zero; the glide and fade
/// settle well inside them.
const SETTLE_RENDER: usize = 4_800;
/// From this frame on every input sample is one of `SPECIAL_SAMPLES`.
const SPECIAL_FROM: usize = 2_000;
/// The last frames, long after the glide settles, pass the input bits.
const SETTLED_TAIL: usize = 256;
/// First-call lengths that put a call boundary at every offset of a
/// 64-frame block.
const LEADS: usize = 64;
const SPECIAL_SAMPLES: [f32; 6] = [
    1.0e30,
    f32::from_bits(0x7fc0_1234),
    f32::from_bits(1),
    f32::from_bits(0x7f80_0001),
    -0.0,
    0.25,
];

fn rate_of(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).expect("a nonzero rate")
}

fn param(index: usize, value: f64) -> FxParamChange {
    FxParamChange { index, value }
}

fn drive(value: f64) -> Drive {
    Drive::checked(value).expect("drive in domain")
}

fn config(value: Drive) -> SaturatorConfig {
    SaturatorConfig::builder().drive(value).build()
}

fn prepare_at(value: Drive, rate: u32, max_rate: u32) -> Saturator {
    Saturator::new(rate_of(rate), rate_of(max_rate), config(value)).expect("prepared saturator")
}

fn prepare(value: Drive) -> Saturator {
    prepare_at(value, FS, FS)
}

fn seconds(frame: usize, fs: u32) -> f64 {
    frame.to_f64().expect("small test count") / f64::from(fs)
}

fn sine_at(hz: f64, fs: u32, len: usize, amplitude: f64) -> Vec<f32> {
    (0..len)
        .map(|n| {
            (amplitude * (TAU * hz * seconds(n, fs)).sin())
                .to_f32()
                .expect("bounded sine")
        })
        .collect()
}

fn sine(hz: f64, len: usize, amplitude: f64) -> Vec<f32> {
    sine_at(hz, FS, len, amplitude)
}

fn loud_stereo(len: usize) -> [Vec<f32>; 2] {
    [sine(80.0, len, 0.9), sine(997.0, len, 0.7)]
}

/// Equal cosines that align, with a combined peak of one, every whole second.
fn reference_mix(frames: usize) -> Vec<f32> {
    let share = MIX_TONES.len().to_f64().expect("four tones").recip();
    (0..frames)
        .map(|n| {
            let at = seconds(n, FS) + MIX_START_SECONDS;
            MIX_TONES
                .iter()
                .map(|hz| share * (TAU * hz * at).cos())
                .sum::<f64>()
                .to_f32()
                .expect("bounded mix")
        })
        .collect()
}

fn process_stereo(effect: &mut Saturator, left_in: &[f32], right_in: &[f32]) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0_f32; left_in.len()], vec![0.0_f32; left_in.len()]];
    let [left_out, right_out] = &mut out;
    effect
        .process([left_in, right_in], [left_out, right_out])
        .expect("equal stereo fixture planes");
    out
}

fn process_mono(effect: &mut Saturator, input: &[f32]) -> Vec<f32> {
    let [left, _] = process_stereo(effect, input, input);
    left
}

fn process_effect(effect: &mut dyn DeckEffect, left_in: &[f32], right_in: &[f32]) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0_f32; left_in.len()], vec![0.0_f32; right_in.len()]];
    let [left_out, right_out] = &mut out;
    effect.process([left_in, right_in], [left_out, right_out]);
    out
}

fn assert_stereo_bits(actual: &[Vec<f32>; 2], expected: &[Vec<f32>; 2], what: &str) {
    for (actual_ch, expected_ch) in actual.iter().zip(expected) {
        assert_eq!(actual_ch.len(), expected_ch.len(), "{what}");
        for (frame, (actual, expected)) in actual_ch.iter().zip(expected_ch).enumerate() {
            assert_eq!(actual.to_bits(), expected.to_bits(), "{what} frame {frame}");
        }
    }
}

fn assert_domain<T: Copy + Debug + Default + PartialEq + Into<f64>>(
    min: T,
    max: T,
    default: T,
    checked: fn(f64) -> Option<T>,
) {
    assert_eq!(T::default(), default);
    let (lo, hi) = (min.into(), max.into());
    for bad in [lo.next_down(), hi.next_up(), f64::NAN, f64::INFINITY] {
        assert!(checked(bad).is_none(), "refuse {bad}");
    }
    for ok in [lo, hi, default.into()] {
        assert_eq!(
            checked(ok).expect("admitted").into().to_bits(),
            ok.to_bits()
        );
    }
}

fn assert_sample_rate(error: &SaturatorError, expected: NonZeroU32) {
    assert!(
        matches!(error, SaturatorError::SampleRate(rate) if *rate == expected),
        "expected SampleRate"
    );
}

fn decibels(ratio: f64) -> f64 {
    20.0 * ratio.log10()
}

fn peak(planes: &[Vec<f32>; 2]) -> f64 {
    planes
        .iter()
        .flatten()
        .map(|sample| f64::from(sample.abs()))
        .fold(0.0, f64::max)
}

fn rms(planes: &[Vec<f32>; 2]) -> f64 {
    let (sum, count) = planes
        .iter()
        .flatten()
        .fold((0.0, 0_usize), |(sum, count), sample| {
            (
                f64::from(*sample).mul_add(f64::from(*sample), sum),
                count + 1,
            )
        });
    (sum / count.to_f64().expect("small test count")).sqrt()
}

/// Peak-to-RMS ratio in decibels over both planes.
fn crest_db(planes: &[Vec<f32>; 2]) -> f64 {
    decibels(peak(planes) / rms(planes))
}

/// Largest second difference relative to the local peak, from `start` on:
/// a level change keeps it, a step in the waveform raises it.
fn max_second_difference(plane: &[f32], start: usize) -> f64 {
    (start.max(LOCAL_PEAK_FRAMES)..plane.len().saturating_sub(LOCAL_PEAK_FRAMES))
        .map(|index| {
            let difference = f64::from(plane[index + 1]) - 2.0 * f64::from(plane[index])
                + f64::from(plane[index - 1]);
            let local = plane[index - LOCAL_PEAK_FRAMES..=index + LOCAL_PEAK_FRAMES]
                .iter()
                .map(|sample| f64::from(sample.abs()))
                .fold(0.0, f64::max);
            difference.abs() / local
        })
        .fold(0.0, f64::max)
}

/// Largest normalized second difference of the mono sine rendered at each
/// held Drive.
fn held_second_difference(drives: &[f64]) -> f64 {
    let input = sine(997.0, WARMUP + HOLD, AMPLITUDE);
    drives
        .iter()
        .map(|value| {
            let mut effect = prepare(drive(*value));
            max_second_difference(&process_mono(&mut effect, &input), WARMUP)
        })
        .fold(0.0, f64::max)
}

/// Amplitudes of the 100 Hz bins of a Hann-weighted coherent window.
///
/// A sine on the 100 Hz grid repeats every `fs / 100` frames, so its steady
/// state is a sum of 100 Hz bins; the weighted window folds onto one such
/// period before the transform. The Hann weight leaves those bins exact and
/// keeps the slow drift of the matching gain out of the neighbouring ones.
fn grid_spectrum(window: &[f32], fs: u32) -> Vec<f64> {
    let period = usize::try_from(fs / GRID_HZ).expect("period fits usize");
    let length = window.len().to_f64().expect("small test count");
    let mut folded = vec![0.0_f64; period];
    for (index, sample) in window.iter().enumerate() {
        let weight = 0.5 - 0.5 * (TAU * index.to_f64().expect("small test count") / length).cos();
        folded[index % period] += weight * f64::from(*sample);
    }
    let period_f = period.to_f64().expect("small test count");
    (0..=period / 2)
        .map(|bin| {
            let (mut re, mut im) = (0.0, 0.0);
            for (index, value) in folded.iter().enumerate() {
                let phase =
                    TAU * (bin * index % period).to_f64().expect("small test count") / period_f;
                re += value * phase.cos();
                im -= value * phase.sin();
            }
            2.0 * re.hypot(im) / length
        })
        .collect()
}

struct FoldBack {
    fundamental: f64,
    worst_dbc: f64,
    worst_hz: u32,
    third_dbc: Option<f64>,
}

fn fold_back(fs: u32, tone: u32) -> FoldBack {
    let window = usize::try_from(fs).expect("rate fits usize") / ALIAS_WINDOWS_PER_SECOND;
    let frames = 2 * window;
    let input = sine_at(f64::from(tone), fs, frames, 1.0);
    let mut effect = prepare_at(Drive::MAX, fs, fs);
    let output = process_mono(&mut effect, &input);
    let spectrum = grid_spectrum(&output[window..], fs);
    let bin = |hz: u32| usize::try_from(hz / GRID_HZ).expect("bin fits usize");
    let fundamental = spectrum[bin(tone)];
    let (mut worst_dbc, mut worst_hz) = (f64::NEG_INFINITY, 0);
    for hz in (GRID_HZ..=BAND_HIGH_HZ).step_by(100) {
        if hz < BAND_LOW_HZ || hz % tone == 0 {
            continue;
        }
        let level = decibels(spectrum[bin(hz)] / fundamental);
        if level > worst_dbc {
            (worst_dbc, worst_hz) = (level, hz);
        }
    }
    let third_dbc =
        (3 * tone <= BAND_HIGH_HZ).then(|| decibels(spectrum[bin(3 * tone)] / fundamental));
    FoldBack {
        fundamental,
        worst_dbc,
        worst_hz,
        third_dbc,
    }
}

/// Worst in-band level relative to the fundamental over every bin of a
/// full-resolution transform outside the guard around each harmonic.
fn full_fold_back(fs: u32, tone: f64) -> FoldBack {
    let window = usize::try_from(fs).expect("rate fits usize") / ALIAS_WINDOWS_PER_SECOND;
    let input = sine_at(tone, fs, 2 * window, 1.0);
    let mut effect = prepare_at(Drive::MAX, fs, fs);
    let output = process_mono(&mut effect, &input);
    let length = window.to_f64().expect("small test count");
    let weighted: Vec<f32> = output[window..]
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let phase = TAU * index.to_f64().expect("small test count") / length;
            let weight = BLACKMAN_HARRIS[0] - BLACKMAN_HARRIS[1] * phase.cos()
                + BLACKMAN_HARRIS[2] * (2.0 * phase).cos()
                - BLACKMAN_HARRIS[3] * (3.0 * phase).cos();
            (weight * f64::from(*sample))
                .to_f32()
                .expect("bounded sample")
        })
        .collect();
    let fft = Fft::new(FftLen::new(FFT_FRAMES).expect("a power of two")).expect("the FFT builds");
    let mut spectrum = fft.spectrum(&pools()).expect("the planes fit the region");
    fft.forward(&weighted, &mut spectrum)
        .expect("window fits the FFT");
    let magnitudes: Vec<f64> = spectrum
        .re()
        .iter()
        .zip(spectrum.im())
        .map(|(re, im)| f64::from(*re).hypot(f64::from(*im)))
        .collect();
    let bin_hz = f64::from(fs) / FFT_FRAMES.to_f64().expect("small test count");
    let bin_of = |hz: f64| (hz / bin_hz).round().to_usize().expect("bin in range");
    let fundamental = magnitudes[bin_of(tone) - 2..=bin_of(tone) + 2]
        .iter()
        .copied()
        .fold(0.0, f64::max);
    let guarded = |bin: usize| {
        let hz = bin.to_f64().expect("small test count") * bin_hz;
        let harmonic = (hz / tone).round().max(1.0);
        ((hz - harmonic * tone) / bin_hz).abs()
            <= HARMONIC_GUARD_BINS.to_f64().expect("small test count")
    };
    let (mut worst_dbc, mut worst_hz) = (f64::NEG_INFINITY, 0);
    let low = bin_of(f64::from(BAND_LOW_HZ));
    for (bin, magnitude) in magnitudes
        .iter()
        .enumerate()
        .take(bin_of(f64::from(BAND_HIGH_HZ)) + 1)
        .skip(low)
    {
        if guarded(bin) {
            continue;
        }
        let level = decibels(magnitude / fundamental);
        if level > worst_dbc {
            (worst_dbc, worst_hz) = (
                level,
                (bin.to_f64().expect("small test count") * bin_hz)
                    .round()
                    .to_u32()
                    .expect("audio frequency"),
            );
        }
    }
    FoldBack {
        fundamental,
        worst_dbc,
        worst_hz,
        third_dbc: None,
    }
}

/// Output-to-input level of a steady sine at `rate` with `value` Drive.
fn sine_gain_db(rate: u32, hz: f64, value: f64) -> f64 {
    let window = usize::try_from(rate).expect("rate fits usize") / ALIAS_WINDOWS_PER_SECOND;
    let input = sine_at(hz, rate, 2 * window, AMPLITUDE);
    let mut effect = prepare_at(drive(value), rate, rate);
    let output = process_mono(&mut effect, &input);
    let power = |plane: &[f32]| {
        plane
            .iter()
            .map(|sample| f64::from(*sample).powi(2))
            .sum::<f64>()
    };
    10.0 * (power(&output[window..]) / power(&input[window..])).log10()
}

fn run_saturator(
    config: SaturatorConfig,
    input: &[Vec<f32>; 2],
    blocks: &[usize],
    changes: &[(usize, FxParamChange)],
) -> [Vec<f32>; 2] {
    let length = input[0].len();
    let mut effect = Saturator::new(rate_of(FS), rate_of(FS), config).expect("prepared saturator");
    let mut wet = [vec![0.0; length], vec![0.0; length]];
    let (mut changes, mut start) = (changes.iter().peekable(), 0);
    for block in blocks.iter().cycle() {
        if start == length {
            break;
        }
        while let Some((_, change)) = changes.next_if(|(at, _)| *at == start) {
            effect.set(*change).expect("timed change valid");
        }
        let end = (start + block).min(changes.peek().map_or(length, |(at, _)| *at));
        let [left, right] = &mut wet;
        effect
            .process(
                [&input[0][start..end], &input[1][start..end]],
                [&mut left[start..end], &mut right[start..end]],
            )
            .expect("equal fixture spans");
        start = end;
    }
    wet
}

/// Mono sine output with Drive set to each value in turn for `HOLD` frames.
fn render_steps(start: Drive, steps: &[f64]) -> Vec<f32> {
    let input = sine(997.0, WARMUP + HOLD * steps.len(), AMPLITUDE);
    let mut effect = prepare(start);
    let mut output = process_mono(&mut effect, &input[..WARMUP]);
    for (index, value) in steps.iter().enumerate() {
        effect.set(param(0, *value)).expect("step in domain");
        let span = WARMUP + index * HOLD..WARMUP + (index + 1) * HOLD;
        output.extend(process_mono(&mut effect, &input[span]));
    }
    output
}

/// Feeds silence until the tail retires, within `TAIL_BUDGET` frames.
fn retire(effect: &mut Saturator) {
    let mut frames = 0;
    let silence = [0.0_f32; 1024];
    while !effect.tail_exhausted() {
        assert!(
            frames < TAIL_BUDGET,
            "tail still active after {TAIL_BUDGET} silent frames"
        );
        let count = (TAIL_BUDGET - frames).min(silence.len());
        let _ = process_stereo(effect, &silence[..count], &silence[..count]);
        frames += count;
    }
}

#[kithara::test]
fn saturator_descriptor_and_drive_domain_are_immutable_across_rates_and_updates() {
    assert_eq!(
        (
            f64::from(Drive::MIN),
            f64::from(Drive::MAX),
            f64::from(Drive::DEFAULT),
        ),
        (0.0, 1.0, 0.25)
    );
    assert_domain(Drive::MIN, Drive::MAX, Drive::DEFAULT, Drive::checked);
    let default = SaturatorConfig::default();
    assert_eq!(default, SaturatorConfig::builder().build());
    assert_eq!(default.drive(), Drive::DEFAULT);
    assert_eq!(config(Drive::MAX).drive(), Drive::MAX);

    let declared = FxSlot::<()>::parameters(&config(drive(0.75)));
    assert_eq!(declared.len(), 1);
    assert_eq!(declared[0].initial(), 0.75);

    let mut effect = prepare_at(Drive::DEFAULT, 8_000, 96_000);
    let (ptr, descs) = (effect.parameters().as_ptr(), effect.parameters().to_vec());
    assert_eq!(descs.len(), 1);
    assert_eq!(declared[0].descriptor(), &descs[0]);
    assert_eq!(descs[0].range(), &(0.0..=1.0));
    assert_eq!(
        (descs[0].unit(), descs[0].mapping()),
        (FxParamUnit::Ratio, Some(FxParamMapping::Linear))
    );
    effect.set(param(0, f64::from(Drive::MAX))).unwrap();
    for hz in [44_100, 96_000, 8_000] {
        DeckEffect::update_sample_rate(&mut effect, rate_of(hz));
        assert_eq!(
            (ptr, &descs[..]),
            (effect.parameters().as_ptr(), effect.parameters())
        );
    }
    assert_eq!(prepare(Drive::MIN).parameters(), &descs[..]);
}

#[kithara::test]
fn saturator_refuses_low_max_rate_bad_shapes_and_invalid_parameters() {
    let (rate, below, above) = (rate_of(48_000), rate_of(44_100), rate_of(96_000));
    let cfg = SaturatorConfig::default();
    match Saturator::new(rate, below, cfg) {
        Err(error) => assert_sample_rate(&error, below),
        Ok(_) => panic!("expected SampleRate"),
    }
    match FxSlot::prepare(&cfg, rate, below, &pools()) {
        Err(FxPrepareError::Saturator(error)) => assert_sample_rate(&error, below),
        other => panic!("expected Saturator sample rate, got {other:?}"),
    }

    let mut effect = prepare(Drive::MAX);
    let input = [0.5_f32; 128];
    let (mut left, mut right) = ([0.125_f32; 128], [-0.25_f32; 127]);
    assert!(matches!(
        effect.process([&input, &input], [&mut left, &mut right]),
        Err(SaturatorError::Shape)
    ));
    assert_eq!((left, right), ([0.125; 128], [-0.25; 127]));
    assert!(effect.tail_exhausted());

    let (mut left, mut right) = ([0.125_f32; 128], [-0.25_f32; 127]);
    DeckEffect::process(&mut effect, [&input, &input], [&mut left, &mut right]);
    assert!(
        left.iter()
            .chain(&right)
            .all(|sample| sample.to_bits() == 0)
    );

    for (index, value) in [
        (1, 0.5),
        (0, 0.0_f64.next_down()),
        (0, 1.0_f64.next_up()),
        (0, f64::NAN),
        (0, f64::INFINITY),
    ] {
        assert!(matches!(
            effect.set(param(index, value)),
            Err(SaturatorError::Parameter { index: got, .. }) if got == index
        ));
    }
    let mut control = prepare(Drive::MAX);
    match effect.retune(above) {
        Err(error) => assert_sample_rate(&error, above),
        Ok(()) => panic!("expected SampleRate"),
    }
    DeckEffect::update_sample_rate(&mut effect, above);
    let [fixture_left, fixture_right] = loud_stereo(4_096);
    assert_stereo_bits(
        &process_stereo(&mut effect, &fixture_left, &fixture_right),
        &process_stereo(&mut control, &fixture_left, &fixture_right),
        "after refusals",
    );
}

#[kithara::test(timeout(Long))]
fn saturator_settled_zero_drive_passes_input_bit_for_bit() {
    let mut left = sine(80.0, 24_000, 1.5);
    left.extend([
        0.0,
        -0.0,
        f32::MIN_POSITIVE,
        1e-40,
        1e30,
        -4.0,
        f32::from_bits(0x7f80_0001),
        f32::INFINITY,
    ]);
    let right: Vec<f32> = left.iter().map(|sample| -0.5 * *sample).collect();
    let input = [left.clone(), right.clone()];

    let mut neutral = prepare(Drive::MIN);
    assert_stereo_bits(
        &process_stereo(&mut neutral, &left, &right),
        &input,
        "prepared at zero",
    );

    let mut glide = prepare(Drive::MAX);
    let [loud_left, loud_right] = loud_stereo(48_000);
    let saturated = process_stereo(&mut glide, &loud_left, &loud_right);
    assert_ne!(
        saturated,
        [loud_left.clone(), loud_right.clone()],
        "full Drive changes the signal"
    );
    glide.set(param(0, 0.0)).unwrap();
    let _ = process_stereo(&mut glide, &loud_left[..RELAX], &loud_right[..RELAX]);
    assert_stereo_bits(
        &process_stereo(&mut glide, &left, &right),
        &input,
        "settled at zero",
    );
    assert!(glide.tail_exhausted());
}

#[kithara::test(timeout(Long))]
fn saturator_drive_steps_and_bypass_switches_leave_no_discontinuity() {
    let steps = [1.0, 0.5, 0.0, 0.25, 0.0, 1.0];
    let stepped = render_steps(Drive::DEFAULT, &steps);
    let held = held_second_difference(&steps);
    let max = max_second_difference(&stepped, WARMUP);
    assert!(
        max <= STEP_MARGIN * held,
        "Drive steps through bypass second difference {max} exceeds {STEP_MARGIN} x {held}"
    );
    let input = sine(997.0, stepped.len(), AMPLITUDE);
    let last = stepped.len() - HOLD;
    assert_ne!(
        &stepped[last..],
        &input[last..],
        "full Drive shapes after the last step"
    );
    let settled_zero = &stepped[WARMUP + 3 * HOLD - 4_800..WARMUP + 3 * HOLD];
    assert_eq!(
        settled_zero,
        &input[WARMUP + 3 * HOLD - 4_800..WARMUP + 3 * HOLD],
        "the zero step reaches bypass"
    );
}

#[kithara::test]
fn saturator_impulse_onset_adds_no_latency() {
    let mut input = vec![0.0_f32; ONSET_AT + 64];
    input[ONSET_AT] = 0.5;
    let mut effect = prepare(Drive::MAX);
    let output = process_mono(&mut effect, &input);
    assert!(
        output[..ONSET_AT]
            .iter()
            .all(|sample| sample.to_bits() == 0),
        "silence before the impulse"
    );
    let (offset, peak) = output[ONSET_AT..]
        .iter()
        .enumerate()
        .map(|(offset, sample)| (offset, sample.abs()))
        .fold(
            (0, 0.0_f32),
            |best, item| if item.1 > best.1 { item } else { best },
        );
    assert!(peak > 0.1, "impulse peak {peak}");
    assert!(
        offset <= ONSET_PEAK_FRAMES,
        "impulse peak arrives {offset} frames late"
    );
    let shaped = output[ONSET_AT..]
        .iter()
        .zip(&input[ONSET_AT..])
        .any(|(out, dry)| out.to_bits() != dry.to_bits());
    assert!(shaped, "full Drive processes the impulse");
}

#[kithara::test]
fn saturator_drive_changes_are_bit_identical_across_partitions() {
    let input = loud_stereo(16_384);
    let timed = [(513_usize, 1.0), (1_280, 0.0), (8_000, 0.5)];
    let changes = timed.map(|(at, value)| (at, param(0, value)));
    let cfg = SaturatorConfig::default();
    let whole = run_saturator(cfg, &input, &REGULAR, &changes);
    let partitioned = run_saturator(cfg, &input, &IRREGULAR, &changes);
    assert_stereo_bits(&whole, &partitioned, "partitions");

    let steady = run_saturator(cfg, &input, &REGULAR, &[]);
    let divergence = (0..input[0].len()).find(|&frame| {
        whole[0][frame].to_bits() != steady[0][frame].to_bits()
            || whole[1][frame].to_bits() != steady[1][frame].to_bits()
    });
    assert!(
        matches!(divergence, Some(frame) if frame >= timed[0].0),
        "diverged at {divergence:?}"
    );
    assert_ne!(whole, input, "Drive shapes the signal");
}

#[kithara::test(timeout(Long))]
fn saturator_bypass_takes_input_bits_from_the_settling_frame_in_any_partition() {
    let mut input = sine(997.0, SETTLE_RENDER, AMPLITUDE);
    for (sample, special) in input[SPECIAL_FROM..]
        .iter_mut()
        .zip(SPECIAL_SAMPLES.iter().cycle())
    {
        *sample = *special;
    }
    let render = |lead: usize| {
        let mut effect = prepare(Drive::MAX);
        effect.set(param(0, 0.0)).expect("zero Drive");
        let mut output = process_mono(&mut effect, &input[..lead]);
        output.extend(process_mono(&mut effect, &input[lead..]));
        output
    };
    let whole = render(0);
    let tail = SETTLE_RENDER - SETTLED_TAIL..;
    assert!(
        whole[tail.clone()]
            .iter()
            .zip(&input[tail])
            .all(|(out, sample)| out.to_bits() == sample.to_bits()),
        "the glide settles into bypass inside the render"
    );
    for lead in 1..=LEADS {
        let split = render(lead);
        for (frame, (split, whole)) in split.iter().zip(&whole).enumerate() {
            assert_eq!(
                split.to_bits(),
                whole.to_bits(),
                "first call of {lead} frames differs at frame {frame}"
            );
        }
    }
}

#[kithara::test(timeout(Long))]
fn saturator_lowers_crest_factor_of_the_reference_mix_without_raising_its_peak() {
    let mix = reference_mix(CREST_MIX_FRAMES);
    let input = [mix.clone(), mix];
    let (input_peak, input_crest) = (peak(&input), crest_db(&input));
    assert!((input_peak - 1.0).abs() < 1e-6, "mix peak {input_peak}");
    let mut crests = Vec::new();
    for value in SPECIFIED_DRIVES {
        let mut effect = prepare(drive(value));
        let output = process_stereo(&mut effect, &input[0], &input[1]);
        let output_peak = peak(&output);
        assert!(
            output_peak <= input_peak,
            "Drive {value} peak {output_peak} over {input_peak}"
        );
        crests.push(crest_db(&output));
    }
    assert!(
        (crests[0] - input_crest).abs() < 1e-9,
        "zero Drive crest {}",
        crests[0]
    );
    for (pair, drives) in crests.windows(2).zip(SPECIFIED_DRIVES.windows(2)) {
        assert!(
            pair[1] < pair[0],
            "crest {} dB at Drive {} does not fall below {} dB at {}",
            pair[1],
            drives[1],
            pair[0],
            drives[0]
        );
    }
    let drop = crests[0] - crests[4];
    assert!(
        drop >= CREST_DROP_DB,
        "full Drive lowers crest by {drop} dB"
    );
}

#[kithara::test(timeout(Long))]
fn saturator_matches_loudness_again_soon_after_a_loud_passage_ends() {
    let mut mix = reference_mix(MIX_FRAMES);
    for sample in &mut mix[LOUD_FRAMES..] {
        *sample *= QUIET_GAIN;
    }
    let mut effect = prepare(Drive::MAX);
    let output = process_mono(&mut effect, &mix);
    let level = |plane: &[f32]| {
        let power = plane
            .iter()
            .map(|sample| f64::from(*sample).powi(2))
            .sum::<f64>();
        10.0 * power.log10()
    };
    let error = level(&output[RECOVERED_AT..]) - level(&mix[RECOVERED_AT..]);
    assert!(
        error.abs() <= RECOVERED_DB,
        "quiet mix 1.5 s after the drop is {error} dB off its input level"
    );
}

/// Each case sweeps one rate and one 1 kHz band of the 100 Hz grid, settling
/// for a quarter second before a coherent quarter second is measured.
#[kithara::test]
#[case(44_100, 0)]
#[case(44_100, 1)]
#[case(44_100, 2)]
#[case(44_100, 3)]
#[case(44_100, 4)]
#[case(44_100, 5)]
#[case(44_100, 6)]
#[case(44_100, 7)]
#[case(44_100, 8)]
#[case(44_100, 9)]
#[case(48_000, 0)]
#[case(48_000, 1)]
#[case(48_000, 2)]
#[case(48_000, 3)]
#[case(48_000, 4)]
#[case(48_000, 5)]
#[case(48_000, 6)]
#[case(48_000, 7)]
#[case(48_000, 8)]
#[case(48_000, 9)]
fn saturator_full_drive_folds_back_at_least_80_db_under_sines_up_to_10_khz(
    #[case] fs: u32,
    #[case] band: u32,
) {
    let first = band * ALIAS_BAND_HZ + GRID_HZ;
    let last = ((band + 1) * ALIAS_BAND_HZ).min(TOP_TONE_HZ);
    for tone in (first..=last).step_by(100) {
        let measured = fold_back(fs, tone);
        assert!(
            measured.fundamental.is_finite() && measured.fundamental >= MIN_FUNDAMENTAL,
            "{tone} Hz at {fs} Hz fundamental {}",
            measured.fundamental
        );
        assert!(
            tone == GRID_HZ || measured.worst_dbc.is_finite(),
            "{tone} Hz at {fs} Hz inspects no fold-back bin"
        );
        assert!(
            measured.worst_dbc <= FOLD_BACK_DBC,
            "{tone} Hz at {fs} Hz folds back {} dBc at {} Hz",
            measured.worst_dbc,
            measured.worst_hz
        );
        if let Some(third) = measured.third_dbc {
            assert!(
                third >= THIRD_HARMONIC_DBC,
                "{tone} Hz at {fs} Hz third harmonic only {third} dBc"
            );
        }
    }
}

/// Off-grid tones expose fold-back that lands between the 100 Hz bins.
#[kithara::test]
#[case(44_100, 107.0)]
#[case(44_100, 2_997.0)]
#[case(44_100, 9_973.0)]
#[case(48_000, 1_009.0)]
#[case(48_000, 7_919.0)]
fn saturator_full_drive_folds_back_at_least_80_db_at_full_resolution(
    #[case] fs: u32,
    #[case] tone: f64,
) {
    let measured = full_fold_back(fs, tone);
    assert!(
        measured.fundamental.is_finite() && measured.fundamental > 0.0,
        "{tone} Hz at {fs} Hz fundamental {}",
        measured.fundamental
    );
    assert!(
        measured.worst_dbc.is_finite() && measured.worst_dbc <= FOLD_BACK_DBC,
        "{tone} Hz at {fs} Hz folds back {} dBc at {} Hz",
        measured.worst_dbc,
        measured.worst_hz
    );
}

#[kithara::test]
#[case(44_100)]
#[case(48_000)]
fn saturator_small_drives_keep_the_band_flat_without_a_comb(#[case] rate: u32) {
    for value in [NEAR_ZERO_DRIVE, SMALL_DRIVE] {
        for hz in FLAT_TONES_HZ {
            let gain = sine_gain_db(rate, hz, value);
            assert!(
                gain.abs() <= FLAT_DB,
                "{hz} Hz at {rate} Hz with Drive {value} changes by {gain} dB"
            );
        }
    }
}

#[kithara::test]
fn saturator_reset_matches_a_freshly_prepared_processor() {
    let [left, right] = loud_stereo(9_600);
    let mut effect = prepare(drive(0.75));
    let _ = process_stereo(&mut effect, &left, &right);
    effect.set(param(0, 0.5)).expect("Drive in domain");
    let _ = process_stereo(&mut effect, &left[..100], &right[..100]);
    effect.reset();
    let mut fresh = prepare(drive(0.5));
    assert_stereo_bits(
        &process_stereo(&mut effect, &left, &right),
        &process_stereo(&mut fresh, &left, &right),
        "reset after matching history",
    );
}

#[kithara::test]
#[case(44_100)]
#[case(96_000)]
fn saturator_retuned_glide_settles_in_the_same_time(#[case] rate: u32) {
    let mut effect = prepare_at(Drive::MAX, FS, 96_000);
    let _ = process_mono(&mut effect, &sine(997.0, WARMUP, AMPLITUDE));
    effect
        .retune(rate_of(rate))
        .expect("rate under the maximum");
    effect.set(param(0, 0.0)).expect("zero Drive");
    let frames = usize::try_from(rate).expect("rate fits usize") / ALIAS_WINDOWS_PER_SECOND;
    let input = sine_at(997.0, rate, frames, AMPLITUDE);
    let output = process_mono(&mut effect, &input);
    let settled = (0..frames)
        .rev()
        .find(|&frame| output[frame].to_bits() != input[frame].to_bits())
        .map_or(0, |frame| frame + 1);
    let seconds = settled.to_f64().expect("small test count") / f64::from(rate);
    assert!(
        (seconds - GLIDE_SECONDS).abs() <= GLIDE_TOLERANCE_SECONDS,
        "glide at {rate} Hz settles after {seconds} s"
    );
}

/// A stereo low tone held at one Drive for `WARMUP` frames, then glided to
/// zero for `HOLD` frames.
struct ZeroGlide {
    held_input: [Vec<f32>; 2],
    held: [Vec<f32>; 2],
    input: [Vec<f32>; 2],
    output: [Vec<f32>; 2],
}

fn render_to_zero(start: f64) -> ZeroGlide {
    let left = sine(CLICK_TONE_HZ, WARMUP + HOLD, AMPLITUDE);
    let right: Vec<f32> = left.iter().map(|sample| -0.5 * *sample).collect();
    let mut effect = prepare(drive(start));
    let held = process_stereo(&mut effect, &left[..WARMUP], &right[..WARMUP]);
    effect.set(param(0, 0.0)).expect("zero Drive");
    let output = process_stereo(&mut effect, &left[WARMUP..], &right[WARMUP..]);
    ZeroGlide {
        held_input: [left[..WARMUP].to_vec(), right[..WARMUP].to_vec()],
        held,
        input: [left[WARMUP..].to_vec(), right[WARMUP..].to_vec()],
        output,
    }
}

/// Largest frame-to-frame change of the output minus the input.
fn max_residual_step(output: &[f32], input: &[f32]) -> f64 {
    let residual: Vec<f64> = output
        .iter()
        .zip(input)
        .map(|(out, dry)| f64::from(*out) - f64::from(*dry))
        .collect();
    residual
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .fold(0.0, f64::max)
}

/// Fails when a glide from `start` Drive into bypass steps either output
/// plane harder than the steady shaped output at `start` moves on its own.
fn assert_no_click_into_bypass(start: f64) {
    let glide = render_to_zero(start);
    let planes = glide
        .held
        .iter()
        .zip(&glide.held_input)
        .zip(glide.output.iter().zip(&glide.input));
    for (channel, ((held, held_input), (output, input))) in planes.enumerate() {
        let steady = max_residual_step(&held[WARMUP / 2..], &held_input[WARMUP / 2..]);
        let step = max_residual_step(output, input);
        assert!(
            steady > 0.0,
            "Drive {start} channel {channel} is shaped before the change"
        );
        assert!(
            step <= STEP_MARGIN * steady,
            "Drive {start} to zero channel {channel} steps {step}, over {STEP_MARGIN} x {steady}"
        );
    }
}

#[kithara::test]
fn saturator_tiny_drive_fades_into_exact_stereo_bypass_without_the_glide_tail() {
    let ZeroGlide { input, output, .. } = render_to_zero(NEAR_ZERO_DRIVE);
    let bypass = (0..input[0].len())
        .rev()
        .find(|&frame| {
            output
                .iter()
                .zip(&input)
                .any(|(out, dry)| out[frame].to_bits() != dry[frame].to_bits())
        })
        .map_or(0, |frame| frame + 1);
    let seconds = seconds(bypass, FS);
    assert!(
        bypass > 0 && seconds <= FADE_SECONDS,
        "both planes reach bypass after {seconds} s"
    );
    assert_stereo_bits(
        &[output[0][bypass..].to_vec(), output[1][bypass..].to_vec()],
        &[input[0][bypass..].to_vec(), input[1][bypass..].to_vec()],
        "both planes from the bypass frame",
    );
    assert_no_click_into_bypass(NEAR_ZERO_DRIVE);
}

#[kithara::test]
fn saturator_small_drive_crosses_the_settling_step_into_bypass_without_a_click() {
    assert_no_click_into_bypass(SMALL_DRIVE);
}

#[kithara::test]
fn saturator_recovers_from_non_finite_frames_exactly_like_silence() {
    let [mut left, mut right] = loud_stereo(24_000);
    let (mut clean_left, mut clean_right) = (left.clone(), right.clone());
    let spoiled = [
        (5_000, f32::NAN, f32::NAN),
        (10_000, f32::INFINITY, 0.5),
        (15_000, f32::NEG_INFINITY, f32::NAN),
    ];
    for (frame, l, r) in spoiled {
        (left[frame], right[frame]) = (l, r);
        let clean = |value: f32| if value.is_finite() { value } else { 0.0 };
        (clean_left[frame], clean_right[frame]) = (clean(l), clean(r));
    }
    let mut effect = prepare(Drive::MAX);
    let mut control = prepare(Drive::MAX);
    let out = process_stereo(&mut effect, &left, &right);
    let expected = process_stereo(&mut control, &clean_left, &clean_right);
    assert!(out.iter().flatten().all(|sample| sample.is_finite()));
    assert_stereo_bits(&out, &expected, "after non-finite frames");
    assert_ne!(expected, [clean_left, clean_right], "full Drive shapes");
}

#[kithara::test(timeout(Long))]
fn saturator_slot_prepares_independent_processors_retunes_resets_and_retires_tail() {
    let cfg = config(drive(0.75));
    let (rate, max_rate) = (rate_of(FS), rate_of(96_000));
    let mut first = FxSlot::prepare(&cfg, rate, max_rate, &pools()).unwrap();
    let mut second = FxSlot::prepare(&cfg, rate, max_rate, &pools()).unwrap();
    let mut reference = FxSlot::prepare(&cfg, rate, max_rate, &pools()).unwrap();
    assert!(first.tail_exhausted() && second.tail_exhausted());

    let [probe_left, probe_right] = loud_stereo(2_048);
    let once = process_effect(&mut *first, &probe_left, &probe_right);
    assert!(!first.tail_exhausted() && second.tail_exhausted());
    assert_stereo_bits(
        &process_effect(&mut *second, &probe_left, &probe_right),
        &once,
        "same slot, same input",
    );
    let _ = process_effect(&mut *reference, &probe_left, &probe_right);

    DeckEffect::set(&mut *first, param(0, 0.0));
    for hz in [44_100, 96_000, 8_000, 1, 48_000] {
        DeckEffect::update_sample_rate(&mut *first, rate_of(hz));
        let out = process_effect(&mut *first, &probe_left, &probe_right);
        assert!(
            out.iter().flatten().all(|sample| sample.is_finite()),
            "{hz} Hz"
        );
    }
    assert_eq!(first.parameters(), second.parameters());
    assert_stereo_bits(
        &process_effect(&mut *second, &probe_left, &probe_right),
        &process_effect(&mut *reference, &probe_left, &probe_right),
        "the other slot keeps its Drive",
    );

    let mut effect = prepare_at(Drive::MAX, FS, 96_000);
    assert!(effect.tail_exhausted());
    let blip = [0.5_f32];
    let _ = process_stereo(&mut effect, &blip, &blip);
    assert!(!effect.tail_exhausted());
    effect.reset();
    assert!(effect.tail_exhausted());

    let _ = process_stereo(&mut effect, &blip, &blip);
    assert!(!effect.tail_exhausted());
    retire(&mut effect);
    let silent = process_stereo(&mut effect, &[0.0; 256], &[0.0; 256]);
    assert!(silent.iter().flatten().all(|sample| sample.to_bits() == 0));
    assert!(effect.tail_exhausted());

    effect.set(param(0, f64::from(Drive::DEFAULT))).unwrap();
    assert!(effect.tail_exhausted());
    DeckEffect::update_sample_rate(&mut effect, rate_of(44_100));
    assert!(effect.tail_exhausted());
    DeckEffect::update_sample_rate(&mut effect, rate_of(FS));
    let after = process_stereo(&mut effect, &[0.0; 64], &[0.0; 64]);
    assert!(after.iter().flatten().all(|sample| sample.to_bits() == 0));
    assert!(effect.tail_exhausted());
}
