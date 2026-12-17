#![forbid(unsafe_code)]

use std::{
    f32::consts::{FRAC_PI_4, TAU},
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_config::ConfigOwner;
use kithara_effects::{Ceiling, LimiterConfig, LookaheadMs, PeakLimiter, ReleaseMs};
use kithara_fixture_media::reconstruction::true_peak_kernel;
use kithara_test_utils::{bufpool::pools, kithara};

const RATE: u32 = 48_000;
/// 5 ms at [`RATE`]: the frames a control takes to reach its target.
const TRANSITION_FRAMES: usize = 240;
/// The lookahead the delayed runs use, in milliseconds and in frames at [`RATE`].
const LOOKAHEAD_MS: f32 = 5.0;
const LOOKAHEAD_FRAMES: usize = 240;
const HIGH: f32 = 0.98;
/// A constant the limiter always cuts: its output over its input is the gain applied.
const DRIVE: f32 = 2.0;
/// The true-peak margin over the ceiling in force.
const TOLERANCE_DB: f32 = 0.1;
/// Caller blocks of uneven lengths, cut again at every control's frame.
const BLOCKS: [usize; 8] = [7, 64, 1, 128, 100, 333, 256, 512];

/// Three decibels under [`HIGH`].
fn low() -> f32 {
    HIGH * 10.0_f32.powf(-3.0 / 20.0)
}

fn db(ratio: f32) -> f32 {
    20.0 * ratio.log10()
}

fn ceiling(value: f32) -> Ceiling {
    Ceiling::try_from(value).expect("fixture ceilings are in range")
}

fn limiter(lookahead_ms: f32) -> PeakLimiter {
    let rate = NonZeroU32::new(RATE).expect("rate is non-zero");
    PeakLimiter::new(
        rate,
        rate,
        NonZeroUsize::new(2).expect("stereo is non-zero"),
        LimiterConfig::builder()
            .ceiling(ceiling(HIGH))
            .release_ms(ReleaseMs::try_from(50.0).expect("limiter release"))
            .lookahead_ms(LookaheadMs::try_from(lookahead_ms).expect("limiter lookahead"))
            .build(),
        &pools(),
    )
    .expect("a stereo limiter fits the detector and the test region")
}

/// The delayed runs and the frames they trail by.
fn lookaheads() -> [(f32, usize); 2] {
    [(0.0, 0), (LOOKAHEAD_MS, LOOKAHEAD_FRAMES)]
}

#[derive(Clone, Copy, Debug)]
enum Control {
    Ceiling(f32),
    Enabled(bool),
}

/// Runs both planes through `limiter` in [`BLOCKS`], applying each control
/// before the block that starts on its frame.
fn run(
    limiter: &mut PeakLimiter,
    left: &mut [f32],
    right: &mut [f32],
    controls: &[(usize, Control)],
) {
    let frames = left.len();
    let mut start = 0;
    let mut pending = controls.iter().peekable();
    for block in BLOCKS.iter().cycle() {
        while let Some(&(_, control)) = pending.next_if(|(frame, _)| *frame <= start) {
            match control {
                Control::Ceiling(value) => limiter.set_ceiling(ceiling(value)),
                Control::Enabled(enabled) => limiter.set_enabled(enabled),
            }
        }
        if start == frames {
            break;
        }
        let next = pending.peek().map_or(frames, |(frame, _)| *frame);
        let end = (start + block).min(next).min(frames);
        limiter.process_planar(&mut [&mut left[start..end], &mut right[start..end]]);
        start = end;
    }
}

/// A loud mix whose true peak sits between its samples: a 997 Hz tone and a
/// quarter-rate tone an eighth of a cycle off its samples.
fn loud_mix(frames: usize, scale: f32, phase: f32) -> Vec<f32> {
    let rate = usize::try_from(RATE).expect("the rate fits usize");
    let turn = |hz: usize, frame: usize| {
        let position = u16::try_from(hz * frame % rate).expect("a cycle position fits u16");
        let whole = u16::try_from(rate).expect("the rate fits u16");
        TAU * f32::from(position) / f32::from(whole)
    };
    (0..frames)
        .map(|frame| {
            scale
                * 1.25_f32.mul_add(
                    (turn(997, frame) + phase).sin(),
                    0.95 * (turn(rate / 4, frame) + FRAC_PI_4 + phase).sin(),
                )
        })
        .collect()
}

/// The largest reconstructed magnitude after each sample of `range`, every
/// interval interpolated from its whole neighbourhood in `samples`.
fn true_peak(samples: &[f32], range: Range<usize>) -> f32 {
    const HALF_WIDTH: isize = 32;
    let (sinc, window) = true_peak_kernel();
    let mut peak = 0.0_f32;
    for index in range {
        for (sinc, window) in sinc.iter().zip(window) {
            let mut value = 0.0_f32;
            for (tap, (&sinc, &window)) in (-HALF_WIDTH..=HALF_WIDTH).zip(sinc.iter().zip(window)) {
                if let Some(&sample) = index
                    .checked_add_signed(tap)
                    .and_then(|position| samples.get(position))
                {
                    value += (sample * sinc) * window;
                }
            }
            peak = peak.max(value.abs());
        }
    }
    peak
}

/// The largest sample magnitude over `range` of `samples`.
fn sample_peak(samples: &[f32], range: Range<usize>) -> f32 {
    samples[range]
        .iter()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
}

/// Runs a constant `drive` on both planes for `frames` frames; returns the
/// lowest gain the output shows.
fn process(limiter: &mut PeakLimiter, drive: f32, frames: usize) -> f32 {
    let (mut left, mut right) = (vec![drive; frames], vec![drive; frames]);
    limiter.process_planar(&mut [&mut left, &mut right]);
    left.iter()
        .map(|sample| sample / drive)
        .fold(1.0_f32, f32::min)
}

/// The largest change between neighbouring values of `values`.
fn steepest(values: &[f32]) -> f32 {
    values
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .fold(0.0, f32::max)
}

fn non_increasing(values: &[f32]) -> bool {
    values.windows(2).all(|pair| pair[1] <= pair[0])
}

fn non_decreasing(values: &[f32]) -> bool {
    values.windows(2).all(|pair| pair[1] >= pair[0])
}

#[kithara::test(native)]
fn limiter_control_a_ceiling_step_reaches_its_target_in_5_ms_without_a_click() {
    const DOWN: usize = 24_037;
    const UP: usize = 48_011;
    const FRAMES: usize = 96_000;
    for (lookahead_ms, latency) in lookaheads() {
        let mut limiter = limiter(lookahead_ms);
        let (mut left, mut right) = (vec![DRIVE; FRAMES], vec![-DRIVE; FRAMES]);
        run(
            &mut limiter,
            &mut left,
            &mut right,
            &[
                (DOWN, Control::Ceiling(low())),
                (UP, Control::Ceiling(HIGH)),
            ],
        );
        let gain: Vec<f32> = left.iter().map(|sample| sample / DRIVE).collect();
        assert!(
            right
                .iter()
                .zip(&left)
                .all(|(right, left)| *right == -*left),
            "both planes take one linked gain"
        );
        assert_eq!(
            f32::from(limiter.config().ceiling()),
            HIGH,
            "the last control holds"
        );

        let high = gain[DOWN - 1];
        assert!(
            db(high * DRIVE / HIGH).abs() < 0.01,
            "before the step the drive is cut to the high ceiling: {high}"
        );
        assert!(
            gain[DOWN] < high,
            "the step starts on its own frame, lookahead {latency}"
        );
        assert!(
            non_increasing(&gain[DOWN - 1..DOWN + TRANSITION_FRAMES]),
            "the gain falls without turning back"
        );
        let settled = gain[DOWN + TRANSITION_FRAMES];
        assert!(
            gain[DOWN + TRANSITION_FRAMES..UP]
                .iter()
                .all(|gain| *gain == settled),
            "the low ceiling holds from 5 ms after the step, lookahead {latency}"
        );
        assert!(
            settled * DRIVE <= low() && db(settled * DRIVE / low()) > -0.01,
            "the drive is cut to the low ceiling and no further: {}",
            settled * DRIVE
        );

        let ceiling_moved = high - settled;
        let steepest = steepest(&gain[DOWN - 1..]);
        assert!(
            steepest < ceiling_moved / 20.0,
            "no neighbouring gains step by more than a twentieth of the move: {steepest}"
        );
        assert!(
            gain[UP] > settled,
            "the raise starts on its own frame, lookahead {latency}"
        );
        assert!(
            non_decreasing(&gain[UP - 1..]) && gain[UP..].iter().all(|gain| *gain <= high),
            "the gain recovers along the release and never past the high ceiling"
        );
        let recovered = gain[FRAMES - 1];
        assert!(
            db(recovered / high).abs() < 0.001,
            "a second of release recovers the high ceiling: {recovered}, not {high}"
        );
    }
}

/// With a lookahead the bound is on the true peak. Without one the detector
/// cannot see past the end of a caller block, so even a constant ceiling holds
/// only the samples there.
#[kithara::test(native)]
fn limiter_control_a_moving_ceiling_bounds_the_true_peak_of_a_loud_mix() {
    const DOWN: usize = 4_837;
    const UP: usize = 9_611;
    const FRAMES: usize = 19_200;
    let margin = 10.0_f32.powf(TOLERANCE_DB / 20.0);
    for (lookahead_ms, latency) in lookaheads() {
        let mut limiter = limiter(lookahead_ms);
        let mut left = loud_mix(FRAMES, 1.0, 0.0);
        let mut right = loud_mix(FRAMES, 1.0, 1.0);
        run(
            &mut limiter,
            &mut left,
            &mut right,
            &[
                (DOWN, Control::Ceiling(low())),
                (UP, Control::Ceiling(HIGH)),
            ],
        );
        let measure = |plane: &[f32], range: Range<usize>| {
            if latency == 0 {
                sample_peak(plane, range)
            } else {
                true_peak(plane, range)
            }
        };
        for (name, plane) in [("left", &left), ("right", &right)] {
            let regions = [
                ("high", latency..DOWN, HIGH),
                ("falling", DOWN..DOWN + TRANSITION_FRAMES, HIGH),
                ("low", DOWN + TRANSITION_FRAMES..UP, low()),
                ("rising", UP..FRAMES - 64, HIGH),
            ];
            for (region, range, ceiling) in regions {
                let peak = measure(plane, range);
                assert!(
                    peak <= ceiling * margin,
                    "{name} {region}: peak {peak} exceeds {ceiling} by more than \
                     {TOLERANCE_DB} dB, lookahead {latency}"
                );
            }
            let low_peak = true_peak(plane, DOWN + TRANSITION_FRAMES..UP);
            let recovered_peak = true_peak(plane, FRAMES - 2_400..FRAMES - 64);
            assert!(
                db(low_peak / low()) > -0.5 && db(recovered_peak / HIGH) > -0.5,
                "{name}: the mix fills each ceiling: low {low_peak}, recovered \
                 {recovered_peak}, lookahead {latency}"
            );
        }
    }
}

#[kithara::test(native)]
fn limiter_control_an_impulse_under_every_ceiling_passes_at_unity_on_time() {
    const FRAMES: usize = 4_096;
    const IMPULSE: usize = 3_000;
    for (lookahead_ms, latency) in lookaheads() {
        let mut limiter = limiter(lookahead_ms);
        let (mut left, mut right) = (vec![0.0_f32; FRAMES], vec![0.0_f32; FRAMES]);
        left[IMPULSE] = 0.5;
        right[IMPULSE] = -0.25;
        run(
            &mut limiter,
            &mut left,
            &mut right,
            &[
                (100, Control::Ceiling(0.6)),
                (700, Control::Enabled(false)),
                (1_300, Control::Enabled(true)),
                (1_900, Control::Ceiling(HIGH)),
                (IMPULSE + 100, Control::Ceiling(0.6)),
            ],
        );
        let (mut expected_left, mut expected_right) =
            (vec![0.0_f32; FRAMES], vec![0.0_f32; FRAMES]);
        expected_left[IMPULSE + latency] = 0.5;
        expected_right[IMPULSE + latency] = -0.25;
        let bits = |values: &[f32]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            bits(&left),
            bits(&expected_left),
            "the impulse leaves untouched the lookahead later, lookahead {latency}"
        );
        assert_eq!(
            bits(&right),
            bits(&expected_right),
            "the impulse leaves untouched the lookahead later, lookahead {latency}"
        );
    }
}

#[kithara::test(native)]
fn limiter_control_a_mix_under_a_lowered_ceiling_passes_at_unity() {
    const FRAMES: usize = 9_600;
    for (lookahead_ms, latency) in lookaheads() {
        let mut limiter = limiter(lookahead_ms);
        let input = loud_mix(FRAMES, 0.2, 0.0);
        let mut left = input.clone();
        let mut right = loud_mix(FRAMES, 0.2, 1.0);
        let input_right = right.clone();
        assert!(
            true_peak(&input, 0..FRAMES) < 0.5 && true_peak(&input_right, 0..FRAMES) < 0.5,
            "the mix stays under the lowered ceiling"
        );
        run(
            &mut limiter,
            &mut left,
            &mut right,
            &[
                (2_011, Control::Ceiling(0.5)),
                (4_003, Control::Ceiling(HIGH)),
                (6_007, Control::Ceiling(0.5)),
            ],
        );
        for (name, output, input) in [("left", &left, &input), ("right", &right, &input_right)] {
            let changed = (latency..FRAMES)
                .find(|frame| output[*frame].to_bits() != input[frame - latency].to_bits());
            assert_eq!(
                changed, None,
                "{name}: a mix under every ceiling leaves at unity, lookahead {latency}"
            );
        }
    }
}

#[kithara::test(native)]
fn limiter_control_switching_off_and_on_ramps_the_gain_over_5_ms() {
    const OFF: usize = 24_037;
    const ON: usize = 48_011;
    const FRAMES: usize = 72_000;
    for (lookahead_ms, latency) in lookaheads() {
        let mut limiter = limiter(lookahead_ms);
        let input = loud_mix(FRAMES, 0.7, 0.0);
        let mut left = input.clone();
        let mut right = vec![DRIVE; FRAMES];
        run(
            &mut limiter,
            &mut left,
            &mut right,
            &[(OFF, Control::Enabled(false)), (ON, Control::Enabled(true))],
        );
        let gain: Vec<f32> = right.iter().map(|sample| sample / DRIVE).collect();

        let limiting = gain[OFF - 1];
        assert!(
            db(limiting * DRIVE / HIGH).abs() < 0.01,
            "on, the drive is cut to the ceiling: {limiting}"
        );
        assert!(
            gain[OFF] > limiting,
            "the switch starts on its own frame, lookahead {latency}"
        );
        assert!(
            non_decreasing(&gain[OFF - 1..OFF + TRANSITION_FRAMES]),
            "the gain rises to unity without turning back"
        );
        assert!(
            gain[OFF + TRANSITION_FRAMES..ON]
                .iter()
                .all(|gain| *gain == 1.0),
            "off from 5 ms after the switch, lookahead {latency}"
        );
        assert!(
            (OFF + TRANSITION_FRAMES..ON)
                .all(|frame| left[frame].to_bits() == input[frame - latency].to_bits()),
            "off passes the delayed mix at unity, lookahead {latency}"
        );

        assert!(
            gain[ON] < 1.0,
            "the switch back starts on its own frame, lookahead {latency}"
        );
        assert!(
            non_increasing(&gain[ON - 1..ON + TRANSITION_FRAMES]),
            "the gain falls to the limiting gain without turning back"
        );
        let restored = gain[ON + TRANSITION_FRAMES];
        assert!(
            gain[ON + TRANSITION_FRAMES..]
                .iter()
                .all(|gain| *gain == restored),
            "on again from 5 ms after the switch, lookahead {latency}"
        );
        assert!(
            db(restored * DRIVE / HIGH).abs() < 0.01,
            "the limiter kept following the drive while off: {restored}"
        );
        let steepest = steepest(&gain[OFF - 1..]);
        assert!(
            steepest < (1.0 - limiting) / 20.0,
            "no neighbouring gains step by more than a twentieth of the switch: {steepest}"
        );
    }
}

#[kithara::test(native)]
fn limiter_control_the_report_takes_the_lowest_gain_applied_since_the_last() {
    const BLOCK: usize = 512;
    let mut limiter = limiter(0.0);

    process(&mut limiter, 0.25, BLOCK);
    assert_eq!(
        limiter.take_minimum_gain(),
        Some(1.0),
        "a quiet block applies unity"
    );

    let deep = process(&mut limiter, DRIVE, BLOCK);
    let shallow = process(&mut limiter, 1.0, BLOCK);
    assert!(
        deep < shallow,
        "the first block cuts deeper: {deep} {shallow}"
    );
    assert_eq!(
        limiter.take_minimum_gain(),
        Some(deep),
        "the report holds the deepest cut across blocks"
    );
    assert_eq!(
        limiter.take_minimum_gain(),
        Some(1.0),
        "a report without audio since the last applies nothing"
    );

    limiter.set_enabled(false);
    let ramp = process(&mut limiter, DRIVE, TRANSITION_FRAMES / 2);
    assert_eq!(
        limiter.take_minimum_gain(),
        Some(ramp),
        "a switch on its way off still counts the gain it applies"
    );
    process(&mut limiter, DRIVE, BLOCK);
    assert_eq!(limiter.take_minimum_gain(), None, "off reports no gain");
    process(&mut limiter, DRIVE, BLOCK);
    assert_eq!(
        limiter.take_minimum_gain(),
        None,
        "off stays without a gain"
    );

    limiter.set_enabled(true);
    let back = process(&mut limiter, DRIVE, BLOCK);
    assert_eq!(
        limiter.take_minimum_gain(),
        Some(back),
        "on again, the report counts the gain it applies"
    );
}
