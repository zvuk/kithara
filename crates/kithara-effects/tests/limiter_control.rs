#![forbid(unsafe_code)]

use std::{
    f32::consts::{FRAC_PI_4, TAU},
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_config::ConfigOwner;
use kithara_effects::{
    Ceiling, CeilingGlide, LimiterConfig, LimiterControls, LookaheadMs, LowestGain, PeakLimiter,
    ReleaseMs,
};
use kithara_fixture_media::reconstruction::reconstructed_peaks;
use kithara_test_fixtures::unit_fixtures::{
    limiter_intersample, limiter_left, limiter_right, limiter_sine,
};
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
/// Caller blocks of uneven lengths, down to a single frame.
const BLOCKS: [usize; 8] = [7, 64, 1, 128, 100, 333, 256, 512];
/// Caller blocks of the lengths an audio callback hands over. Without a
/// lookahead the detector cannot see past a seam, and the shorter the blocks
/// the further their seams leak; seams this far apart hold the tolerance.
const CALLBACK_BLOCKS: [usize; 6] = [64, 128, 100, 333, 256, 512];
/// Frames the reconstruction of the last samples cannot see past.
const TAIL: usize = 32;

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

/// Runs both planes through `limiter` in [`BLOCKS`]; each control is set from
/// its frame of the block it falls in.
fn run(
    limiter: &mut PeakLimiter,
    left: &mut [f32],
    right: &mut [f32],
    controls: &[(usize, Control)],
) {
    run_in(&BLOCKS, limiter, left, right, controls);
}

/// [`run`] in caller blocks of the `blocks` lengths in turn.
fn run_in(
    blocks: &[usize],
    limiter: &mut PeakLimiter,
    left: &mut [f32],
    right: &mut [f32],
    controls: &[(usize, Control)],
) {
    let frames = left.len();
    let (mut level, mut enabled) = (ceiling(HIGH), true);
    let mut pending = controls.iter().peekable();
    let mut start = 0;
    for block in blocks.iter().cycle() {
        if start == frames {
            break;
        }
        let end = (start + block).min(frames);
        let mut set = Vec::new();
        while let Some(&(frame, control)) = pending.next_if(|(frame, _)| *frame < end) {
            match control {
                Control::Ceiling(value) => level = ceiling(value),
                Control::Enabled(on) => enabled = on,
            }
            set.push(LimiterControls {
                from: frame - start,
                ceiling: level,
                enabled,
            });
        }
        limiter.process_planar(&mut [&mut left[start..end], &mut right[start..end]], set);
        start = end;
    }
}

/// The ceiling over each of `frames` output frames of a run with `controls`.
fn ceilings(frames: usize, controls: &[(usize, Control)]) -> Vec<f32> {
    let rate = NonZeroU32::new(RATE).expect("rate is non-zero");
    let mut glide = CeilingGlide::new(ceiling(HIGH), rate);
    let mut pending = controls.iter().peekable();
    (0..frames)
        .map(|frame| {
            while let Some(&(_, control)) = pending.next_if(|(at, _)| *at <= frame) {
                if let Control::Ceiling(value) = control {
                    glide.set(ceiling(value));
                }
            }
            glide.step()
        })
        .collect()
}

/// The first output frame of `plane` in `frames` whose true peak, the interval
/// up to the next frame included, exceeds the ceiling of either frame by more
/// than [`TOLERANCE_DB`]: the frame, its peak and its ceiling.
fn over_ceiling(
    plane: &[f32],
    ceilings: &[f32],
    frames: Range<usize>,
) -> Option<(usize, f32, f32)> {
    let margin = 10.0_f32.powf(TOLERANCE_DB / 20.0);
    let start = frames.start;
    reconstructed_peaks(plane, frames)
        .zip(start..)
        .map(|(peak, frame)| (frame, peak, ceilings[frame].max(ceilings[frame + 1])))
        .find(|(_, peak, ceiling)| *peak > ceiling * margin)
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

/// The largest reconstructed magnitude over the intervals after the samples
/// of `range`.
fn true_peak(samples: &[f32], range: Range<usize>) -> f32 {
    reconstructed_peaks(samples, range).fold(0.0, f32::max)
}

/// Runs a constant `drive` on both planes for `frames` frames; returns the
/// lowest gain the output shows.
fn process(limiter: &mut PeakLimiter, drive: f32, frames: usize) -> f32 {
    let (mut left, mut right) = (vec![drive; frames], vec![drive; frames]);
    limiter.process_planar(&mut [&mut left, &mut right], []);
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

/// A step between the lowest ceilings glides as long and as smoothly as one
/// near full scale: a constant the limiter always cuts follows it and keeps
/// its true peak under the ceiling of each frame.
#[kithara::test(native)]
fn limiter_control_a_step_near_the_lowest_ceiling_glides_over_5_ms() {
    const DOWN: usize = 4_837;
    const UP: usize = 9_611;
    const FRAMES: usize = 19_200;
    const ABOVE: f32 = 0.00175;
    let lowest = f32::from(Ceiling::MIN);
    let controls = [
        (0, Control::Ceiling(ABOVE)),
        (DOWN, Control::Ceiling(lowest)),
        (UP, Control::Ceiling(ABOVE)),
    ];
    let ceilings = ceilings(FRAMES, &controls);
    for (lookahead_ms, latency) in lookaheads() {
        let mut limiter = limiter(lookahead_ms);
        let (mut left, mut right) = (vec![DRIVE; FRAMES], vec![-DRIVE; FRAMES]);
        run(&mut limiter, &mut left, &mut right, &controls);
        let gain: Vec<f32> = left.iter().map(|sample| sample / DRIVE).collect();

        let above = gain[DOWN - 1];
        assert!(
            db(above * DRIVE / ABOVE).abs() < 0.01,
            "before the step the drive is cut to its ceiling: {above}"
        );
        assert!(
            gain[DOWN] < above,
            "the step starts on its own frame, lookahead {latency}"
        );
        let settled = gain[DOWN + TRANSITION_FRAMES];
        assert!(
            gain[DOWN + TRANSITION_FRAMES..UP]
                .iter()
                .all(|gain| *gain == settled),
            "the lowest ceiling holds from 5 ms after the step, lookahead {latency}"
        );
        assert!(
            settled * DRIVE <= lowest && db(settled * DRIVE / lowest) > -0.01,
            "the drive is cut to the lowest ceiling and no further: {}",
            settled * DRIVE
        );
        let steepest = steepest(&gain[DOWN - 1..UP]);
        assert!(
            steepest < (above - settled) / 20.0,
            "no neighbouring gains step by more than a twentieth of the move, lookahead \
             {latency}: {steepest}"
        );
        for (name, plane) in [("left", &left), ("right", &right)] {
            assert_eq!(
                over_ceiling(plane, &ceilings, DOWN - 1..FRAMES - TAIL),
                None,
                "{name}: a frame over its ceiling, lookahead {latency}"
            );
        }
    }
}

/// Each output frame holds its true peak under the ceiling of its own frame:
/// with a lookahead in caller blocks of any length, without one in callback
/// blocks. In blocks of a single frame the detector without a lookahead sees no
/// sample past the one it judges, so there only the samples hold the ceiling.
#[kithara::test(native)]
fn limiter_control_a_moving_ceiling_bounds_the_true_peak_of_a_loud_mix() {
    const DOWN: usize = 4_837;
    const UP: usize = 9_611;
    const FRAMES: usize = 19_200;
    let controls = [
        (DOWN, Control::Ceiling(low())),
        (UP, Control::Ceiling(HIGH)),
    ];
    let ceilings = ceilings(FRAMES, &controls);
    for (lookahead_ms, latency) in lookaheads() {
        let blocks: &[usize] = if latency == 0 {
            &CALLBACK_BLOCKS
        } else {
            &BLOCKS
        };
        let mut limiter = limiter(lookahead_ms);
        let mut left = loud_mix(FRAMES, 1.0, 0.0);
        let mut right = loud_mix(FRAMES, 1.0, 1.0);
        run_in(blocks, &mut limiter, &mut left, &mut right, &controls);
        for (name, plane) in [("left", &left), ("right", &right)] {
            assert_eq!(
                over_ceiling(plane, &ceilings, 0..FRAMES - TAIL),
                None,
                "{name}: a frame over its ceiling, lookahead {latency}"
            );
            let low_peak = true_peak(plane, DOWN + TRANSITION_FRAMES..UP);
            let recovered_peak = true_peak(plane, FRAMES - 2_400..FRAMES - TAIL);
            assert!(
                db(low_peak / low()) > -0.5 && db(recovered_peak / HIGH) > -0.5,
                "{name}: the mix fills each ceiling: low {low_peak}, recovered \
                 {recovered_peak}, lookahead {latency}"
            );
        }
    }

    let margin = 10.0_f32.powf(TOLERANCE_DB / 20.0);
    let mut limiter = limiter(0.0);
    let mut left = loud_mix(FRAMES, 1.0, 0.0);
    let mut right = loud_mix(FRAMES, 1.0, 1.0);
    run_in(&[1], &mut limiter, &mut left, &mut right, &controls);
    for (name, plane) in [("left", &left), ("right", &right)] {
        let over = plane
            .iter()
            .zip(&ceilings)
            .position(|(sample, ceiling)| sample.abs() > ceiling * margin);
        assert_eq!(
            over, None,
            "{name}: single-frame blocks hold every sample under its ceiling"
        );
    }
}

/// The lookahead-limiting stress corpus under a ceiling that falls and rises:
/// peaks between alternating samples, an overloaded sine, loud uneven tones,
/// and a transient in one channel.
#[kithara::test(native)]
fn limiter_control_a_moving_ceiling_bounds_the_true_peak_of_the_stress_corpus(
    limiter_intersample: Vec<f32>,
    limiter_sine: Vec<f32>,
    limiter_left: Vec<f32>,
    limiter_right: Vec<f32>,
) {
    const DOWN: usize = 1_201;
    const UP: usize = 2_417;
    const FRAMES: usize = 4_800;
    let tile =
        |samples: &[f32]| -> Vec<f32> { samples.iter().copied().cycle().take(FRAMES).collect() };
    let mut transient = tile(&limiter_intersample);
    for frame in (500..FRAMES).step_by(997) {
        transient[frame] = 4.0;
    }
    let corpus = [
        (
            "inter-sample peaks",
            tile(&limiter_intersample),
            tile(&limiter_intersample),
        ),
        ("overloaded sine", tile(&limiter_sine), tile(&limiter_sine)),
        ("uneven tones", tile(&limiter_left), tile(&limiter_right)),
        (
            "transient in one channel",
            transient,
            tile(&limiter_intersample),
        ),
    ];
    let controls = [
        (DOWN, Control::Ceiling(low())),
        (UP, Control::Ceiling(HIGH)),
    ];
    let ceilings = ceilings(FRAMES, &controls);
    for (lookahead_ms, latency) in lookaheads() {
        let blocks: &[usize] = if latency == 0 {
            &CALLBACK_BLOCKS
        } else {
            &BLOCKS
        };
        for (signal, left, right) in &corpus {
            let mut limiter = limiter(lookahead_ms);
            let (mut left, mut right) = (left.clone(), right.clone());
            run_in(blocks, &mut limiter, &mut left, &mut right, &controls);
            for (name, plane) in [("left", &left), ("right", &right)] {
                assert_eq!(
                    over_ceiling(plane, &ceilings, 0..FRAMES - TAIL),
                    None,
                    "{signal}, {name}: a frame over its ceiling, lookahead {latency}"
                );
            }
        }
    }
}

/// A control holds from its frame clamped into its block: one before the
/// control ahead of it from that one's frame, one at or past the end of the
/// block from the first frame of the next.
#[kithara::test(native)]
fn limiter_control_controls_out_of_order_or_past_the_block_clamp_into_it() {
    const BLOCK: usize = 128;
    let lowered = |from| LimiterControls {
        from,
        ceiling: ceiling(low()),
        enabled: true,
    };
    let high = |from| LimiterControls {
        from,
        ceiling: ceiling(HIGH),
        enabled: true,
    };
    for (lookahead_ms, latency) in lookaheads() {
        let render = |blocks: &[(usize, &[LimiterControls])]| -> Vec<u32> {
            let mut limiter = limiter(lookahead_ms);
            let frames = blocks.iter().map(|(frames, _)| frames).sum();
            let mut left = loud_mix(frames, 1.0, 0.0);
            let mut right = loud_mix(frames, 1.0, 1.0);
            let mut start = 0;
            for (frames, controls) in blocks {
                let end = start + frames;
                limiter.process_planar(
                    &mut [&mut left[start..end], &mut right[start..end]],
                    controls.iter().copied(),
                );
                start = end;
            }
            left.iter()
                .chain(&right)
                .map(|sample| sample.to_bits())
                .collect()
        };
        let unchanged = render(&[(BLOCK, &[]), (BLOCK, &[])]);
        let next = render(&[(BLOCK, &[]), (BLOCK, &[lowered(0)])]);
        assert_ne!(next, unchanged, "the lowered ceiling cuts the mix");
        assert_eq!(
            render(&[(BLOCK, &[lowered(300)]), (BLOCK, &[])]),
            next,
            "a control past its block holds from the next block, lookahead {latency}"
        );
        assert_eq!(
            render(&[(BLOCK, &[]), (0, &[lowered(0)]), (BLOCK, &[])]),
            next,
            "an empty block hands its controls to the next, lookahead {latency}"
        );
        let in_order = render(&[(BLOCK, &[high(100), lowered(100)]), (BLOCK, &[])]);
        assert_ne!(in_order, unchanged, "the lowered ceiling cuts the mix");
        assert_eq!(
            render(&[(BLOCK, &[high(100), lowered(50)]), (BLOCK, &[])]),
            in_order,
            "a control before the one ahead holds from that one's frame, lookahead {latency}"
        );
    }
}

#[kithara::test(native)]
fn limiter_control_controls_that_change_nothing_leave_every_sample_alone() {
    const FRAMES: usize = 512;
    const IMPULSE: usize = 63;
    for (lookahead_ms, latency) in lookaheads() {
        let mut input = vec![0.0_f32; FRAMES + latency];
        input[IMPULSE] = 0.9;
        let (mut left, mut right) = (input.clone(), input.clone());
        limiter(lookahead_ms).process_planar(&mut [&mut left, &mut right], []);
        let (mut split_left, mut split_right) = (input.clone(), input);
        let again = [IMPULSE - 1, IMPULSE, IMPULSE + 1].map(|from| LimiterControls {
            from,
            ceiling: ceiling(HIGH),
            enabled: true,
        });
        limiter(lookahead_ms).process_planar(&mut [&mut split_left, &mut split_right], again);
        assert_eq!(
            left[IMPULSE + latency].to_bits(),
            0.9_f32.to_bits(),
            "the impulse passes at unity, lookahead {latency}"
        );
        let bits = |values: &[f32]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            bits(&split_left),
            bits(&left),
            "controls in force change no sample, lookahead {latency}"
        );
        assert_eq!(bits(&split_right), bits(&right));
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
        limiter.take_lowest_gain(),
        LowestGain::Continued(1.0),
        "a quiet block applies unity"
    );

    let deep = process(&mut limiter, DRIVE, BLOCK);
    let shallow = process(&mut limiter, 1.0, BLOCK);
    assert!(
        deep < shallow,
        "the first block cuts deeper: {deep} {shallow}"
    );
    assert_eq!(
        limiter.take_lowest_gain(),
        LowestGain::Continued(deep),
        "the report holds the deepest cut across blocks"
    );
    assert_eq!(
        limiter.take_lowest_gain(),
        LowestGain::Continued(1.0),
        "a report without audio since the last applies nothing"
    );

    limiter.set_enabled(false);
    let ramp = process(&mut limiter, DRIVE, TRANSITION_FRAMES / 2);
    assert_eq!(
        limiter.take_lowest_gain(),
        LowestGain::Continued(ramp),
        "a switch on its way off still counts the gain it applies"
    );
    process(&mut limiter, DRIVE, BLOCK);
    assert_eq!(
        limiter.take_lowest_gain(),
        LowestGain::Restarted(1.0),
        "resting off ends the interval and reduces nothing"
    );
    process(&mut limiter, DRIVE, BLOCK);
    assert_eq!(
        limiter.take_lowest_gain(),
        LowestGain::Restarted(1.0),
        "off stays without a reduction"
    );

    limiter.set_enabled(true);
    let back = process(&mut limiter, DRIVE, BLOCK);
    assert_eq!(
        limiter.take_lowest_gain(),
        LowestGain::Continued(back),
        "on again, the report counts the gain it applies"
    );
}

#[kithara::test(native)]
fn limiter_control_resting_off_inside_a_block_ends_the_interval_there() {
    const BLOCK: usize = 512;
    const ON: usize = 300;
    let mut limiter = limiter(0.0);
    let deep = process(&mut limiter, DRIVE, BLOCK);
    let (mut left, mut right) = (vec![DRIVE; BLOCK], vec![DRIVE; BLOCK]);
    let switch = |from, enabled| LimiterControls {
        from,
        ceiling: ceiling(HIGH),
        enabled,
    };
    limiter.process_planar(
        &mut [&mut left, &mut right],
        [switch(0, false), switch(ON, true)],
    );
    let since = left[ON..]
        .iter()
        .map(|sample| sample / DRIVE)
        .fold(1.0_f32, f32::min);
    assert!(
        deep < since && since < 1.0,
        "the switch back reduces less than the unread block: {deep} {since}"
    );
    assert_eq!(
        limiter.take_lowest_gain(),
        LowestGain::Restarted(since),
        "the interval starts where the switch rested off"
    );
}

/// Bringing the switch to rest off, as a retune or a reset does on its way
/// off, ends the reported interval as resting off inside a block does.
#[kithara::test(native)]
fn limiter_control_a_switch_brought_to_rest_off_ends_the_interval() {
    const BLOCK: usize = 512;
    let report_after = |rest: &dyn Fn(&mut PeakLimiter)| {
        let mut limiter = limiter(0.0);
        let deep = process(&mut limiter, DRIVE, BLOCK);
        assert!(deep < 1.0, "the drive is cut: {deep}");
        limiter.set_enabled(false);
        process(&mut limiter, DRIVE, TRANSITION_FRAMES / 2);
        rest(&mut limiter);
        let (mut left, mut right) = (vec![0.25; BLOCK], vec![0.25; BLOCK]);
        limiter.process_planar(
            &mut [&mut left, &mut right],
            [LimiterControls {
                from: 0,
                ceiling: ceiling(HIGH),
                enabled: true,
            }],
        );
        limiter.take_lowest_gain()
    };
    assert_eq!(
        report_after(&|limiter| {
            let rate = NonZeroU32::new(RATE).expect("rate is non-zero");
            limiter
                .retune(rate)
                .expect("the rate the limiter was built for fits");
        }),
        LowestGain::Restarted(1.0),
        "a retune that rests the switch off ends the unread interval"
    );
    assert_eq!(
        report_after(&PeakLimiter::reset),
        LowestGain::Restarted(1.0),
        "a reset that rests the switch off ends the unread interval"
    );
}
