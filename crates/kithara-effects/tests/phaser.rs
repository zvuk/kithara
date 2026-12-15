#![forbid(unsafe_code)]

//! Public phaser contract against an independent scalar all-pass model.

use std::{
    f64::consts::{PI, TAU},
    fmt::Debug,
    num::NonZeroU32,
};

use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit, FxPrepareError, FxSlot,
    phaser::{Center, Depth, Phaser, PhaserConfig, PhaserError, PhaserFeedback, Rate},
};
use kithara_test_utils::{bufpool::pools, kithara, kithara_platform::time::Duration};
use num_traits::ToPrimitive;

const STAGES: usize = 6;
const ENERGY_FLOOR: f64 = 1e-12;
const REGULAR: [usize; 1] = [64];
const IRREGULAR: [usize; 8] = [0, 1, 37, 64, 13, 50, 3, 257];

fn rate_of(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).expect("a nonzero rate")
}

fn param(index: usize, value: f64) -> FxParamChange {
    FxParamChange { index, value }
}

fn cycle_pattern(pattern: &[f32], len: usize) -> Vec<f32> {
    pattern.iter().copied().cycle().take(len).collect()
}

fn sine(hz: f64, fs: u32, len: usize, amplitude: f64) -> Vec<f32> {
    (0..len)
        .map(|n| {
            (amplitude * (TAU * hz * n.to_f64().expect("small test count") / f64::from(fs)).sin())
                .to_f32()
                .expect("bounded sine")
        })
        .collect()
}

fn config(rate: Rate, depth: Depth, center: Center, feedback: PhaserFeedback) -> PhaserConfig {
    PhaserConfig::builder()
        .rate(rate)
        .depth(depth)
        .center(center)
        .feedback(feedback)
        .build()
}

fn process_stereo(phaser: &mut Phaser, left_in: &[f32], right_in: &[f32]) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0_f32; left_in.len()], vec![0.0_f32; left_in.len()]];
    let [left_out, right_out] = &mut out;
    phaser
        .process([left_in, right_in], [left_out, right_out])
        .expect("equal stereo fixture planes");
    out
}

fn assert_stereo_bits(actual: &[Vec<f32>; 2], expected: &[Vec<f32>; 2]) {
    for (actual_ch, expected_ch) in actual.iter().zip(expected) {
        assert_eq!(actual_ch.len(), expected_ch.len());
        for (frame, (a, e)) in actual_ch.iter().zip(expected_ch).enumerate() {
            assert_eq!(a.to_bits(), e.to_bits(), "frame {frame}");
        }
    }
}

fn assert_near(actual: &[Vec<f32>; 2], expected: &[Vec<f64>; 2], what: &str) {
    for (ch, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        for (frame, (a, e)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (f64::from(*a) - e).abs() <= 1e-5 * e.abs().max(1.0),
                "{what}: ch {ch} frame {frame}: {a} != {e}"
            );
        }
    }
}

/// Independent scalar phaser: per-sample LFO, quarter-turn stereo offset,
/// normalized first-order all-pass stages, feedback of the previous wet
/// sample and energy-floor retirement after silent frames.
#[derive(Clone, Copy)]
struct Reference {
    fs: f64,
    rate: f64,
    depth: f64,
    center: f64,
    feedback: f64,
    phase: f64,
    state: [[f64; STAGES]; 2],
    memory: [f64; 2],
    armed: bool,
}

impl Reference {
    fn new(fs: u32, config: PhaserConfig) -> Self {
        Self {
            fs: f64::from(fs),
            rate: f64::from(config.rate()),
            depth: f64::from(config.depth()),
            center: f64::from(config.center()),
            feedback: f64::from(config.feedback()),
            phase: 0.0,
            state: [[0.0; STAGES]; 2],
            memory: [0.0; 2],
            armed: false,
        }
    }

    fn cutoff(&self, channel: usize) -> f64 {
        let turns = (self.phase + 0.25 * channel.to_f64().expect("small test count")) % 1.0;
        (self.center * 2.0_f64.powf(2.0 * self.depth * (TAU * turns).sin())).min(0.45 * self.fs)
    }

    fn advance(&mut self) {
        let next = self.phase + self.rate / self.fs;
        self.phase = if next >= 1.0 {
            next - next.floor()
        } else {
            next
        };
    }

    fn energy(&self, channel: usize) -> f64 {
        self.state[channel].iter().map(|s| s * s).sum::<f64>()
            + self.memory[channel] * self.memory[channel]
    }

    fn frame(&mut self, input: [f32; 2]) -> [f64; 2] {
        let silent = input == [0.0; 2];
        if silent && !self.armed {
            self.advance();
            return [0.0; 2];
        }
        self.armed = true;
        let mut out = [0.0; 2];
        for channel in 0..2 {
            let g = (PI * self.cutoff(channel) / self.fs).tan();
            let a = (1.0 - g) / (1.0 + g);
            let b = 2.0 * g.sqrt() / (1.0 + g);
            let mut x = f64::from(input[channel]) + self.feedback * self.memory[channel];
            for s in &mut self.state[channel] {
                let y = b * *s - a * x;
                *s = b * x + a * *s;
                x = y;
            }
            self.memory[channel] = x;
            out[channel] = x;
        }
        self.advance();
        if silent && self.energy(0) <= ENERGY_FLOOR && self.energy(1) <= ENERGY_FLOOR {
            self.state = [[0.0; STAGES]; 2];
            self.memory = [0.0; 2];
            self.armed = false;
        }
        out
    }

    fn run(&mut self, left: &[f32], right: &[f32]) -> [Vec<f64>; 2] {
        let mut out = [Vec::new(), Vec::new()];
        for (l, r) in left.iter().zip(right) {
            let [ol, or] = self.frame([*l, *r]);
            out[0].push(ol);
            out[1].push(or);
        }
        out
    }

    /// Silent frames until retirement, counting the retiring frame.
    fn frames_to_retire(&mut self) -> usize {
        let mut frames = 0;
        while self.armed {
            self.frame([0.0; 2]);
            frames += 1;
        }
        frames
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

#[kithara::test]
fn phaser_descriptors_are_immutable_across_rates_and_updates() {
    // The agreed domains, stated apart from the types under test.
    let agreed = [
        (
            f64::from(Rate::MIN),
            f64::from(Rate::MAX),
            f64::from(Rate::DEFAULT),
        ),
        (
            f64::from(Depth::MIN),
            f64::from(Depth::MAX),
            f64::from(Depth::DEFAULT),
        ),
        (
            f64::from(Center::MIN),
            f64::from(Center::MAX),
            f64::from(Center::DEFAULT),
        ),
        (
            f64::from(PhaserFeedback::MIN),
            f64::from(PhaserFeedback::MAX),
            f64::from(PhaserFeedback::DEFAULT),
        ),
    ];
    assert_eq!(
        agreed,
        [
            (0.05, 5.0, 0.4),
            (0.0, 1.0, 0.7),
            (100.0, 6000.0, 1000.0),
            (0.0, 0.85, 0.5),
        ]
    );
    assert_domain(Rate::MIN, Rate::MAX, Rate::DEFAULT, Rate::checked);
    assert_domain(Depth::MIN, Depth::MAX, Depth::DEFAULT, Depth::checked);
    assert_domain(Center::MIN, Center::MAX, Center::DEFAULT, Center::checked);
    assert_domain(
        PhaserFeedback::MIN,
        PhaserFeedback::MAX,
        PhaserFeedback::DEFAULT,
        PhaserFeedback::checked,
    );
    let (lin, log) = (FxParamMapping::Linear, FxParamMapping::Log);
    let (hz, ratio) = (FxParamUnit::Hertz, FxParamUnit::Ratio);
    let bounds = [
        (f64::from(Rate::MIN), f64::from(Rate::MAX), hz, log),
        (f64::from(Depth::MIN), f64::from(Depth::MAX), ratio, lin),
        (f64::from(Center::MIN), f64::from(Center::MAX), hz, log),
        (
            f64::from(PhaserFeedback::MIN),
            f64::from(PhaserFeedback::MAX),
            ratio,
            lin,
        ),
    ];
    let mut phaser = Phaser::new(rate_of(8000), rate_of(96_000), PhaserConfig::default()).unwrap();
    let (ptr, descs) = (phaser.parameters().as_ptr(), phaser.parameters().to_vec());
    assert_eq!(descs.len(), bounds.len());
    for (desc, (min, max, unit, map)) in descs.iter().zip(bounds) {
        assert_eq!(desc.range(), &(min..=max));
        assert_eq!((desc.unit(), desc.mapping()), (unit, Some(map)));
    }
    for (index, (_, max, _, _)) in bounds.into_iter().enumerate() {
        phaser.set(param(index, max)).unwrap();
    }
    for hz in [44_100, 96_000, 8000] {
        DeckEffect::update_sample_rate(&mut phaser, rate_of(hz));
        assert_eq!(
            (ptr, &descs[..]),
            (phaser.parameters().as_ptr(), phaser.parameters())
        );
    }
    let other = Phaser::new(rate_of(48_000), rate_of(48_000), PhaserConfig::default()).unwrap();
    assert_eq!(other.parameters(), &descs[..]);
}

#[kithara::test]
fn phaser_refuses_low_max_rate_bad_shapes_and_values() {
    let (rate, below, above) = (rate_of(48_000), rate_of(44_100), rate_of(96_000));
    let cfg = PhaserConfig::default();
    assert!(matches!(Phaser::new(rate, below, cfg), Err(PhaserError::SampleRate(f)) if f == below));
    assert!(matches!(
        FxSlot::prepare(&cfg, rate, below, &pools()),
        Err(FxPrepareError::Phaser(PhaserError::SampleRate(f))) if f == below
    ));

    let mut phaser = Phaser::new(rate, rate, cfg).unwrap();
    let input = [0.5_f32; 128];
    let (mut left, mut right) = ([0.125_f32; 128], [-0.25_f32; 127]);
    assert!(matches!(
        phaser.process([&input, &input], [&mut left, &mut right]),
        Err(PhaserError::Shape)
    ));
    assert_eq!((left, right), ([0.125; 128], [-0.25; 127]));
    assert!(phaser.tail_exhausted());

    for (index, value) in [
        (4, 0.0),
        (0, f64::from(Rate::MIN).next_down()),
        (1, f64::from(Depth::MAX).next_up()),
        (2, f64::NAN),
        (3, f64::from(PhaserFeedback::MAX).next_up()),
    ] {
        assert!(matches!(
            phaser.set(param(index, value)),
            Err(PhaserError::Parameter { index: i, .. }) if i == index
        ));
    }
    let mut control = Phaser::new(rate, rate, cfg).unwrap();
    assert!(matches!(phaser.retune(above), Err(PhaserError::SampleRate(f)) if f == above));
    DeckEffect::update_sample_rate(&mut phaser, above);
    let fixture = cycle_pattern(&[0.25, -0.5, 0.75, 0.0], 1024);
    assert_stereo_bits(
        &process_stereo(&mut phaser, &fixture, &fixture),
        &process_stereo(&mut control, &fixture, &fixture),
    );
}

#[kithara::test]
fn phaser_slot_prepares_independent_processors_with_its_controls() {
    let cfg = config(
        Rate::MAX,
        Depth::MAX,
        Center::checked(300.0).unwrap(),
        PhaserFeedback::MAX,
    );
    let rate = rate_of(48_000);
    let mut first = FxSlot::prepare(&cfg, rate, rate_of(96_000), &pools()).unwrap();
    let mut second = FxSlot::prepare(&cfg, rate, rate_of(96_000), &pools()).unwrap();
    let input = sine(440.0, 48_000, 2048, 0.5);
    let run = |effect: &mut Box<dyn DeckEffect>| {
        let mut out = [vec![0.0_f32; input.len()], vec![0.0_f32; input.len()]];
        let [l, r] = &mut out;
        effect.process([&input, &input], [l, r]);
        out
    };
    let once = run(&mut first);
    assert!(!first.tail_exhausted() && second.tail_exhausted());
    assert_stereo_bits(&run(&mut second), &once);
    let expected = Reference::new(48_000, cfg).run(&input, &input);
    assert_near(&once, &expected, "prepared controls");
}

fn run_phaser(
    config: PhaserConfig,
    rate: NonZeroU32,
    input: &[Vec<f32>; 2],
    blocks: &[usize],
    changes: &[(usize, FxParamChange)],
) -> [Vec<f32>; 2] {
    let length = input[0].len();
    let mut phaser = Phaser::new(rate, rate, config).expect("prepared phaser");
    let mut wet = [vec![0.0; length], vec![0.0; length]];
    let (mut changes, mut start) = (changes.iter().peekable(), 0);
    for block in blocks.iter().cycle() {
        if start == length {
            break;
        }
        while let Some((_, change)) = changes.next_if(|(at, _)| *at == start) {
            phaser.set(*change).expect("timed change valid");
        }
        let end = (start + block).min(changes.peek().map_or(length, |(at, _)| *at));
        let [left, right] = &mut wet;
        phaser
            .process(
                [&input[0][start..end], &input[1][start..end]],
                [&mut left[start..end], &mut right[start..end]],
            )
            .expect("equal fixture spans");
        start = end;
    }
    wet
}

#[kithara::test]
fn phaser_is_bit_identical_across_partitions_with_timed_depth_and_rate_changes() {
    let (rate, config) = (rate_of(48_000), PhaserConfig::default());
    let input = [
        cycle_pattern(&[0.25, -0.125, 0.0, 0.5], 4096),
        cycle_pattern(&[-0.5, 0.125, 0.25, -0.5], 4096),
    ];
    let timed = [
        (1025, 1, f64::from(Depth::MAX)),
        (1537, 0, f64::from(Rate::MAX)),
        (2305, 1, f64::from(Depth::MIN)),
        (3073, 0, f64::from(Rate::MIN)),
    ];
    let changes = timed.map(|(at, index, value)| (at, param(index, value)));
    let whole = run_phaser(config, rate, &input, &REGULAR, &changes);
    let partitioned = run_phaser(config, rate, &input, &IRREGULAR, &changes);
    assert_stereo_bits(&whole, &partitioned);

    let steady = run_phaser(config, rate, &input, &REGULAR, &[]);
    let divergence = (0..input[0].len()).find(|&f| {
        whole[0][f].to_bits() != steady[0][f].to_bits()
            || whole[1][f].to_bits() != steady[1][f].to_bits()
    });
    assert_eq!(divergence, Some(changes[0].0));

    // Every change, Rate included, lands as the independent model applies it.
    let mut reference = Reference::new(48_000, config);
    let mut expected = [Vec::new(), Vec::new()];
    for (frame, (&left, &right)) in input[0].iter().zip(&input[1]).enumerate() {
        for (_, index, value) in timed.iter().filter(|(at, _, _)| *at == frame) {
            match index {
                0 => reference.rate = *value,
                _ => reference.depth = *value,
            }
        }
        let [left, right] = reference.frame([left, right]);
        expected[0].push(left);
        expected[1].push(right);
    }
    assert_near(&whole, &expected, "timed depth and rate changes");
}

// `timeout(Long)` is 1s under Flash. Sixty seconds of this DSP is about
// 1.1 to 1.8s of real CPU, so the wall budget stays Long's 30s as a literal.
#[kithara::test(timeout(Duration::from_secs(30)))]
fn phaser_survives_sixty_seconds_of_extrema_and_abrupt_modulation() {
    let fs = 48_000;
    let mut phaser = Phaser::new(rate_of(fs), rate_of(fs), PhaserConfig::default()).unwrap();
    let left = sine(3_000.0, fs, 4800, 1.0);
    let right: Vec<f32> = cycle_pattern(&[1.0, -1.0, 1.0, 1.0, -1.0], 4800);
    let extremes = [
        [
            Rate::MAX.into(),
            Depth::MAX.into(),
            Center::MIN.into(),
            PhaserFeedback::MAX.into(),
        ],
        [
            Rate::MIN.into(),
            Depth::MIN.into(),
            Center::MAX.into(),
            PhaserFeedback::MIN.into(),
        ],
        [
            Rate::MAX.into(),
            Depth::MAX.into(),
            Center::MAX.into(),
            PhaserFeedback::MAX.into(),
        ],
        [
            Rate::MIN.into(),
            Depth::MAX.into(),
            Center::MIN.into(),
            PhaserFeedback::MIN.into(),
        ],
    ];
    // Lossless stages and feedback below one bound the wet energy:
    // ||y|| <= ||x|| / (1 - f) per channel from a cleared history.
    let gain = 1.0 / (1.0 - f64::from(PhaserFeedback::MAX));
    let energy = |plane: &[f32]| plane.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
    let (mut input, mut output) = ([0.0; 2], [0.0; 2]);
    for block in 0..600 {
        let values: [f64; 4] = extremes[block % extremes.len()];
        for (index, value) in values.into_iter().enumerate() {
            phaser.set(param(index, value)).unwrap();
        }
        let out = process_stereo(&mut phaser, &left, &right);
        assert!(out.iter().flatten().all(|sample| sample.is_finite()));
        for (channel, plane) in [&left, &right].into_iter().enumerate() {
            input[channel] += energy(plane);
            output[channel] += energy(&out[channel]);
        }
    }
    for channel in 0..2 {
        assert!(
            output[channel].sqrt() <= gain * input[channel].sqrt(),
            "channel {channel}: {output:?} against {input:?}"
        );
    }
}

/// Steady-state amplitude of `signal` at `hz` over the last `len` frames.
fn amplitude(signal: &[f64], hz: f64, fs: u32, len: usize) -> f64 {
    let start = signal.len() - len;
    let (mut re, mut im) = (0.0, 0.0);
    for (n, value) in signal.iter().enumerate().skip(start) {
        let (s, c) = (TAU * hz * n.to_f64().expect("small test count") / f64::from(fs)).sin_cos();
        re += value * s;
        im += value * c;
    }
    2.0 * re.hypot(im) / len.to_f64().expect("small test count")
}

#[kithara::test]
fn phaser_frozen_sweep_has_unity_wet_magnitude_and_three_equal_mix_notches() {
    let fs = 48_000;
    let center = 1000.0;
    let cfg = config(
        Rate::DEFAULT,
        Depth::MIN,
        Center::checked(center).unwrap(),
        PhaserFeedback::MIN,
    );
    let g = (PI * center / f64::from(fs)).tan();
    let notches = [15.0_f64, 45.0, 75.0]
        .map(|degrees| f64::from(fs) / PI * (g * degrees.to_radians().tan()).atan());
    assert!((notches[1] - center).abs() < 1e-9);
    let len = 48_000;
    for hz in notches.into_iter().chain([150.0, 700.0, 2_500.0]) {
        let input = sine(hz, fs, len, 0.5);
        let mut phaser = Phaser::new(rate_of(fs), rate_of(fs), cfg).unwrap();
        let wet = process_stereo(&mut phaser, &input, &input);
        let expected = Reference::new(fs, cfg).run(&input, &input);
        assert_near(&wet, &expected, "frozen sweep");
        let wet: Vec<f64> = wet[0].iter().map(|s| f64::from(*s)).collect();
        let mix: Vec<f64> = wet
            .iter()
            .zip(&input)
            .map(|(w, d)| 0.5 * (w + f64::from(*d)))
            .collect();
        let window = 24_000;
        assert!(
            (amplitude(&wet, hz, fs, window) - 0.5).abs() < 1e-3,
            "{hz} Hz wet"
        );
        let mixed = amplitude(&mix, hz, fs, window);
        if notches.contains(&hz) {
            assert!(mixed < 1e-3, "{hz} Hz is a notch: {mixed}");
        } else {
            assert!(mixed > 0.05, "{hz} Hz passes the mix: {mixed}");
        }
    }
}

#[kithara::test]
fn phaser_sweeps_two_octaves_in_quadrature_under_the_rate_ceiling() {
    let input = cycle_pattern(&[0.5, -0.25, 0.75, 0.0, -0.5], 8192);
    for (fs, center) in [(48_000, 1000.0), (8000, 6000.0), (1000, 100.0)] {
        let cfg = config(
            Rate::MAX,
            Depth::MAX,
            Center::checked(center).unwrap(),
            PhaserFeedback::DEFAULT,
        );
        let mut phaser = Phaser::new(rate_of(fs), rate_of(fs), cfg).unwrap();
        let wet = process_stereo(&mut phaser, &input, &input);
        assert_near(&wet, &Reference::new(fs, cfg).run(&input, &input), "sweep");
        assert!(
            wet[0]
                .iter()
                .zip(&wet[1])
                .any(|(l, r)| l.to_bits() != r.to_bits())
        );
    }
    let mut lowest =
        Phaser::new(NonZeroU32::MIN, NonZeroU32::MIN, PhaserConfig::default()).unwrap();
    let wet = process_stereo(&mut lowest, &input, &input);
    assert!(wet.iter().flatten().all(|sample| sample.is_finite()));
}

#[kithara::test]
fn phaser_retunes_in_place_preserving_center_and_history() {
    let cfg = config(Rate::MAX, Depth::MAX, Center::MAX, PhaserFeedback::MAX);
    let input = cycle_pattern(&[0.5, -0.25, 0.75, 0.0, -0.5], 3000);
    let mut phaser = Phaser::new(rate_of(44_100), rate_of(96_000), cfg).unwrap();
    let mut reference = Reference::new(44_100, cfg);
    let mut wet = [Vec::new(), Vec::new()];
    let mut expected = [Vec::new(), Vec::new()];
    for hz in [44_100, 8000, 96_000] {
        DeckEffect::update_sample_rate(&mut phaser, rate_of(hz));
        reference.fs = f64::from(hz);
        let [l, r] = process_stereo(&mut phaser, &input, &input);
        let [el, er] = reference.run(&input, &input);
        wet[0].extend(l);
        wet[1].extend(r);
        expected[0].extend(el);
        expected[1].extend(er);
    }
    assert_near(&wet, &expected, "retuned phaser");
}

/// Silent frames, counting the retiring one, until the phaser reports exhaustion.
fn frames_to_retire(phaser: &mut Phaser) -> usize {
    let mut frames = 0;
    while !phaser.tail_exhausted() {
        let _ = process_stereo(phaser, &[0.0], &[0.0]);
        frames += 1;
    }
    frames
}

#[kithara::test(timeout(Long))]
fn phaser_retires_on_the_exact_energy_bound_frame() {
    let fs = 48_000;
    let tone = sine(220.0, fs, 4800, 1.0);
    for feedback in [PhaserFeedback::MIN, PhaserFeedback::MAX] {
        let cfg = config(Rate::DEFAULT, Depth::DEFAULT, Center::MIN, feedback);
        let mut reference = Reference::new(fs, cfg);
        let _ = reference.run(&tone, &tone);
        let bound = reference.frames_to_retire();
        assert!(bound > 1);

        for blocks in [&REGULAR[..], &IRREGULAR[1..]] {
            let mut phaser = Phaser::new(rate_of(fs), rate_of(fs), cfg).unwrap();
            let _ = process_stereo(&mut phaser, &tone, &tone);
            let mut remaining = bound - 1;
            for &block in blocks.iter().cycle() {
                let count = block.min(remaining);
                if count == 0 {
                    break;
                }
                let silence = vec![0.0_f32; count];
                let _ = process_stereo(&mut phaser, &silence, &silence);
                remaining -= count;
            }
            assert!(
                !phaser.tail_exhausted(),
                "feedback {feedback:?} retired early"
            );
            let _ = process_stereo(&mut phaser, &[0.0], &[0.0]);
            assert!(
                phaser.tail_exhausted(),
                "feedback {feedback:?} retires on {bound}"
            );
            for (index, value) in [(3, 0.85), (1, 1.0), (2, 100.0), (0, 5.0)] {
                phaser.set(param(index, value)).unwrap();
                assert!(
                    phaser.tail_exhausted(),
                    "parameter {index} revives the tail"
                );
            }
            DeckEffect::update_sample_rate(&mut phaser, rate_of(fs));
            let after = process_stereo(&mut phaser, &[0.0; 512], &[0.0; 512]);
            assert!(after.iter().flatten().all(|s| s.to_bits() == 0));
            assert!(phaser.tail_exhausted());
        }
    }
}

#[kithara::test]
fn phaser_retune_during_decay_and_new_input_after_silence_follow_the_reference() {
    let cfg = config(Rate::MAX, Depth::MAX, Center::DEFAULT, PhaserFeedback::MAX);
    let tone = sine(330.0, 44_100, 2000, 0.8);
    let mut phaser = Phaser::new(rate_of(44_100), rate_of(48_000), cfg).unwrap();
    let mut reference = Reference::new(44_100, cfg);
    let _ = process_stereo(&mut phaser, &tone, &tone);
    let _ = reference.run(&tone, &tone);
    let silence = vec![0.0_f32; 300];
    let _ = process_stereo(&mut phaser, &silence, &silence);
    let _ = reference.run(&silence, &silence);
    phaser.retune(rate_of(48_000)).unwrap();
    reference.fs = 48_000.0;
    let bound = reference.frames_to_retire();
    let retired = frames_to_retire(&mut phaser);
    assert_eq!(retired, bound, "retune during decay keeps the energy bound");

    let mut block = vec![0.0_f32; 1024];
    block[700] = 0.5;
    let mut phaser = Phaser::new(rate_of(48_000), rate_of(48_000), cfg).unwrap();
    let mut reference = Reference::new(48_000, cfg);
    let wet = process_stereo(&mut phaser, &block, &block);
    let expected = reference.run(&block, &block);
    assert_near(&wet, &expected, "silence then new input");
    assert!(
        wet.iter()
            .all(|plane| plane[..700].iter().all(|s| s.to_bits() == 0))
    );
    assert!(!phaser.tail_exhausted());

    let mut gap = tone[..64].to_vec();
    gap.extend(vec![0.0_f32; 200_000]);
    gap.extend(&tone[..64]);
    let mut phaser = Phaser::new(rate_of(48_000), rate_of(48_000), cfg).unwrap();
    let wet = process_stereo(&mut phaser, &gap, &gap);
    let expected = Reference::new(48_000, cfg).run(&gap, &gap);
    assert_near(&wet, &expected, "retire inside a block and rearm");
    assert!(
        wet.iter()
            .all(|plane| plane[199_000..200_064].iter().all(|s| s.to_bits() == 0)),
        "the tail retires inside the block before new input"
    );
    assert!(
        wet.iter()
            .all(|plane| plane[200_064..].iter().any(|s| *s != 0.0))
    );
}
