#![forbid(unsafe_code)]

//! Public chorus contract against an independent scalar delay model.

use std::{f64::consts::TAU, fmt::Debug, num::NonZeroU32};

use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit,
    chorus::{BaseDelay, Chorus, ChorusConfig, ChorusError, Depth, Rate, StereoPhase},
};
use kithara_test_utils::{
    bufpool::{pools, pools_with_budget},
    kithara,
};
use num_traits::ToPrimitive;

const REGULAR: [usize; 1] = [64];
const IRREGULAR: [usize; 8] = [0, 1, 37, 64, 13, 50, 3, 257];

fn rate_of(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).expect("a nonzero rate")
}

fn cycle_pattern(pattern: &[f32], len: usize) -> Vec<f32> {
    pattern.iter().copied().cycle().take(len).collect()
}

fn param(index: usize, value: f64) -> FxParamChange {
    FxParamChange { index, value }
}

fn default_tail(rate: NonZeroU32) -> usize {
    declared_tail_frames(rate, BaseDelay::DEFAULT, Depth::DEFAULT)
}

fn process_stereo(chorus: &mut Chorus, left_in: &[f32], right_in: &[f32]) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0_f32; left_in.len()], vec![0.0_f32; left_in.len()]];
    let [left_out, right_out] = &mut out;
    chorus
        .process([left_in, right_in], [left_out, right_out])
        .expect("equal stereo fixture planes");
    out
}

fn assert_stereo_bits(actual: &[Vec<f32>; 2], expected: &[Vec<f32>; 2]) {
    for (actual_ch, expected_ch) in actual.iter().zip(expected) {
        for (a, e) in actual_ch.iter().zip(expected_ch) {
            assert_eq!(a.to_bits(), e.to_bits());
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
    for bad in [
        lo.next_down(),
        hi.next_up(),
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        assert!(checked(bad).is_none(), "refuse {bad}");
    }
    for ok in [lo, hi, default.into(), lo + (hi - lo) * 0.5] {
        assert_eq!(
            checked(ok).expect("admitted").into().to_bits(),
            ok.to_bits()
        );
    }
    assert_eq!(checked(default.into()), Some(default));
}

#[kithara::test]
fn chorus_controls_admit_their_bounds_and_refuse_out_of_range_values() {
    assert_domain(
        BaseDelay::MIN,
        BaseDelay::MAX,
        BaseDelay::DEFAULT,
        BaseDelay::checked,
    );
    assert_domain(Rate::MIN, Rate::MAX, Rate::DEFAULT, Rate::checked);
    assert_domain(Depth::MIN, Depth::MAX, Depth::DEFAULT, Depth::checked);
    assert_domain(
        StereoPhase::MIN,
        StereoPhase::MAX,
        StereoPhase::DEFAULT,
        StereoPhase::checked,
    );
    assert!(f64::from(BaseDelay::MIN) > 0.0);
}

#[kithara::test]
fn chorus_descriptors_are_immutable_across_rates_and_updates() {
    let (lin, log) = (FxParamMapping::Linear, FxParamMapping::Log);
    let (sec, hz_u, rat) = (FxParamUnit::Seconds, FxParamUnit::Hertz, FxParamUnit::Ratio);
    let bounds = [
        (
            f64::from(BaseDelay::MIN),
            f64::from(BaseDelay::MAX),
            sec,
            lin,
        ),
        (f64::from(Rate::MIN), f64::from(Rate::MAX), hz_u, log),
        (f64::from(Depth::MIN), f64::from(Depth::MAX), sec, lin),
        (
            f64::from(StereoPhase::MIN),
            f64::from(StereoPhase::MAX),
            rat,
            lin,
        ),
    ];
    let updates = [
        f64::from(BaseDelay::MAX),
        f64::from(Rate::MIN),
        f64::from(Depth::MIN),
        f64::from(StereoPhase::MIN),
    ];
    let cfg = ChorusConfig::default();
    let mut expected = None;
    for hz in [8000, 44_100, 48_000, 96_000] {
        let rate = rate_of(hz);
        let mut chorus = Chorus::new(rate, rate, cfg, &pools()).unwrap();
        let descs = chorus.parameters().to_vec();
        assert_eq!(descs.len(), bounds.len());
        for (desc, (min, max, unit, map)) in descs.iter().zip(bounds) {
            assert_eq!(desc.range(), &(min..=max));
            assert_eq!((desc.unit(), desc.mapping()), (unit, Some(map)));
            assert!(desc.contains(min) && desc.contains(max) && !desc.contains(f64::NAN));
        }
        let ptr = chorus.parameters().as_ptr();
        for (index, value) in updates.into_iter().enumerate() {
            chorus.set(param(index, value)).unwrap();
        }
        assert_eq!(
            (ptr, &descs[..]),
            (chorus.parameters().as_ptr(), chorus.parameters())
        );
        assert!(chorus.tail_exhausted());
        if let Some(prev) = &expected {
            assert_eq!(prev, &descs);
        }
        expected = Some(descs);
    }

    let mut chorus = Chorus::new(rate_of(8000), rate_of(96_000), cfg, &pools()).unwrap();
    let (ptr, descs) = (chorus.parameters().as_ptr(), chorus.parameters().to_vec());
    for hz in [44_100, 48_000, 96_000, 8000] {
        DeckEffect::update_sample_rate(&mut chorus, rate_of(hz));
        assert_eq!(
            (ptr, &descs[..]),
            (chorus.parameters().as_ptr(), chorus.parameters())
        );
    }
}

#[kithara::test]
fn chorus_refuses_rate_above_max_rate_tight_pools_and_bad_shapes() {
    let (rate, below, above) = (rate_of(48_000), rate_of(44_100), rate_of(96_000));
    let cfg = ChorusConfig::default();
    assert!(
        matches!(Chorus::new(rate, below, cfg, &pools()), Err(ChorusError::Geometry(f)) if f == below)
    );
    assert!(matches!(
        Chorus::new(rate, rate, cfg, &pools_with_budget(64)),
        Err(ChorusError::Pool(_))
    ));

    let mut actual = Chorus::new(rate, rate, cfg, &pools()).unwrap();
    let mut control = Chorus::new(rate, rate, cfg, &pools()).unwrap();
    let input = [1.0_f32; 2048];
    let _ = process_stereo(&mut actual, &input, &input);
    let _ = process_stereo(&mut control, &input, &input);

    let (mut left, mut right) = ([0.125_f32; 128], [-0.25_f32; 127]);
    assert!(matches!(
        actual.process([&input[..128], &input[..128]], [&mut left, &mut right]),
        Err(ChorusError::Shape)
    ));
    assert_eq!((left, right), ([0.125; 128], [-0.25; 127]));

    let bad_params = [
        (4, 0.0),
        (usize::MAX, 0.0),
        (0, f64::from(BaseDelay::MIN).next_down()),
        (1, f64::from(Rate::MAX).next_up()),
        (2, f64::NAN),
        (3, f64::INFINITY),
    ];
    for (index, value) in bad_params {
        assert!(matches!(
            actual.set(param(index, value)),
            Err(ChorusError::Parameter { index: i, value: v })
                if i == index && (v == value || (v.is_nan() && value.is_nan()))
        ));
    }
    assert!(matches!(actual.retune(above), Err(ChorusError::Geometry(f)) if f == above));

    let silence = [0.0_f32; 512];
    let actual_out = process_stereo(&mut actual, &silence, &silence);
    let control_out = process_stereo(&mut control, &silence, &silence);
    assert_stereo_bits(&actual_out, &control_out);
}

#[kithara::test]
fn chorus_extrema_stay_finite_and_inside_prepared_storage() {
    let input = cycle_pattern(&[0.25_f32, -0.125, 0.0, 0.5], 4096);
    for base_delay in [BaseDelay::MIN, BaseDelay::MAX] {
        for rate in [Rate::MIN, Rate::MAX] {
            for depth in [Depth::MIN, Depth::MAX] {
                for sp in [StereoPhase::MIN, StereoPhase::MAX] {
                    let cfg = ChorusConfig::builder()
                        .base_delay(base_delay)
                        .rate(rate)
                        .depth(depth)
                        .stereo_phase(sp)
                        .build();
                    for sr in [rate_of(96_000), NonZeroU32::MIN] {
                        let mut chorus = Chorus::new(sr, sr, cfg, &pools()).unwrap();
                        let out = process_stereo(&mut chorus, &input, &input);
                        assert!(out.iter().flatten().all(|sample| sample.is_finite()));
                    }
                }
            }
        }
    }
}

fn read_frame(history: &[f64], delay: usize) -> f64 {
    history.len().checked_sub(delay).map_or(0.0, |i| history[i])
}

/// Independent unbounded `f64` chorus matching the linear delay read and
/// frame-clocked LFO contract.
fn scalar_chorus(input: [&[f32]; 2], fs: u32, config: ChorusConfig) -> [Vec<f64>; 2] {
    let (fs, base_delay, depth, rate, stereo_phase) = (
        f64::from(fs),
        f64::from(config.base_delay()),
        f64::from(config.depth()),
        f64::from(config.rate()),
        f64::from(config.stereo_phase()),
    );
    std::array::from_fn(|channel| {
        let offset = if channel == 0 { 0.0 } else { stereo_phase };
        let (mut history, mut phase) = (Vec::new(), 0.0_f64);
        input[channel]
            .iter()
            .map(|sample| {
                let p = (phase + offset).rem_euclid(1.0);
                let unipolar = 0.5 + 0.5 * (TAU * p).sin();
                let d = (base_delay * fs).max(1.0) + (depth * fs) * unipolar;
                let (whole, frac) = (
                    d.floor().to_usize().expect("non-negative delay"),
                    d - d.floor(),
                );
                let newer = read_frame(&history, whole);
                let output = newer + frac * (read_frame(&history, whole + 1) - newer);
                history.push(f64::from(*sample));
                let next = phase + rate / fs;
                phase = if next >= 1.0 {
                    next - next.floor()
                } else {
                    next
                };
                output
            })
            .collect()
    })
}

fn run_chorus(
    config: ChorusConfig,
    rate: NonZeroU32,
    input: &[Vec<f32>; 2],
    blocks: &[usize],
    changes: &[(usize, FxParamChange)],
) -> [Vec<f32>; 2] {
    let length = input[0].len();
    let mut chorus = Chorus::new(rate, rate, config, &pools()).expect("chorus fits pools");
    let mut wet = [vec![0.0; length], vec![0.0; length]];
    let (mut changes, mut start) = (changes.iter().peekable(), 0);
    for block in blocks.iter().cycle() {
        if start == length {
            break;
        }
        while let Some((_, change)) = changes.next_if(|(at, _)| *at == start) {
            chorus.set(*change).expect("timed change valid");
        }
        let end = (start + block).min(changes.peek().map_or(length, |(at, _)| *at));
        let [left, right] = &mut wet;
        chorus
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
fn chorus_is_bit_identical_across_partitions_with_timed_rate_and_depth_changes() {
    let (rate, config) = (rate_of(48_000), ChorusConfig::default());
    let input = [
        cycle_pattern(&[0.25, -0.125, 0.0, 0.5], 4096),
        cycle_pattern(&[-0.5, 0.125, 0.25, -0.5], 4096),
    ];
    let changes = [
        (1025, param(2, f64::from(Depth::MAX))),
        (1537, param(1, f64::from(Rate::MAX))),
        (2305, param(2, f64::from(Depth::MIN))),
        (3073, param(1, f64::from(Rate::MIN))),
    ];

    let whole = run_chorus(config, rate, &input, &REGULAR, &changes);
    let partitioned = run_chorus(config, rate, &input, &IRREGULAR, &changes);
    assert_stereo_bits(&whole, &partitioned);

    let steady = run_chorus(config, rate, &input, &REGULAR, &[]);
    let divergence = (0..input[0].len()).find(|&f| {
        whole[0][f].to_bits() != steady[0][f].to_bits()
            || whole[1][f].to_bits() != steady[1][f].to_bits()
    });
    assert_eq!(divergence, Some(changes[0].0));

    let mut chorus = Chorus::new(rate, rate, config, &pools()).unwrap();
    let _ = process_stereo(&mut chorus, &[1.0], &[-0.5]);
    assert!(!chorus.tail_exhausted());
    advance_chorus(&mut chorus, default_tail(rate), 0.0);
    assert!(chorus.tail_exhausted());
    let re_out = process_stereo(&mut chorus, &vec![0.25_f32; 1024], &vec![-0.125_f32; 1024]);
    assert!(!chorus.tail_exhausted() && re_out.iter().flatten().any(|s| s.abs() > 1e-6));
}

#[kithara::test]
fn chorus_stereo_phase_and_modulation_match_scalar_reference() {
    let (rate, length) = (rate_of(48_000), 4096);
    let lane = cycle_pattern(&[0.25, -0.125, 0.0, 0.5], length);

    let (mut impulse_left, silence) = (vec![0.0_f32; length], vec![0.0_f32; length]);
    impulse_left[0] = 1.0;
    let mut chorus = Chorus::new(rate, rate, ChorusConfig::default(), &pools()).unwrap();
    let impulse_out = process_stereo(&mut chorus, &impulse_left, &silence);
    assert_eq!(
        (impulse_out[0][0].to_bits(), impulse_out[1][0].to_bits()),
        (0, 0)
    );

    for stereo_phase in [
        StereoPhase::MIN,
        StereoPhase::checked(0.25).unwrap(),
        StereoPhase::checked(0.5).unwrap(),
        StereoPhase::MAX,
    ] {
        let config = ChorusConfig::builder().stereo_phase(stereo_phase).build();
        let mut chorus = Chorus::new(rate, rate, config, &pools()).unwrap();
        let actual = process_stereo(&mut chorus, &lane, &lane);
        let [left, right] = &actual;
        if stereo_phase == StereoPhase::MIN || stereo_phase == StereoPhase::MAX {
            assert!(
                left.iter()
                    .zip(right)
                    .all(|(l, r)| l.to_bits() == r.to_bits())
            );
        } else {
            assert!(
                left.iter()
                    .zip(right)
                    .any(|(l, r)| l.to_bits() != r.to_bits())
            );
        }
        let expected = scalar_chorus([&lane, &lane], rate.get(), config);
        for (ch, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            for (frame, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                assert!(
                    (f64::from(*actual) - expected).abs() <= 1e-5,
                    "phase {stereo_phase:?}, ch {ch}, frame {frame}: {actual} != {expected}"
                );
            }
        }
    }
}

fn advance_chorus(chorus: &mut Chorus, mut frames: usize, sample: f32) -> [f32; 2] {
    let (input, mut left, mut right, mut last) = ([sample; 512], [0.0; 512], [0.0; 512], [0.0; 2]);
    while frames > 0 {
        let count = frames.min(input.len());
        let slice = input.get(..count).expect("bounded span");
        let (out_l, out_r) = (
            left.get_mut(..count).expect("l"),
            right.get_mut(..count).expect("r"),
        );
        chorus
            .process([slice, slice], [out_l, out_r])
            .expect("equal fixture spans");
        let idx = count.wrapping_sub(1);
        last = [*left.get(idx).expect("l"), *right.get(idx).expect("r")];
        frames = frames.wrapping_sub(count);
    }
    last
}

fn declared_tail_frames(rate: NonZeroU32, base_delay: BaseDelay, depth: Depth) -> usize {
    let fs = f64::from(rate.get());
    let base_frames = (f64::from(base_delay) * fs).max(1.0);
    let depth_frames = f64::from(depth) * fs;
    (base_frames + depth_frames)
        .ceil()
        .to_usize()
        .expect("fixture geometry fits usize")
        + 1
}

#[kithara::test]
fn chorus_retune_preserves_history_and_active_tail() {
    let (low, target, high) = (rate_of(44_100), rate_of(48_000), rate_of(96_000));
    let config = ChorusConfig::default();

    let mut input = [vec![0.0_f32; 512], vec![0.0_f32; 512]];
    (input[0][511], input[1][511]) = (1.0, -0.5);
    let mut retuned = Chorus::new(low, high, config, &pools()).unwrap();
    let _ = process_stereo(&mut retuned, &input[0], &input[1]);
    DeckEffect::update_sample_rate(&mut retuned, target);
    let silence = vec![0.0_f32; 2048];
    let tail = process_stereo(&mut retuned, &silence, &silence);
    assert!(tail.iter().flatten().any(|sample| sample.abs() > 1e-6));

    let mut chorus = Chorus::new(low, high, config, &pools()).unwrap();
    let age = 147;
    advance_chorus(&mut chorus, 1, 1.0);
    advance_chorus(&mut chorus, age, 0.0);
    chorus.retune(target).unwrap();
    advance_chorus(&mut chorus, default_tail(target) - age - 1, 0.0);
    assert!(!chorus.tail_exhausted());
    advance_chorus(&mut chorus, 1, 0.0);
    assert!(chorus.tail_exhausted());

    let mut chorus = Chorus::new(low, high, config, &pools()).unwrap();
    advance_chorus(&mut chorus, 1, 1.0);
    advance_chorus(&mut chorus, default_tail(low), 0.0);
    assert!(chorus.tail_exhausted());
    chorus.retune(target).unwrap();
    assert!(chorus.tail_exhausted());
    assert_eq!(advance_chorus(&mut chorus, 512, 0.0), [0.0; 2]);
}

#[kithara::test]
fn chorus_tail_exhaustion_matches_declared_frame_bound() {
    let (rate, config) = (rate_of(48_000), ChorusConfig::default());
    let mut chorus = Chorus::new(rate, rate, config, &pools()).unwrap();
    assert!(chorus.tail_exhausted());

    let (mut left, mut right) = ([0.0_f32], [0.0_f32]);
    let _ = process_stereo(&mut chorus, &[1.0], &[0.0]);
    assert!(!chorus.tail_exhausted());

    let mut right_only = Chorus::new(rate, rate, config, &pools()).unwrap();
    let _ = process_stereo(&mut right_only, &[0.0], &[-0.5]);
    assert!(!right_only.tail_exhausted());

    let bound = default_tail(rate);
    advance_chorus(&mut chorus, bound - 1, 0.0);
    assert!(!chorus.tail_exhausted());

    chorus
        .process([&[0.0], &[0.0]], [&mut left, &mut right])
        .unwrap();
    assert!(left[0].abs() <= 1e-6 && right[0].abs() <= 1e-6 && chorus.tail_exhausted());

    let silence = vec![0.0_f32; 1024];
    let (mut after_l, mut after_r) = (vec![0.125_f32; 1024], vec![-0.25_f32; 1024]);
    chorus
        .process([&silence, &silence], [&mut after_l, &mut after_r])
        .unwrap();
    assert!(after_l.iter().chain(&after_r).all(|s| s.to_bits() == 0));

    chorus.set(param(1, f64::from(Rate::MAX))).unwrap();
    assert!(chorus.tail_exhausted());
    assert_eq!(advance_chorus(&mut chorus, 512, 0.0), [0.0; 2]);

    let mut extended = Chorus::new(rate, rate, config, &pools()).unwrap();
    advance_chorus(&mut extended, 1, 1.0);
    extended.set(param(0, f64::from(BaseDelay::MAX))).unwrap();
    let new_bound = declared_tail_frames(rate, BaseDelay::MAX, Depth::DEFAULT);
    assert!(new_bound > bound);
    advance_chorus(&mut extended, bound, 0.0);
    assert!(!extended.tail_exhausted());
    advance_chorus(&mut extended, new_bound - bound - 1, 0.0);
    assert!(!extended.tail_exhausted());
    advance_chorus(&mut extended, 1, 0.0);
    assert!(extended.tail_exhausted());
}

#[kithara::test]
fn chorus_retune_preserves_aged_impulse_without_premature_clearing() {
    let (low, target, high) = (rate_of(44_100), rate_of(48_000), rate_of(96_000));
    let config = ChorusConfig::builder()
        .base_delay(BaseDelay::checked(0.012).unwrap())
        .depth(Depth::MIN)
        .build();
    let mut chorus = Chorus::new(low, high, config, &pools()).unwrap();
    let _ = process_stereo(&mut chorus, &[1.0], &[-0.5]);
    advance_chorus(&mut chorus, 500, 0.0);
    chorus.retune(target).unwrap();
    let out = process_stereo(&mut chorus, &[0.0; 76], &[0.0; 76]);
    let mut want = [vec![0.0_f32; 76], vec![0.0_f32; 76]];
    (want[0][75], want[1][75]) = (1.0, -0.5);
    assert_stereo_bits(&out, &want);
    assert!(!chorus.tail_exhausted());
    let last = process_stereo(&mut chorus, &[0.0], &[0.0]);
    assert!(last[0][0].to_bits() == 0 && last[1][0].to_bits() == 0 && chorus.tail_exhausted());

    let mut down = Chorus::new(target, high, config, &pools()).unwrap();
    let _ = process_stereo(&mut down, &[1.0], &[-0.5]);
    advance_chorus(&mut down, 550, 0.0);
    assert!(!down.tail_exhausted());
    down.retune(low).unwrap();
    assert!(down.tail_exhausted());
    assert_eq!(advance_chorus(&mut down, 64, 0.0), [0.0; 2]);
}

#[kithara::test]
fn chorus_parameter_jumps_crossfade_without_discontinuity() {
    let rate = rate_of(48_000);
    let frames = 8_400;
    let fs = f64::from(rate.get());
    let tone = |i: usize, shift: f64| -> f32 {
        let t = (i.to_f64().expect("frame") + shift) / fs;
        let v = 0.55 * (TAU * 440.0 * t).sin() + 0.35 * (TAU * 697.0 * t).cos();
        v.to_f32().expect("bounded tone")
    };
    let input = [
        (0..frames).map(|i| tone(i, 0.0)).collect::<Vec<_>>(),
        (0..frames).map(|i| tone(i, 19.0)).collect::<Vec<_>>(),
    ];
    let config = ChorusConfig::builder()
        .base_delay(BaseDelay::MIN)
        .depth(Depth::MIN)
        .stereo_phase(StereoPhase::MIN)
        .build();
    let changes = [
        (2_000, param(0, 0.0175)),
        (3_600, param(0, f64::from(BaseDelay::MAX))),
        (5_200, param(2, f64::from(Depth::MAX))),
        (5_200, param(3, 0.5)),
        (6_800, param(0, f64::from(BaseDelay::MIN))),
        (6_800, param(2, f64::from(Depth::MIN))),
    ];
    let regular = run_chorus(config, rate, &input, &REGULAR, &changes);
    let irregular = run_chorus(config, rate, &input, &IRREGULAR, &changes);
    assert_stereo_bits(&regular, &irregular);
    for (ch, plane) in regular.iter().enumerate() {
        let max_step = plane[1_600..]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_step <= 0.10,
            "ch {ch} clicked across parameter jump: max step {max_step}"
        );
    }
    let settled_cfg = ChorusConfig::builder()
        .base_delay(BaseDelay::MIN)
        .depth(Depth::MIN)
        .stereo_phase(StereoPhase::checked(0.5).expect("half turn"))
        .build();
    let reference = run_chorus(settled_cfg, rate, &input, &REGULAR, &[]);
    for ch in 0..2 {
        for f in 7_800..frames {
            assert!(
                (regular[ch][f] - reference[ch][f]).abs() <= 1e-6,
                "ch {ch} frame {f} did not converge after 20 ms ramp"
            );
        }
    }
}

#[kithara::test]
fn chorus_pending_fade_retirement_clears_stale_long_delay_history() {
    let rate = rate_of(48_000);
    let config = ChorusConfig::builder()
        .base_delay(BaseDelay::MAX)
        .depth(Depth::MIN)
        .stereo_phase(StereoPhase::MIN)
        .build();
    let mut chorus = Chorus::new(rate, rate, config, &pools()).unwrap();
    let _ = process_stereo(&mut chorus, &[1.0], &[-0.75]);
    chorus.set(param(0, f64::from(BaseDelay::MIN))).unwrap();
    advance_chorus(&mut chorus, 100, 0.0);
    chorus.set(param(0, 0.010)).unwrap();
    advance_chorus(&mut chorus, 860, 0.0);
    assert!(chorus.tail_exhausted());

    chorus.set(param(0, f64::from(BaseDelay::MAX))).unwrap();
    assert!(chorus.tail_exhausted());
    let mut probe_l = vec![0.0_f32; 1_600];
    let mut probe_r = vec![0.0_f32; 1_600];
    (probe_l[0], probe_r[0]) = (0.125, -0.25);
    let out = process_stereo(&mut chorus, &probe_l, &probe_r);
    assert!(
        out[0][..1_440]
            .iter()
            .chain(&out[1][..1_440])
            .all(|s| s.to_bits() == 0),
        "retired impulse leaked back after restoring 30 ms base delay"
    );
    assert_eq!((out[0][1_440], out[1][1_440]), (0.125, -0.25));
}

#[kithara::test]
fn chorus_retune_preserves_normalized_crossfade_progress() {
    let (high, low) = (rate_of(96_000), rate_of(48_000));
    let config = ChorusConfig::builder()
        .base_delay(BaseDelay::checked(0.025).unwrap())
        .depth(Depth::MIN)
        .stereo_phase(StereoPhase::MIN)
        .build();
    let mut chorus = Chorus::new(high, high, config, &pools()).unwrap();
    advance_chorus(&mut chorus, 3_000, 0.2);
    chorus.set(param(0, f64::from(BaseDelay::MIN))).unwrap();
    advance_chorus(&mut chorus, 200, 0.2);
    let before = advance_chorus(&mut chorus, 760, 0.8);
    assert!(
        (before[0] - 0.5).abs() <= 1e-5 && (before[1] - 0.5).abs() <= 1e-5,
        "expected 50% blend at 960/1920 frames before retune, got {before:?}"
    );

    chorus.retune(low).unwrap();
    let hold = vec![0.8_f32; 500];
    let after = process_stereo(&mut chorus, &hold, &hold);
    for ch in 0..2 {
        assert!(
            (after[ch][0] - before[ch]).abs() <= 1e-3,
            "ch {ch} jumped across 96->48 kHz retune: {} -> {}",
            before[ch],
            after[ch][0]
        );
        assert!(
            (after[ch][239] - 0.65).abs() <= 1e-5,
            "ch {ch} lost 75% ramp progress after retune: {}",
            after[ch][239]
        );
        assert!(
            (after[ch][479] - 0.8).abs() <= 1e-6,
            "ch {ch} did not complete remaining half of ramp at new rate: {}",
            after[ch][479]
        );
    }
}
