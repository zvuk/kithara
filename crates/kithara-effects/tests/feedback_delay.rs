#![forbid(unsafe_code)]

//! Public feedback-delay contract against an independent scalar loop.

use std::{
    f64::consts::{FRAC_1_SQRT_2, PI},
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit,
    delay::{DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass},
};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive;

const RATE: u32 = 44_100;
/// Frames a time change crosses over in: the declared 20 ms at [`RATE`].
const RAMP: u32 = 882;
/// The -120 dBFS floor at or under which a sample counts as silent.
const FLOOR: f32 = 1e-6;
/// How far the effect can sit from the `f64` model of its loop.
const MODEL: f64 = 1e-6;
const REGULAR: [usize; 1] = [64];
const IRREGULAR: [usize; 6] = [37, 64, 13, 50, 1, 63];

#[derive(Clone, Copy)]
struct Settings {
    capacity: usize,
    time: u32,
    feedback: f32,
    high_pass: f32,
}

fn settings(time: u32, capacity: usize, feedback: f32, high_pass: f32) -> Settings {
    Settings {
        capacity,
        time,
        feedback,
        high_pass,
    }
}

fn config(settings: Settings) -> FeedbackDelayConfig {
    FeedbackDelayConfig::builder()
        .capacity(NonZeroUsize::new(settings.capacity).expect("a nonzero capacity"))
        .time(DelayTime::checked(f64::from(settings.time)).expect("a representable delay"))
        .feedback(Feedback::checked(settings.feedback).expect("a feedback below unity"))
        .high_pass(FeedbackHighPass::checked(settings.high_pass).expect("a cutoff in range"))
        .build()
        .expect("initial delay fits its capacity")
}

fn delay(settings: Settings) -> FeedbackDelay {
    delay_at(settings, RATE)
}

fn delay_at(settings: Settings, rate: u32) -> FeedbackDelay {
    FeedbackDelay::new(rate_of(rate), config(settings), &pools())
        .expect("the delay fits the test pools")
}

fn rate_of(rate: u32) -> NonZeroU32 {
    NonZeroU32::new(rate).expect("a nonzero rate")
}

fn time(frames: f64) -> FxParamChange {
    FxParamChange {
        index: 0,
        value: f64::from(DelayTime::checked(frames).expect("a representable delay")),
    }
}

fn high_pass_change(cutoff: f32) -> FxParamChange {
    FxParamChange {
        index: 2,
        value: f64::from(f32::from(
            FeedbackHighPass::checked(cutoff).expect("a cutoff in range"),
        )),
    }
}

fn frames(count: u32) -> usize {
    usize::try_from(count).expect("a frame count fits usize")
}

fn index(frame: usize) -> f64 {
    f64::from(u32::try_from(frame).expect("a test frame fits u32"))
}

fn sample(value: f64) -> f32 {
    value.to_f32().expect("a test sample fits f32")
}

fn run(
    effect: &mut FeedbackDelay,
    input: &[Vec<f32>; 2],
    blocks: &[usize],
    changes: &[(usize, FxParamChange)],
) -> [Vec<f32>; 2] {
    let length = input[0].len();
    let mut wet = [vec![0.0; length], vec![0.0; length]];
    let mut changes = changes.iter().peekable();
    let mut start = 0;
    for block in blocks.iter().cycle() {
        if start == length {
            break;
        }
        while let Some((_, change)) = changes.next_if(|(at, _)| *at == start) {
            assert!(
                effect.parameters()[change.index].contains(change.value),
                "the delay takes {change:?}"
            );
            effect.set(*change);
        }
        let due = changes.peek().map_or(length, |(at, _)| *at);
        let end = (start + block).min(due);
        let [left, right] = &mut wet;
        effect.process(
            [&input[0][start..end], &input[1][start..end]],
            [&mut left[start..end], &mut right[start..end]],
        );
        start = end;
    }
    wet
}

fn takes(
    effect: &mut FeedbackDelay,
    input: &[Vec<f32>; 2],
    mut before: impl FnMut(usize, &mut FeedbackDelay),
) -> ([Vec<u32>; 2], Vec<bool>) {
    let length = input[0].len();
    let mut wet = [vec![0.0; length], vec![0.0; length]];
    let mut spent = Vec::new();
    for start in (0..length).step_by(REGULAR[0]) {
        before(start, effect);
        let end = (start + REGULAR[0]).min(length);
        let [left, right] = &mut wet;
        effect.process(
            [&input[0][start..end], &input[1][start..end]],
            [&mut left[start..end], &mut right[start..end]],
        );
        spent.push(effect.tail_exhausted());
    }
    (wet.map(|plane| bits(&plane)), spent)
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|sample| sample.to_bits()).collect()
}

fn silent(length: usize) -> [Vec<f32>; 2] {
    [vec![0.0; length], vec![0.0; length]]
}

fn play_owner(
    effect: &mut FeedbackDelay,
    input: &[Vec<f32>; 2],
    block: usize,
    changes: &[(usize, FxParamChange)],
    cuts: &[usize],
    skip: bool,
) -> ([Vec<f32>; 2], usize, bool) {
    let length = input[0].len();
    let mut wet = silent(length);
    let mut changes = changes.iter().peekable();
    let mut start = 0_usize;
    let mut skipped = 0_usize;
    let mut spent_in_silence = false;
    while start < length {
        while let Some((_, change)) = changes.next_if(|(at, _)| *at == start) {
            assert!(
                effect.parameters()[change.index].contains(change.value),
                "the delay takes {change:?}"
            );
            effect.set(*change);
        }
        let next_change = changes.peek().map_or(length, |(at, _)| *at);
        let next_cut = cuts
            .iter()
            .copied()
            .filter(|at| *at > start)
            .min()
            .unwrap_or(length);
        let due = next_change.min(next_cut).min(length);
        let end = start.saturating_add(block).min(due);
        let quiet = input[0][start..end]
            .iter()
            .chain(&input[1][start..end])
            .all(|sample| *sample == 0.0);
        if skip && quiet && effect.tail_exhausted() {
            skipped = skipped.saturating_add(1);
        } else {
            let [left, right] = &mut wet;
            effect.process(
                [&input[0][start..end], &input[1][start..end]],
                [&mut left[start..end], &mut right[start..end]],
            );
        }
        if quiet && effect.tail_exhausted() {
            spent_in_silence = true;
        }
        start = end;
    }
    (wet, skipped, spent_in_silence)
}

fn assert_near(actual: &[f32], expected: &[f64], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: length");
    let worst = actual
        .iter()
        .zip(expected)
        .map(|(actual, expected)| (f64::from(*actual) - expected).abs())
        .enumerate()
        .max_by(|(_, left), (_, right)| left.total_cmp(right));
    assert!(
        worst.is_none_or(|(_, error)| error <= MODEL),
        "{what}: worst frame and error {worst:?}"
    );
}

fn high_pass(cutoff: impl Into<f64>, rate: u32) -> [f64; 3] {
    let g = (PI * cutoff.into() / f64::from(rate)).tan();
    let k = FRAC_1_SQRT_2.recip();
    [g, k, (1.0 + g * (g + k)).recip()]
}

fn tail_window(capacity: usize, cutoff: f32, rate: u32) -> usize {
    let [g, k, _] = high_pass(cutoff, rate);
    let radius = ((1.0 + g * g - k * g) / (1.0 + g * g + k * g)).sqrt();
    let decay = (f64::from(FLOOR).ln() / radius.ln()).ceil();
    capacity + decay.to_usize().expect("whole decay frames")
}

struct Section {
    coefficients: [f64; 3],
    state: [f64; 2],
    quiet: usize,
}

impl Section {
    fn new(cutoff: f32, rate: u32) -> Self {
        Self {
            coefficients: high_pass(cutoff, rate),
            state: [0.0; 2],
            quiet: 0,
        }
    }

    fn step(&mut self, input: f64) -> f64 {
        let [g, k, scale] = self.coefficients;
        let [s1, s2] = self.state;
        let band = (s1 + g * (input - s2)) * scale;
        let low = s2 + g * band;
        self.state = [2.0 * band - s1, 2.0 * low - s2];
        let output = input - k * band - low;
        self.quiet = if input.abs() <= 1e-9 && output.abs() <= 1e-9 {
            self.quiet + 1
        } else {
            0
        };
        if self.quiet >= 2 {
            self.state = [0.0; 2];
        }
        output
    }
}

struct Model {
    wet: Vec<f64>,
    history: Vec<f64>,
    filter: Section,
    feedback: f64,
    time: usize,
    ramp: Option<(usize, u32)>,
}

impl Model {
    fn new(settings: Settings) -> Self {
        Self {
            wet: Vec::new(),
            history: Vec::new(),
            filter: Section::new(settings.high_pass, RATE),
            feedback: f64::from(settings.feedback),
            time: frames(settings.time),
            ramp: None,
        }
    }

    fn play(settings: Settings, input: &[f32], changes: &[(usize, u32)]) -> Self {
        let mut model = Self::new(settings);
        for (frame, sample) in input.iter().enumerate() {
            for (_, time) in changes.iter().filter(|(at, _)| *at == frame) {
                model.ramp = Some((model.time, 0));
                model.time = frames(*time);
            }
            model.step(*sample);
        }
        model
    }

    fn read(&self, delay: usize) -> f64 {
        self.history
            .len()
            .checked_sub(delay)
            .map_or(0.0, |frame| self.history[frame])
    }

    fn step(&mut self, input: f32) {
        let new = self.read(self.time);
        let wet = self.ramp.map_or(new, |(from, done)| {
            let old = self.read(from);
            old + f64::from(done + 1) / f64::from(RAMP) * (new - old)
        });
        let filtered = self.filter.step(wet);
        self.history
            .push(f64::from(input) + self.feedback * filtered);
        self.wet.push(wet);
        self.ramp = self
            .ramp
            .and_then(|(from, done)| (done + 1 < RAMP).then_some((from, done + 1)));
    }
}

fn impulses(length: usize) -> [Vec<f32>; 2] {
    let mut input = [vec![0.0; length], vec![0.0; length]];
    input[0][0] = 1.0;
    input[1][3] = -0.5;
    input
}

fn sines(length: usize) -> [Vec<f32>; 2] {
    [3000.0, 2000.0].map(|frequency| {
        (0..length)
            .map(|frame| {
                sample(0.5 * (2.0 * PI * frequency * index(frame) / f64::from(RATE)).sin())
            })
            .collect()
    })
}

fn largest_step(samples: impl Iterator<Item = f64> + Clone) -> f64 {
    samples
        .clone()
        .zip(samples.skip(1))
        .map(|(previous, next)| (next - previous).abs())
        .fold(0.0, f64::max)
}

#[kithara::test]
fn feedback_delay_echoes_land_on_their_frames_in_any_partition() {
    const TIME: u32 = 1000;
    let settings = settings(TIME, 1024, 0.5, f32::from(FeedbackHighPass::MIN));
    let time = frames(TIME);
    let input = impulses(8 * time);
    let regular = run(&mut delay(settings), &input, &REGULAR, &[]);
    let irregular = run(&mut delay(settings), &input, &IRREGULAR, &[]);
    assert_eq!(
        regular.each_ref().map(|plane| bits(plane)),
        irregular.each_ref().map(|plane| bits(plane)),
        "the echoes render the same in any block partition"
    );
    let [left, right] = &regular;
    assert!(
        left[..time].iter().all(|sample| *sample == 0.0),
        "nothing sounds before the first echo"
    );
    assert_eq!(left[time], 1.0, "the first echo is the impulse itself");
    assert!(
        left[time + 1..2 * time].iter().all(|sample| *sample == 0.0),
        "the first echo lasts one frame"
    );
    assert_ne!(left[2 * time], 0.0, "the second echo lands one delay later");
    assert_eq!(right[time + 3], -0.5, "each channel echoes its own input");
}

#[kithara::test]
fn feedback_delay_echo_amplitudes_follow_the_feedback_law() {
    const TIME: u32 = 40;
    let settings = settings(TIME, 64, 0.5, f32::from(FeedbackHighPass::MAX));
    let input = impulses(12 * frames(TIME));
    for blocks in [&REGULAR[..], &IRREGULAR[..]] {
        let wet = run(&mut delay(settings), &input, blocks, &[]);
        for (channel, (wet, input)) in wet.iter().zip(&input).enumerate() {
            assert_near(
                wet,
                &Model::play(settings, input, &[]).wet,
                &format!("channel {channel} in blocks {blocks:?}"),
            );
        }
    }
}

#[kithara::test]
fn feedback_delay_feedback_change_takes_effect_on_its_frame() {
    const TIME: u32 = 40;
    /// A frame inside the third echo, the high-pass ringing.
    const CHANGE: usize = 3 * 40 + 7;
    const TO: f32 = 0.9;
    let settings = settings(TIME, 64, 0.5, f32::from(FeedbackHighPass::MAX));
    let input = impulses(12 * frames(TIME));
    let change = FxParamChange {
        index: 1,
        value: f64::from(f32::from(
            Feedback::checked(TO).expect("a feedback below unity"),
        )),
    };
    let wet = run(&mut delay(settings), &input, &REGULAR, &[(CHANGE, change)]);
    for (channel, (wet, input)) in wet.iter().zip(&input).enumerate() {
        let mut model = Model::new(settings);
        for (frame, sample) in input.iter().enumerate() {
            if frame == CHANGE {
                model.feedback = f64::from(TO);
            }
            model.step(*sample);
        }
        assert_near(
            wet,
            &model.wet,
            &format!("channel {channel}: the feedback moves to {TO} on the change's frame"),
        );
    }
}

#[kithara::test]
fn feedback_delay_time_change_crosses_over_within_its_ramp() {
    const FROM: u32 = 1000;
    const TO: u32 = 1007;
    const CHANGE: usize = 6000 + 37;
    let settings = settings(FROM, 1024, 0.5, f32::from(FeedbackHighPass::MAX));
    let length = CHANGE + 2 * frames(RAMP) + 1000;
    let input = sines(length);
    let steady = run(&mut delay(settings), &input, &REGULAR, &[]);
    let changed = run(
        &mut delay(settings),
        &input,
        &REGULAR,
        &[(CHANGE, time(f64::from(TO)))],
    );
    for (channel, ((changed, steady), input)) in changed.iter().zip(&steady).zip(&input).enumerate()
    {
        assert_eq!(
            bits(&changed[..CHANGE]),
            bits(&steady[..CHANGE]),
            "channel {channel}: nothing moves before the change's frame"
        );
        assert_ne!(
            changed[CHANGE], steady[CHANGE],
            "channel {channel}: the cross-read starts on the change's frame"
        );
        let model = Model::play(settings, input, &[(CHANGE, TO)]);
        assert_near(
            changed,
            &model.wet,
            &format!("channel {channel}: the cross-read completes within its ramp"),
        );
        let step = largest_step(model.history.iter().copied());
        let peak = model
            .history
            .iter()
            .map(|value| value.abs())
            .fold(0.0, f64::max);
        let bound = step + 2.0 * peak / f64::from(RAMP) + 2.0 * MODEL;
        let jump = largest_step(
            changed[CHANGE - 1..=CHANGE + frames(RAMP)]
                .iter()
                .map(|sample| f64::from(*sample)),
        );
        assert!(
            jump <= bound,
            "channel {channel}: the cross-read steps {jump}, above the declared {bound}"
        );
    }
    let irregular = run(
        &mut delay(settings),
        &input,
        &IRREGULAR,
        &[(CHANGE, time(f64::from(TO)))],
    );
    assert_eq!(
        changed.each_ref().map(|plane| bits(plane)),
        irregular.each_ref().map(|plane| bits(plane)),
        "the cross-read renders the same in any block partition"
    );
}

#[kithara::test]
fn feedback_delay_time_change_during_a_cross_waits_for_its_end() {
    const FROM: u32 = 1000;
    const TO: u32 = 1007;
    /// A time asked for during the cross and replaced before it ends.
    const REPLACED: u32 = 1500;
    const LAST: u32 = 990;
    const CHANGE: usize = 6000 + 37;
    let settings = settings(FROM, 2048, 0.5, f32::from(FeedbackHighPass::MAX));
    let during = CHANGE + frames(RAMP) / 2;
    let end = CHANGE + frames(RAMP);
    let input = sines(end + 2 * frames(RAMP) + 1000);
    let changes = [
        (CHANGE, time(f64::from(TO))),
        (during, time(f64::from(REPLACED))),
        (during, time(f64::from(LAST))),
    ];
    let wet = run(&mut delay(settings), &input, &REGULAR, &changes);
    for (channel, (wet, input)) in wet.iter().zip(&input).enumerate() {
        assert_near(
            wet,
            &Model::play(settings, input, &[(CHANGE, TO), (end, LAST)]).wet,
            &format!(
                "channel {channel}: the running cross completes, and the latest change asked \
                 for during it starts on the frame after it ends"
            ),
        );
    }
    assert_eq!(
        wet.each_ref().map(|plane| bits(plane)),
        run(&mut delay(settings), &input, &IRREGULAR, &changes)
            .each_ref()
            .map(|plane| bits(plane)),
        "the deferred change renders the same in any block partition"
    );
}

#[kithara::test]
fn feedback_delay_filters_each_repeat_once_more() {
    const TIME: u32 = 512;
    const PULSE: usize = 64;
    const FEEDBACK: f32 = 0.8;
    let settings = settings(
        TIME,
        frames(TIME),
        FEEDBACK,
        f32::from(FeedbackHighPass::MAX),
    );
    let time = frames(TIME);
    let mut pulse = vec![0.0; 6 * time];
    for (frame, sample) in pulse[..PULSE].iter_mut().enumerate() {
        *sample = self::sample(0.5 - 0.5 * (2.0 * PI * index(frame) / index(PULSE)).cos());
    }
    let input = [pulse.clone(), vec![0.0; pulse.len()]];
    let [wet, silent] = run(&mut delay(settings), &input, &REGULAR, &[]);
    assert!(
        silent.iter().all(|sample| *sample == 0.0),
        "a silent channel stays silent"
    );
    assert_eq!(
        bits(&wet[time..2 * time]),
        bits(&pulse[..time]),
        "the first echo is the input unfiltered: the filter is not on the wet path"
    );
    for repeat in 1..5 {
        let mut filter = Section::new(settings.high_pass, RATE);
        let expected: Vec<f64> = wet[repeat * time..(repeat + 1) * time]
            .iter()
            .map(|sample| f64::from(FEEDBACK) * filter.step(f64::from(*sample)))
            .collect();
        assert_near(
            &wet[(repeat + 1) * time..(repeat + 2) * time],
            &expected,
            &format!("echo {} is echo {repeat} filtered once more", repeat + 1),
        );
    }
}

#[kithara::test]
fn feedback_delay_reports_its_tail_spent_within_the_bound() {
    /// Frames between two readings of the report away from where it turns.
    const BLOCK: usize = 16;
    /// Frames after which a delay still not reporting its tail spent fails.
    const LIMIT: usize = 1 << 18;
    let low = f32::from(FeedbackHighPass::MIN);
    let high = f32::from(FeedbackHighPass::MAX);
    // Settings, rate, the channel the impulse enters, and a cutoff the delay
    // moves to on a frame.
    let cases = [
        (settings(256, 512, 0.5, low), RATE, 0, None),
        (settings(256, 512, 0.5, low), RATE, 1, None),
        (settings(16, 64, 0.95, low), RATE, 0, None),
        (settings(64, 128, 0.95, low), RATE, 1, None),
        (settings(256, 512, 0.95, 200.0), RATE, 0, None),
        (settings(64, 64, 0.5, high), RATE, 1, None),
        (settings(256, 512, 0.5, low), 96_000, 0, None),
        (settings(256, 512, 0.5, low), RATE, 0, Some((3072, high))),
    ];
    for (case, (settings, rate, channel, change)) in cases.into_iter().enumerate() {
        let mut effect = delay_at(settings, rate);
        assert!(
            effect.tail_exhausted(),
            "case {case}: a prepared delay holds silence"
        );
        let time = frames(settings.time);
        let mut window = tail_window(settings.capacity, settings.high_pass, rate);
        let mut wet = [Vec::new(), Vec::new()];
        // Whether each frame of the history rose above the floor: the history
        // the delay wrote is its wet signal one delay later.
        let mut loud = Vec::new();
        let mut last_seen = None;
        let mut reports = Vec::new();
        let mut first = None;
        while first.is_none_or(|first| wet[0].len() < first + window + time) {
            let written = wet[0].len();
            assert!(
                written < LIMIT,
                "case {case}: the delay never reports its tail spent"
            );
            if let Some((at, cutoff)) = change
                && at == written
            {
                effect.set(high_pass_change(cutoff));
                window = tail_window(settings.capacity, cutoff, rate);
            }
            // Around the frame the history seen so far turns the report on,
            // read it after every frame.
            let near =
                last_seen.is_some_and(|last: usize| (last + 1 + window).abs_diff(written) <= BLOCK);
            let block = if near { 1 } else { BLOCK };
            let mut input = [[0.0; BLOCK]; 2];
            if written == 0 {
                input[channel][0] = 1.0;
            }
            let mut output = [[0.0; BLOCK]; 2];
            let [left, right] = &mut output;
            effect.process(
                [&input[0][..block], &input[1][..block]],
                [&mut left[..block], &mut right[..block]],
            );
            for (plane, output) in wet.iter_mut().zip(&output) {
                plane.extend_from_slice(&output[..block]);
            }
            let written = wet[0].len();
            while loud.len() + time < written {
                let frame = loud.len() + time;
                let above = wet[0][frame].abs().max(wet[1][frame].abs()) > FLOOR;
                if above {
                    last_seen = Some(loud.len());
                }
                loud.push(above);
            }
            let spent = effect.tail_exhausted();
            if spent && first.is_none() {
                first = Some(written);
            }
            reports.push((written, spent, window));
        }
        let first = first.expect("the loop ends on a report");
        let turn = reports
            .iter()
            .position(|(written, ..)| *written == first)
            .expect("the first report of a spent tail");
        assert!(
            turn > 0 && reports[turn - 1].0 + 1 == first,
            "case {case}: the report turns between two readings one frame apart"
        );
        let mut last = None;
        let mut read = 0;
        for (written, spent, window) in reports {
            if written > loud.len() {
                break;
            }
            if let Some(frame) = loud[read..written].iter().rposition(|loud| *loud) {
                last = Some(read + frame);
            }
            read = written;
            assert_eq!(
                spent,
                last.is_none_or(|last| written - 1 - last >= window),
                "case {case}: after {written} frames, the last above the floor at {last:?}: \
                 the tail is spent exactly once the window of {window} frames holds none"
            );
            assert!(
                written < first || spent,
                "case {case}: after {written} frames, a spent tail stays spent"
            );
        }
        assert!(
            wet.iter()
                .all(|plane| plane[first..].iter().all(|sample| sample.abs() <= FLOOR)),
            "case {case}: the tail reported spent at {first} still sounds"
        );
        let mut input = [[0.0]; 2];
        input[channel][0] = 0.1;
        effect.process([&input[0], &input[1]], [&mut [0.0], &mut [0.0]]);
        assert!(
            !effect.tail_exhausted(),
            "case {case}: new input sounds again"
        );
    }
}

#[kithara::test]
fn feedback_delay_refuses_a_time_beyond_its_capacity() {
    let settings = settings(256, 512, 0.5, f32::from(FeedbackHighPass::MIN));
    assert_eq!(
        DelayTime::checked(0.0),
        None,
        "a zero delay is unrepresentable"
    );
    let effect = delay(settings);
    assert_eq!(effect.parameters().len(), 3);
    let domains = [
        (
            f64::from(DelayTime::MIN)..=512.0,
            FxParamUnit::Frames,
            FxParamMapping::Linear,
        ),
        (
            f64::from(f32::from(Feedback::MIN))..=f64::from(f32::from(Feedback::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
        (
            f64::from(f32::from(FeedbackHighPass::MIN))
                ..=f64::from(f32::from(FeedbackHighPass::MAX)),
            FxParamUnit::Hertz,
            FxParamMapping::Log,
        ),
    ];
    for (actual, (range, unit, mapping)) in effect.parameters().iter().zip(domains) {
        assert_eq!(actual.range(), &range);
        assert_eq!(actual.unit(), unit);
        assert_eq!(actual.mapping(), Some(mapping));
    }
    assert!(
        effect.parameters()[0].contains(512.0),
        "the full capacity is a delay"
    );
    assert!(
        effect.parameters()[0].contains(511.5),
        "a fraction inside the capacity is a delay"
    );
    assert!(
        !effect.parameters()[0].contains(512.5),
        "a fraction past the capacity is refused"
    );
    assert!(
        !effect.parameters()[0].contains(513.0),
        "a delay past the capacity is refused"
    );
    assert!(
        f32::from(Feedback::MAX) < 1.0,
        "the feedback stays below unity, so every tail ends"
    );
    assert!(effect.parameters()[1].contains(f64::from(f32::from(Feedback::MAX))));
    assert!(effect.parameters()[2].contains(f64::from(f32::from(FeedbackHighPass::MAX))));
}

#[kithara::test]
fn feedback_delay_tuned_to_a_rate_plays_as_one_prepared_at_it() {
    const LENGTH: usize = 32_768;
    const CHANGE: usize = 2048;
    let settings = settings(300, 1024, 0.5, 1000.0);
    let input = impulses(LENGTH);
    // The wet signal and the tail report of `effect`, its time crossing to 700
    // frames at `CHANGE`.
    let play = |effect: &mut FeedbackDelay| {
        takes(effect, &input, |start, effect| {
            if start == CHANGE {
                effect.set(time(700.0));
            }
        })
    };
    for rate in [RATE, 22_050, 48_000, 96_000] {
        let mut tuned = delay(settings);
        tuned.update_sample_rate(rate_of(rate));
        let (wet, spent) = play(&mut tuned);
        let (expected_wet, expected_spent) = play(&mut delay_at(settings, rate));
        assert_eq!(
            wet, expected_wet,
            "at {rate} Hz the high-pass and the cross play as prepared there"
        );
        assert_eq!(
            spent, expected_spent,
            "at {rate} Hz the tail is reported as prepared there"
        );
        assert!(
            spent.first() == Some(&false) && spent.last() == Some(&true),
            "the takes at {rate} Hz cover the tail and its report"
        );
    }
}

#[kithara::test]
fn feedback_delay_keeps_its_history_and_time_across_a_rate_change() {
    const TIME: u32 = 1000;
    const NEW: u32 = 48_000;
    const FEEDBACK: f32 = 0.5;
    /// Frames into the first echo when the rate changes, the high-pass ringing.
    const INTO: usize = 8;
    let settings = settings(TIME, frames(TIME), FEEDBACK, 1000.0);
    let time = frames(TIME);
    let split = time + INTO;
    let input = impulses(3 * time);
    let mut effect = delay(settings);
    let head = [&input[0][..split], &input[1][..split]].map(<[f32]>::to_vec);
    let tail = [&input[0][split..], &input[1][split..]].map(<[f32]>::to_vec);
    let mut wet = run(&mut effect, &head, &REGULAR, &[]);
    effect.update_sample_rate(rate_of(NEW));
    assert!(
        !effect.tail_exhausted(),
        "the echo sounding through the change keeps the tail alive"
    );
    for (wet, rest) in wet.iter_mut().zip(run(&mut effect, &tail, &REGULAR, &[])) {
        wet.extend(rest);
    }
    let [left, right] = &wet;
    assert!(
        left[..time].iter().all(|sample| *sample == 0.0),
        "nothing sounds before the first echo"
    );
    assert_eq!(left[time], 1.0, "the first echo is the impulse itself");
    assert_eq!(right[time + 3], -0.5, "each channel echoes its own input");
    for (channel, wet) in wet.iter().enumerate() {
        // The high-pass keeps its state and takes the coefficients of the new
        // rate from the frame the change lands on.
        let mut filter = Section::new(settings.high_pass, RATE);
        let expected: Vec<f64> = wet[time..2 * time]
            .iter()
            .enumerate()
            .map(|(frame, sample)| {
                if time + frame == split {
                    filter.coefficients = high_pass(settings.high_pass, NEW);
                }
                f64::from(FEEDBACK) * filter.step(f64::from(*sample))
            })
            .collect();
        assert_near(
            &wet[2 * time..],
            &expected,
            &format!(
                "channel {channel}: the history written on both sides of the change echoes one \
                 delay later, its high-pass retuned on the change's frame with its state kept"
            ),
        );
    }
}

#[kithara::test]
#[case::construction(8000, false)]
#[case::retune(RATE, false)]
#[case::set(8000, true)]
fn feedback_delay_saturates_its_design_and_restores_the_requested_cutoff(
    #[case] start: u32,
    #[case] set: bool,
) {
    let settings = settings(64, 64, 0.5, f32::from(FeedbackHighPass::MAX));
    let mut effect = delay_at(
        Settings {
            high_pass: if set { 20.0 } else { settings.high_pass },
            ..settings
        },
        start,
    );
    if set {
        effect.set(high_pass_change(settings.high_pass));
    }
    let parameters = effect.parameters().to_vec();
    let input = impulses(3 * frames(settings.time));
    let mut models = [Model::new(settings), Model::new(settings)];
    for (rate, cutoff) in [(8000, 4000.0_f64.next_down()), (48_000, 4000.0)] {
        effect.update_sample_rate(rate_of(rate));
        assert_eq!(
            effect.parameters(),
            parameters.as_slice(),
            "rate-independent domains"
        );
        let wet = run(&mut effect, &input, &REGULAR, &[]);
        for ((wet, input), model) in wet.iter().zip(&input).zip(&mut models) {
            let offset = model.wet.len();
            model.filter.coefficients = high_pass(cutoff, rate);
            for sample in input {
                model.step(*sample);
            }
            assert_near(
                wet,
                &model.wet[offset..],
                "saturated then restored TPT echo",
            );
        }
        assert_eq!(
            effect.high_pass(),
            FeedbackHighPass::MAX,
            "requested cutoff"
        );
        assert!(effect.parameters()[2].contains(f64::from(settings.high_pass)));
    }
}

#[kithara::test(timeout(Quick))]
fn feedback_delay_rate_drop_ends_a_cross_past_its_new_length() {
    const FROM: u32 = 1000;
    const TO: u32 = 1007;
    const CHANGE: usize = 2048;
    /// Frames into the 20 ms cross at [`RATE`] when the rate halves: past the
    /// 441 the cross lasts at the new rate.
    const DONE: usize = 640;
    let settings = settings(FROM, 2048, 0.0, f32::from(FeedbackHighPass::MAX));
    let input = sines(CHANGE + DONE + 2048);
    let split = CHANGE + DONE;
    let head = [&input[0][..split], &input[1][..split]].map(<[f32]>::to_vec);
    let tail = [&input[0][split..], &input[1][split..]].map(<[f32]>::to_vec);
    let mut effect = delay(settings);
    run(
        &mut effect,
        &head,
        &REGULAR,
        &[(CHANGE, time(f64::from(TO)))],
    );
    effect.update_sample_rate(rate_of(RATE / 2));
    let wet = run(&mut effect, &tail, &REGULAR, &[]);
    for (channel, (wet, input)) in wet.iter().zip(&input).enumerate() {
        assert_eq!(
            bits(wet),
            bits(&input[split - frames(TO)..input.len() - frames(TO)]),
            "channel {channel}: the cross ends with the rate drop and reads only the new time"
        );
    }
}

#[kithara::test]
#[case::construction(false)]
#[case::retune(true)]
fn feedback_delay_high_pass_boundaries_and_former_holes(#[case] retune: bool) {
    let boundaries = [
        384_000, 768_000, 352_800, 705_600, 44_100, 48_000, 96_000, 192_000, 8_000, 326_461,
        326_462,
    ]
    .into_iter()
    .flat_map(|rate| [20.0, 4000.0].map(|cutoff| (rate, cutoff)));
    for (rate, cutoff) in boundaries.chain([
        (352_800, 20.022_65),
        (384_000, 20.0),
        (768_000, 20.0),
        (8000, 3_999.676_5),
    ]) {
        if f64::from(cutoff) >= f64::from(rate) / 2.0 {
            continue;
        }
        let settings = settings(1, 8, 0.5, cutoff);
        let mut effect = delay_at(settings, if retune { RATE } else { rate });
        if retune {
            effect.update_sample_rate(rate_of(rate));
        }
        assert!(effect.parameters()[2].contains(f64::from(cutoff)));
        let input = [1.0, 0.0, 0.0];
        let mut wet = [[0.0; 3]; 2];
        let [left, right] = &mut wet;
        effect.process([&input, &input], [left, right]);
        let expected = 0.5 * high_pass(cutoff, rate)[2];
        for plane in wet {
            assert_eq!(plane[1], 1.0, "first echo remains unfiltered");
            assert!(
                (f64::from(plane[2]) - expected).abs() <= MODEL,
                "new-rate echo at {rate}, cutoff {cutoff}, retune={retune}: {} vs {expected}",
                plane[2]
            );
        }
    }
}

#[kithara::test]
fn feedback_delay_refuses_a_time_past_its_domain_even_with_spare_capacity() {
    let oversized = f64::from(DelayTime::MAX) + 1.0;
    let capacity = oversized.to_usize().expect("capacity fits usize");
    let mut effect = delay(settings(1, capacity, 0.0, 1000.0));
    assert!(effect.parameters()[0].contains(f64::from(DelayTime::MAX)));
    assert!(!effect.parameters()[0].contains(oversized));
    effect.set(FxParamChange {
        index: 0,
        value: oversized,
    });

    let input = [1.0, 0.0];
    let mut wet = [[0.0; 2]; 2];
    let [left, right] = &mut wet;
    effect.process([&input; 2], [left, right]);
    assert_eq!(
        wet.map(|plane| plane.map(f32::to_bits)),
        [[0.0_f32.to_bits(), 1.0_f32.to_bits()]; 2]
    );
}

#[kithara::test]
fn initial_delay_exceeding_capacity_is_refused_before_preparation() {
    let config = |frames| {
        FeedbackDelayConfig::builder()
            .capacity(NonZeroUsize::MIN)
            .time(DelayTime::checked(frames).expect("fractional delay"))
            .feedback(Feedback::MIN)
            .high_pass(FeedbackHighPass::MIN)
            .build()
    };
    assert!(config(1.5).is_err());
    assert!(config(1.0).is_ok());
}

#[kithara::test]
fn feedback_delay_finishes_silent_time_crossfades_before_reporting_exhaustion() {
    const INITIAL: u32 = 8;
    const FIRST: f64 = 48.0;
    const LAST: f64 = 64.0;
    const BLOCKS: [usize; 4] = [1, 7, 64, 513];
    let settings = settings(INITIAL, 128, 0.5, f32::from(FeedbackHighPass::MIN));
    let ramp = frames(RAMP);
    let silent_len = 2 * ramp + 600;
    let pause = ramp / 3;
    let echo_tail = 4 * frames(64);
    let mut prepared = delay(settings);
    assert!(prepared.tail_exhausted(), "a prepared delay holds silence");
    prepared.set(time(FIRST));
    assert!(
        !prepared.tail_exhausted(),
        "a time change holds the tail at once"
    );
    let single = [(0, time(FIRST))];
    let chained = [(0, time(FIRST)), (ramp / 2, time(LAST))];
    let leads = [(&single[..], FIRST), (&chained[..], LAST)];
    for (changes, final_tap) in leads {
        let mut input = silent(silent_len + echo_tail);
        input[0][silent_len] = 1.0;
        input[1][silent_len] = -0.5;
        let cuts = [silent_len];
        let tap = final_tap.to_usize().expect("a whole tap");
        for block in BLOCKS {
            let (full, _, spent) =
                play_owner(&mut delay(settings), &input, block, changes, &cuts, false);
            let (owned, skipped, _) =
                play_owner(&mut delay(settings), &input, block, changes, &cuts, true);
            assert_eq!(
                full.each_ref().map(|plane| bits(plane)),
                owned.each_ref().map(|plane| bits(plane)),
                "block {block}: owner-skipped silence matches uninterrupted processing"
            );
            assert!(
                spent,
                "block {block}: the tail turns spent during the silent lead"
            );
            assert!(
                skipped >= 1,
                "block {block}: at least one silent block was skipped once exhausted"
            );
            let [left, right] = &full;
            assert_eq!(
                left[silent_len + frames(INITIAL)],
                0.0,
                "block {block}: the left impulse leaves the initial tap silent"
            );
            assert_eq!(
                right[silent_len + frames(INITIAL)],
                0.0,
                "block {block}: the right impulse leaves the initial tap silent"
            );
            assert_eq!(
                left[silent_len + tap],
                1.0,
                "block {block}: the left impulse echoes at the final tap"
            );
            assert_eq!(
                right[silent_len + tap],
                -0.5,
                "block {block}: the right impulse echoes at the final tap"
            );
        }
    }
    let mut mid = silent(pause + echo_tail);
    mid[0][pause] = 1.0;
    mid[1][pause] = -0.5;
    let mid_changes = [(0, time(FIRST))];
    let mid_cuts = [pause];
    for block in BLOCKS {
        let (full, _, _) = play_owner(
            &mut delay(settings),
            &mid,
            block,
            &mid_changes,
            &mid_cuts,
            false,
        );
        let (owned, _, _) = play_owner(
            &mut delay(settings),
            &mid,
            block,
            &mid_changes,
            &mid_cuts,
            true,
        );
        assert_eq!(
            full.each_ref().map(|plane| bits(plane)),
            owned.each_ref().map(|plane| bits(plane)),
            "block {block}: a mid-crossfade impulse matches with owner-skipped silence"
        );
    }
}

#[kithara::test]
fn working_delay_keeps_adjacent_samples_and_signed_zero_across_retune() {
    use kithara_effects::{FxSlot, TypedSlot};

    let cfg = config(settings(2, 8, 0.0, 100.0));
    let rate = rate_of(RATE);
    let mut delay = TypedSlot::<i64, _>::new(cfg)
        .prepare(rate, rate_of(96_000), &pools())
        .unwrap();
    let dry = [i128::from(i64::MAX) << 16, i128::from(i64::MAX - 1) << 16];
    let mut left = [0; 2];
    let mut right = left;
    delay.process([&dry, &dry], [&mut left, &mut right]);
    assert_eq!(left, [0; 2]);
    assert!(!delay.tail_exhausted());
    delay.set(FxParamChange { index: 0, value: 9.0 });
    delay.update_sample_rate(rate_of(96_000));
    delay.process([&[0; 2], &[0; 2]], [&mut left, &mut right]);
    assert_eq!([left, right], [dry, dry]);

    let mut delay = TypedSlot::<f64, _>::new(cfg)
        .prepare(rate, rate, &pools())
        .unwrap();
    let mut left = [0.0; 4];
    let mut right = left;
    let input = [-0.0, 1.0_f64.next_up(), 0.0, 0.0];
    delay.process([&input, &input], [&mut left, &mut right]);
    assert_eq!(left[2].to_bits(), (-0.0_f64).to_bits());
    assert_eq!(right[3], input[1]);
}

#[kithara::test]
fn working_delay_crossfades_a_live_tail_and_retires_on_bypass() {
    use kithara_effects::{FxSlot, Switch, TypedSlot};

    let rate = rate_of(48_000);
    let slot = TypedSlot::<f64, _>::new(config(settings(4, 8, 0.5, 100.0)));
    let mut effect = Switch::new(slot).prepare(rate, rate, &pools()).unwrap();
    effect.set(FxParamChange { index: 3, value: 1.0 });
    effect.reset();
    effect.process([&[1.0], &[0.0]], [&mut [0.0], &mut [0.0]]);
    effect.set(FxParamChange { index: 3, value: 0.0 });
    let mut left = [0.0; 239];
    let mut right = left;
    effect.process([&[0.0; 239]; 2], [&mut left, &mut right]);
    assert!((left[3] - (1.0 - 4.0 / 240.0)).abs() < 1e-14);
    assert!(left[7] > 0.4 && left[7] < 0.5);
    assert_eq!(right, [0.0; 239]);
    assert!(!effect.tail_exhausted());
    effect.process([&[0.0], &[0.0]], [&mut [0.0], &mut [0.0]]);
    assert!(effect.tail_exhausted());
}

#[kithara::test]
fn active_working_processors_are_partition_invariant() {
    use kithara_dsp::StatefulSample;
    use kithara_effects::{
        FxSlot, TypedSlot,
        chorus::ChorusConfig,
        glue_compressor::{Amount, GlueCompressorConfig},
        phaser::PhaserConfig,
        reverb::ReverbConfig,
        sub_mono::SubMonoConfig,
    };
    use kithara_signal::{I24, IntSample, Sample, U24};

    fn exercise<T: StatefulSample + Send>(sample: Sample<T>)
    where
        T::History: Send + PartialEq + std::fmt::Debug + ToPrimitive,
        T::Storage: Send,
        T::DefaultPolicy: Send,
    {
        let rate = rate_of(48_000);
        let region = pools();
        let glue = GlueCompressorConfig::builder().amount(Amount::MAX).build();
        let delay = config(settings(3, 8, 0.25, 1000.0));
        let slots: [&dyn FxSlot<kithara_test_utils::bufpool::TestPools, T::History>; 6] = [
            &TypedSlot::<T, _>::new(delay),
            &TypedSlot::<T, _>::new(ChorusConfig::default()),
            &TypedSlot::<T, _>::new(PhaserConfig::default()),
            &TypedSlot::<T, _>::new(glue),
            &TypedSlot::<T, _>::new(ReverbConfig::default()),
            &TypedSlot::<T, _>::new(SubMonoConfig::default()),
        ];
        let input = vec![T::input(sample).unwrap(); 2048];
        let silent = vec![T::ZERO; input.len()];
        for slot in slots {
            let mut effect = slot.prepare(rate, rate, &region).unwrap();
            let [mut left, mut right, mut a, mut b] = std::array::from_fn(|_| silent.clone());
            effect.process([&input, &silent], [&mut left, &mut right]);
            assert_ne!(left, silent);
            assert_ne!(left, input);
            effect.reset();
            for range in [0..1, 1..129, 129..2048] {
                effect.process(
                    [&input[range.clone()], &silent[range.clone()]],
                    [&mut a[range.clone()], &mut b[range]],
                );
            }
            assert_eq!([a, b], [left, right]);
        }
    }

    macro_rules! integers {
        ($($ty:ty),+) => { $(
            {
                let code = <$ty as IntSample>::EQUILIBRIUM_I128
                    + (1_i128 << (<$ty as kithara_signal::SampleRepr>::BIT_DEPTH - 2));
                let storage = <$ty as IntSample>::from_i128_checked(code).unwrap();
                let raw = <$ty as kithara_signal::SampleRepr>::to_raw(storage);
                exercise(Sample::<$ty>::new(raw).unwrap());
            }
        )+ };
    }
    integers!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);
    exercise(Sample::<f32>::new(0.5).unwrap());
    exercise(Sample::<f64>::new(0.5).unwrap());
}

#[kithara::test]
fn fractional_echoes_recombine_with_dry_without_pcm_stores() {
    use kithara_dsp::{StatefulSample, pcm::Store};
    use kithara_effects::{FxSlot, TypedSlot};
    use kithara_signal::Sample;

    let rate = rate_of(48_000);
    let slot = TypedSlot::<i64, _>::new(config(settings(1, 4, 0.0, 100.0)));
    let prepare = |time| {
        let mut effect = slot.prepare(rate, rate, &pools()).unwrap();
        effect.set(FxParamChange { index: 0, value: time });
        effect.reset();
        effect
    };
    let mut first = prepare(1.5);
    let mut second = prepare(1.5);
    let mut send = prepare(3.0);
    let sample = i64::input(Sample::<i64>::new(1).unwrap()).unwrap();
    let dry = [sample, 0, 0, 0, 0, 0];
    let [mut a, mut b, mut wet, mut parallel, mut right] = [[0_i128; 6]; 5];
    first.process([&dry, &dry], [&mut a, &mut b]);
    second.process([&a, &b], [&mut wet, &mut right]);
    send.process([&dry, &dry], [&mut parallel, &mut right]);
    assert_eq!(wet, [0, 0, sample / 4, sample / 2, sample / 4, 0]);
    assert_eq!(parallel, [0, 0, 0, sample, 0, 0]);
    let gains = [1.0, 0.5, 0.5].map(|g| i64::coefficient(g).unwrap());
    let mut result = [0; 6];
    for i in 0..6 {
        let mixed = i64::weighted(&[dry[i], wet[i], parallel[i]], &gains).unwrap();
        let packed: Sample<i64> = i64::output(mixed, Store::Checked).unwrap();
        result[i] = packed.get();
    }
    assert_eq!(result, [1, 0, 0, 1, 0, 0]);
}
