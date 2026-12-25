#![forbid(unsafe_code)]

use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
    sync::{Arc, Mutex},
};

use kithara_bufpool::PoolRegion;
use kithara_effects::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxPrepareError,
    FxSlot, FxSlotParam, MasterFx, MasterSlot, Switch,
    chorus::ChorusConfig,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
    glue_compressor::GlueCompressorConfig,
    graphic_eq::GraphicEqConfig,
    phaser::PhaserConfig,
    reverb::ReverbConfig,
    saturator::SaturatorConfig,
    spectral::{Longest, SpectralDelayConfig},
    sub_mono::SubMonoConfig,
    tone::ToneConfig,
};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use num_traits::ToPrimitive as _;

const FADE: usize = 240;
const BLOCK: usize = 128;
const FRAMES: usize = 4 * BLOCK;
const GAIN: f32 = 2.0;
const TAIL: usize = 100_000;

type Planes = [Vec<f32>; 2];
type Slot = dyn FxSlot<TestPools>;

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");

#[derive(Clone)]
struct Probe {
    gain: f32,
    heard: Arc<Mutex<Vec<[f32; 2]>>>,
    parameters: [FxParamDescriptor; 1],
    tail: usize,
}

impl Probe {
    fn new() -> Self {
        Self::with_gain(GAIN)
    }

    fn heard(&self) -> Vec<[f32; 2]> {
        self.heard.lock().expect("heard log").clone()
    }

    fn with_gain(gain: f32) -> Self {
        let linear = Some(FxParamMapping::Linear);
        let level = FxParamDescriptor::checked(0.0..=1.0, FxParamUnit::Ratio, linear);
        Self {
            gain,
            heard: Arc::default(),
            parameters: [level.expect("0..=1 is a linear range")],
            tail: 0,
        }
    }
}

impl<S> FxSlot<S> for Probe {
    fn parameters(&self) -> Vec<FxSlotParam> {
        vec![FxSlotParam::checked(self.parameters[0].clone(), 0.5).expect("0.5 is in range")]
    }

    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(self.clone()))
    }
}

impl DeckEffect for Probe {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, [left, right]: [&[f32]; 2], [out_left, out_right]: [&mut [f32]; 2]) {
        let frames = left.iter().zip(right).map(|(left, right)| [*left, *right]);
        self.heard.lock().expect("heard log").extend(frames);
        for (input, output) in [left, right].into_iter().zip([out_left, out_right]) {
            for (sample, out) in input.iter().zip(output) {
                *out = self.gain * sample;
            }
        }
        let silent = left.iter().chain(right).all(|sample| *sample == 0.0);
        self.tail = if silent {
            self.tail.saturating_sub(left.len())
        } else {
            TAIL
        };
    }

    fn reset(&mut self) {
        self.tail = 0;
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.tail == 0
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

fn render(effect: &mut dyn DeckEffect, input: &Planes) -> Planes {
    let mut output = [vec![0.0; FRAMES], vec![0.0; FRAMES]];
    let [left, right] = &mut output;
    let outputs = left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK));
    let inputs = input[0].chunks(BLOCK).zip(input[1].chunks(BLOCK));
    for ((a, b), (l, r)) in inputs.zip(outputs) {
        effect.process([a, b], [l, r]);
    }
    output
}

fn enable(effect: &mut dyn DeckEffect, value: f64) {
    effect.set(FxParamChange { index: 1, value });
    assert!(!effect.tail_exhausted(), "a pending fade is unfinished");
}

fn frames(planes: &Planes) -> Vec<[f32; 2]> {
    let [left, right] = planes;
    left.iter().zip(right).map(|(l, r)| [*l, *r]).collect()
}

fn bits(planes: &Planes) -> Vec<Vec<u32>> {
    let plane = |plane: &Vec<f32>| plane.iter().map(|s| s.to_bits()).collect();
    planes.iter().map(plane).collect()
}

fn assert_bypass(switch: &mut dyn DeckEffect, probe: &Probe, input: &Planes) {
    let calls = probe.heard().len();
    assert_eq!(bits(&render(switch, input)), bits(input));
    assert_eq!(probe.heard().len(), calls);
}

fn assert_mix(output: &Planes, input: &Planes, t: impl Fn(usize) -> usize) {
    let fade = FADE.to_f32().expect("fade");
    for (out, dry) in output.iter().zip(input) {
        for (frame, (out, dry)) in out.iter().zip(dry).enumerate() {
            let share = t(frame).min(FADE).to_f32().expect("share") / fade;
            let expected = (1.0 - share) * dry + share * (GAIN * dry);
            let settled = share == 0.0 || share == 1.0;
            let exact = out.to_bits() == expected.to_bits();
            assert!(
                exact || !settled && (out - expected).abs() <= 1e-6,
                "frame {frame}"
            );
        }
    }
}

#[kithara::test]
fn switch_fades_the_full_signal_in_and_out_and_never_calls_the_processor_while_off() {
    let probe = Probe::new();
    let slot = Switch::new(probe.clone());
    let declared = FxSlot::<()>::parameters(&slot);
    assert_eq!(declared[0], FxSlot::<()>::parameters(&probe)[0]);
    let enabled = declared[1].descriptor();
    let shape = (enabled.range(), enabled.mapping(), declared[1].initial());
    assert_eq!((declared.len(), shape), (2, (&(0.0..=1.0), None, 0.0)));
    assert_eq!(FxSlot::<()>::parameters_at(&slot, RATE), declared);
    let mut switch = slot.prepare(RATE, RATE, &pools()).expect("prepared");
    let descriptors: Vec<_> = declared.iter().map(|p| p.descriptor().clone()).collect();
    assert_eq!(switch.parameters(), descriptors.as_slice());

    let mut input = [vec![0.5; FRAMES], vec![-0.25; FRAMES]];
    (input[0][3], input[1][7]) = (-0.0, -0.0);
    assert_bypass(&mut *switch, &probe, &input);

    enable(&mut *switch, 1.0);
    let on = render(&mut *switch, &input);
    assert_mix(&on, &input, |frame| frame + 1);
    assert_eq!(
        probe.heard(),
        frames(&input),
        "the processor hears the input"
    );

    enable(&mut *switch, 0.0);
    let off = render(&mut *switch, &input);
    assert_mix(&off, &input, |frame| (FADE - 1).saturating_sub(frame));
    let faded = &frames(&input)[..FADE - 1];
    let heard = probe.heard();
    assert!(heard[FRAMES..] == *faded, "called without a share");
    assert!(switch.tail_exhausted(), "a tail nobody hears is no tail");
    assert_bypass(&mut *switch, &probe, &input);

    enable(&mut *switch, 1.0);
    let again = render(&mut *switch, &input);
    assert_eq!(bits(&again), bits(&on), "on again fades in alike");
}

const SESSION: usize = 4_000;

const SCRIPT: [(usize, f64, f64, f32); 11] = [
    (5, 2.0, 1.0, 2.0),
    (600, 3.0, 1.0, 3.0),
    (1_200, 4.0, 1.0, -1.0),
    (1_300, 3.0, 1.0, 3.0),
    (1_350, 1.0, 1.0, 1.0),
    (1_800, 0.0, 0.0, 1.0),
    (2_300, 3.0, 1.0, 3.0),
    (2_800, 3.0, 0.0, 1.0),
    (2_900, 3.0, 1.0, 3.0),
    (3_000, 3.0, 1.0, 3.0),
    (3_300, 3.0, 0.0, 1.0),
];

fn offer(probes: &[Probe; 4]) -> MasterSlot<TestPools> {
    let [first, second, third, fourth] = probes.clone();
    MasterSlot::new(MasterFx::Tone)
        .offer(MasterFx::Sub, first)
        .offer(MasterFx::Tone, second)
        .offer(MasterFx::Glue, third)
        .offer(MasterFx::Drive, fourth)
}

fn scripted_gains() -> Vec<f32> {
    let mut gains = vec![1.0_f32; SESSION];
    let moves = SCRIPT.chunk_by(|a, b| (a.1, a.2) == (b.1, b.2));
    let moves: Vec<_> = moves.map(|same| same[0]).collect();
    for (index, (at, _, _, goal)) in moves.iter().enumerate() {
        let until = moves.get(index + 1).map_or(SESSION, |next| next.0);
        let from = gains[at - 1];
        for (frame, gain) in gains[*at..until].iter_mut().enumerate() {
            let step = (frame + 1).min(FADE);
            let share = step.to_f32().expect("step") / FADE.to_f32().expect("fade");
            *gain = from + share * (goal - from);
        }
    }
    gains
}

#[kithara::test]
fn master_slot_moves_between_full_signals_and_calls_only_what_is_heard() {
    const HEARD: [&[(usize, usize)]; 4] = [
        &[(1_350, 1_800)],
        &[(5, 600)],
        &[(600, 1_350), (2_300, 3_300)],
        &[(1_200, 1_350)],
    ];

    let rate = |hz| NonZeroU32::new(hz).expect("a nonzero rate");
    let probes = || [1.0, 2.0, 3.0, -1.0].map(Probe::with_gain);
    let slot = offer(&probes());
    let declared = slot.parameters();
    let initial: Vec<_> = declared.iter().map(FxSlotParam::initial).collect();
    assert_eq!(initial, [2.0, 0.0, 0.5, 0.5, 0.5, 0.5]);
    let (selector, enabled) = (declared[0].descriptor(), declared[1].descriptor());
    assert_eq!((selector.range(), selector.mapping()), (&(0.0..=4.0), None));
    assert_eq!((enabled.range(), enabled.mapping()), (&(0.0..=1.0), None));

    let wave = |frame: usize| 0.3 + 0.2 * (frame.to_f32().expect("frame") * 0.05).sin();
    let left: Vec<_> = (0..SESSION).map(wave).collect();
    let input = [left.clone(), left.iter().map(|s| -0.5 * s).collect()];
    let gains = scripted_gains();
    for block in [SESSION, 1, 7, 64, 513] {
        let probes = probes();
        let mut slot = offer(&probes).prepare(RATE, RATE, &pools()).expect("p");
        let descriptors: Vec<_> = declared.iter().map(|p| p.descriptor().clone()).collect();
        assert_eq!(slot.parameters(), descriptors.as_slice());
        let mut output = [vec![0.0; SESSION], vec![0.0; SESSION]];
        let [out_left, out_right] = &mut output;
        let mut start = 0;
        while start < SESSION {
            for (_, selector, enabled, _) in SCRIPT.iter().filter(|edit| edit.0 == start) {
                for (index, value) in [(0, *selector), (1, *enabled)] {
                    slot.set(FxParamChange { index, value });
                }
            }
            let due = SCRIPT.iter().map(|edit| edit.0).find(|at| *at > start);
            let end = (start + block).min(due.unwrap_or(SESSION));
            let span = start..end;
            slot.process(
                [&input[0][span.clone()], &input[1][span.clone()]],
                [&mut out_left[span.clone()], &mut out_right[span]],
            );
            start = end;
        }
        for (out, dry) in output.iter().zip(&input) {
            for (frame, (out, dry)) in out.iter().zip(dry).enumerate() {
                let settled = SCRIPT.iter().rfind(|edit| edit.0 <= frame);
                let settled = settled.is_none_or(|edit| frame + 1 >= edit.0 + FADE);
                let expected = gains[frame] * dry;
                let exact = out.to_bits() == expected.to_bits();
                assert!(
                    exact || !settled && (out - expected).abs() <= 1e-6,
                    "{block}-frame blocks at {frame}: {out} for {expected}"
                );
            }
        }
        let played = frames(&input);
        for (probe, spans) in probes.iter().zip(HEARD) {
            let span = |&(from, left): &(usize, usize)| &played[from..left + FADE - 1];
            let audible: Vec<_> = spans.iter().flat_map(span).copied().collect();
            let heard = probe.heard();
            assert!(heard == audible, "{block}-frame blocks: {}", heard.len());
        }
        assert!(slot.tail_exhausted());
    }

    let mut slot = slot
        .prepare(RATE, rate(96_000), &pools())
        .expect("prepared");
    enable(&mut *slot, 1.0);
    let ones = [1.0_f32; 2 * FADE];
    let (mut left, mut right) = (ones, ones);
    let mut run = |slot: &mut dyn DeckEffect, frames: usize| {
        let input = [&ones[..frames]; 2];
        slot.process(input, [&mut left[..frames], &mut right[..frames]]);
        left[frames - 1]
    };
    assert_eq!(run(&mut *slot, FADE / 2), 1.5);
    slot.update_sample_rate(rate(96_000));
    assert_eq!(
        run(&mut *slot, FADE / 2),
        1.75,
        "half as fast at twice the rate"
    );
    assert_eq!(run(&mut *slot, FADE / 2), 2.0);
}

#[kithara::test]
fn a_menu_names_each_processor_once_and_may_be_empty() {
    let input = [vec![0.5; FRAMES], vec![-0.25; FRAMES]];
    let menu = [
        (MasterFx::Sub, 2.0),
        (MasterFx::Tone, 3.0),
        (MasterFx::Sub, 5.0),
    ];
    for (offers, choices, gain) in [
        (&menu[..], &[MasterFx::Sub, MasterFx::Tone][..], 5.0),
        (&[], &[], 1.0),
    ] {
        let empty = MasterSlot::<TestPools>::new(MasterFx::Sub);
        let offer = |slot: MasterSlot<_>, &(fx, gain): &(MasterFx, f32)| {
            slot.offer(fx, Probe::with_gain(gain))
        };
        let slot = offers.iter().fold(empty, offer);
        assert!(
            slot.choices()
                .expect("a menu")
                .iter()
                .eq(choices.iter().copied())
        );
        assert_eq!(slot.parameters().len(), 2 + choices.len());
        let mut prepared = slot.prepare(RATE, RATE, &pools()).expect("prepared");
        prepared.set(FxParamChange {
            index: 1,
            value: 1.0,
        });
        let output = render(&mut *prepared, &input);
        let settled = output.iter().zip(&input).all(|(out, dry)| {
            let mut pairs = out.iter().zip(dry).skip(FADE);
            pairs.all(|(out, dry)| *out == gain * dry)
        });
        assert!(settled, "{} offers", offers.len());
    }
}

fn play(effect: &mut dyn DeckEffect, span: Range<usize>) -> Planes {
    let tone = |frame: usize| 0.4 * (frame.to_f32().expect("frame") * 0.02).cos();
    let left: Vec<_> = span.map(tone).collect();
    let right: Vec<_> = left.iter().map(|sample| 0.3 * sample).collect();
    let mut output = [vec![0.0; left.len()], vec![0.0; left.len()]];
    let [out_left, out_right] = &mut output;
    effect.process([&left, &right], [out_left, out_right]);
    output
}

fn alone(slot: &Slot, rate: NonZeroU32, change: FxParamChange) -> Box<dyn DeckEffect> {
    let mut effect = slot.prepare(rate, FAST, &pools()).expect("prepared");
    effect.set(change);
    let silence = vec![0.0; 10_000];
    let [left, right] = &mut [silence.clone(), silence.clone()];
    effect.process([&silence, &silence], [left, right]);
    effect
}

const FAST: NonZeroU32 = NonZeroU32::new(96_000).expect("a nonzero rate");

#[kithara::test]
#[case::still_fading(FADE / 2)]
#[case::gone(2 * FADE)]
fn a_choice_comes_back_without_its_past_unless_it_still_sounds(#[case] away: usize) {
    const PLAYED: usize = 4_000;
    const ENABLED: usize = 1;
    let slot = MasterSlot::new(MasterFx::Sub)
        .offer(MasterFx::Sub, SubMonoConfig::default())
        .offer(MasterFx::Tone, ToneConfig::default())
        .offer(MasterFx::Glue, GlueCompressorConfig::default())
        .offer(MasterFx::Drive, SaturatorConfig::default());
    let slot: &Slot = &slot;
    let graphic = GraphicEqConfig::default();
    let eq = Switch::new(graphic);
    let change = |index, value| FxParamChange { index, value };
    let choices: [(u8, &Slot, usize, [f64; 2]); 5] = [
        (1, &SubMonoConfig::default(), 2, [200.0, 60.0]),
        (2, &ToneConfig::default(), 3, [1.9, 0.6]),
        (3, &GlueCompressorConfig::default(), 6, [1.0, 0.4]),
        (4, &SaturatorConfig::default(), 7, [1.0, 0.3]),
        (4, &SaturatorConfig::default(), 7, [0.0, 0.3]),
    ];
    let mut scenes = vec![];
    for (position, inner, index, values) in choices {
        let (choice, other) = (f64::from(position), f64::from(position % 4 + 1));
        let selected = change(0, choice);
        let start = [selected, change(ENABLED, 1.0)];
        for (leave, back) in [
            (change(ENABLED, 0.0), change(ENABLED, 1.0)),
            (change(0, 0.0), selected),
            (change(0, other), selected),
        ] {
            scenes.push((slot, start, (inner, [index, 0], values), leave, back));
        }
    }
    let (off, on) = (change(11, 0.0), change(11, 1.0));
    for index in [0, 3] {
        let inner = (&graphic as _, [index; 2], [12.0, -12.0]);
        scenes.push((&eq, [on; 2], inner, off, on));
    }

    for (scene, (slot, start, inner, leave, back)) in scenes.into_iter().enumerate() {
        let (inner, [index, native], [before, after]) = inner;
        let mut switched = slot.prepare(RATE, FAST, &pools()).expect("prepared");
        let mut reference = alone(inner, RATE, change(native, before));
        for edit in [start[0], start[1], change(index, before)] {
            switched.set(edit);
        }
        let mut now = 0;
        let mut hear = |effects: [&mut dyn DeckEffect; 2], frames: usize| {
            let span = now..now + frames;
            now = span.end;
            effects.map(|effect| play(effect, span.clone()))
        };
        let _ = hear([&mut *switched, &mut *reference], PLAYED);
        switched.set(leave);
        let _ = hear([&mut *switched, &mut *reference], away / 2);
        switched.set(change(index, after));
        reference.set(change(native, after));
        switched.update_sample_rate(FAST);
        reference.update_sample_rate(FAST);
        let _ = hear([&mut *switched, &mut *reference], away / 2);
        if away > FADE {
            reference = alone(inner, FAST, change(native, after));
        }
        switched.set(back);
        let returned = hear([&mut *switched, &mut *reference], PLAYED);
        switched.update_sample_rate(RATE);
        reference.update_sample_rate(RATE);
        let slowed = hear([&mut *switched, &mut *reference], PLAYED);
        for (part, planes, from) in [("back", returned, 2 * FADE), ("slowed", slowed, 0)] {
            let [heard, expected] = planes;
            for (heard, expected) in heard.iter().zip(&expected) {
                let pairs = heard.iter().zip(expected).skip(from);
                let drift = pairs.fold(0.0_f32, |drift, (a, b)| drift.max((a - b).abs()));
                assert!(drift <= 1e-6, "scene {scene} {part}: {drift}");
            }
        }
    }
}

#[kithara::test]
fn a_rack_unit_comes_back_like_a_new_one() {
    let delay = FeedbackDelayConfig::builder()
        .time(DelayTime::checked(700.0).expect("a delay time"))
        .capacity(NonZeroUsize::new(2_000).expect("a nonzero capacity"))
        .feedback(Feedback::checked(0.5).expect("a feedback ratio"))
        .high_pass(FeedbackHighPass::checked(200.0).expect("a high-pass cutoff"))
        .build()
        .expect("a delay within its capacity");
    let spectral = SpectralDelayConfig::builder()
        .longest(Longest::checked(0.032).expect("a spectral delay"))
        .build()
        .expect("longest fits max_delay");
    let scenes: [(Box<Slot>, [f64; 2]); 5] = [
        (Box::new(Switch::new(ReverbConfig::default())), [0.5, 3.0]),
        (Box::new(Switch::new(delay)), [900.0, 500.0]),
        (Box::new(Switch::new(ChorusConfig::default())), [0.03, 0.02]),
        (Box::new(Switch::new(PhaserConfig::default())), [0.1, 2.0]),
        (Box::new(Switch::new(spectral)), [0.043, 0.022]),
    ];
    for (scene, (slot, [first, last])) in scenes.into_iter().enumerate() {
        let on = slot.parameters().len() - 1;
        let prepare = || slot.prepare(RATE, RATE, &pools()).expect("prepared");
        let (mut used, mut new, mut stale) = (prepare(), prepare(), prepare());
        let set = |effect: &mut dyn DeckEffect, index, value| {
            effect.set(FxParamChange { index, value });
        };
        for effect in [&mut used, &mut stale] {
            set(&mut **effect, on, 1.0);
            let _ = play(&mut **effect, 0..4_000);
            set(&mut **effect, 0, first);
        }
        set(&mut *used, on, 0.0);
        for effect in [&mut used, &mut stale] {
            let _ = play(&mut **effect, 4_000..4_000 + FADE / 2);
            set(&mut **effect, 0, last);
        }
        set(&mut *new, 0, last);
        let _ = play(&mut *used, 4_000 + FADE / 2..5_000);
        let _ = play(&mut *stale, 4_000 + FADE / 2..4_000 + FADE - 1);
        let [back, expected] = [&mut used, &mut new].map(|effect| {
            set(&mut **effect, on, 1.0);
            play(&mut **effect, 5_000..10_000)
        });
        let unreset = play(&mut *stale, 5_000..10_000);
        assert!(bits(&back) == bits(&expected), "scene {scene}");
        assert!(
            back[0][FADE..].iter().any(|sample| sample.abs() > 1e-3),
            "scene {scene}: fresh delayed output is observable"
        );
        let stale_diff = back[0][FADE..]
            .iter()
            .zip(&unreset[0][FADE..])
            .fold(0.0_f32, |diff, (a, b)| diff.max((a - b).abs()));
        assert!(
            stale_diff > 1e-2,
            "scene {scene}: unreset history must diverge, got {stale_diff}"
        );
    }
}

#[kithara::test]
fn production_choices_rest_only_when_silence_changes_nothing() {
    const SILENCES: [Range<usize>; 2] = [0..4_500, 5_524..13_800];
    const FAINT_DRIVE: f64 = 0.0008;

    let slot = MasterSlot::new(MasterFx::Sub)
        .offer(MasterFx::Sub, SubMonoConfig::default())
        .offer(MasterFx::Tone, ToneConfig::default())
        .offer(MasterFx::Glue, GlueCompressorConfig::default())
        .offer(MasterFx::Drive, SaturatorConfig::default());
    let eq = Switch::new(GraphicEqConfig::default());
    let master = |selector, index, values: [f64; 2], rests: [bool; 2]| {
        let start = [(0, 0, selector), (0, 1, 1.0)];
        (&slot as &Slot, start, index, values, rests)
    };
    let flat = [(0, 1, 12.0), (0, 11, 1.0)];
    let scenes = [
        master(1.0, 2, [200.0, 40.0], [true, true]),
        master(2.0, 3, [1.9, 0.6], [true, true]),
        master(3.0, 6, [0.2, 1.0], [true, false]),
        master(4.0, 7, [1.0, 0.1], [true, false]),
        master(4.0, 7, [0.0, FAINT_DRIVE], [true, true]),
        (&eq, flat, 0, [12.0, -12.0], [true, true]),
    ];
    let [lead, pause] = SILENCES;
    let mut left: Vec<_> = (0..pause.end + 1_000)
        .map(|frame: usize| 0.4 * (frame.to_f32().expect("frame") * 0.02).cos())
        .collect();
    for silence in SILENCES {
        left[silence].fill(0.0);
    }
    let input = [left.clone(), left.iter().map(|s| -0.5 * s).collect()];
    for (scene, (slot, start, index, [before, inside], rests)) in scenes.into_iter().enumerate() {
        let edits = [
            (lead.end - 100, index, inside),
            (pause.start - 5, index, before),
            (pause.end - 100, index, inside),
            (pause.end + 101, index, before),
        ];
        let edits = [&start[..], &edits[..]].concat();
        let hear = |block: usize, may_rest: bool| {
            let mut effect = slot.prepare(RATE, RATE, &pools()).expect("prepared");
            let mut output = [vec![0.0_f32; left.len()], vec![0.0; left.len()]];
            let [out_left, out_right] = &mut output;
            let mut start = 0;
            let mut rested = [false; 2];
            while start < left.len() {
                for (_, index, value) in edits.iter().filter(|edit| edit.0 == start) {
                    let (index, value) = (*index, *value);
                    effect.set(FxParamChange { index, value });
                }
                let due = edits.iter().map(|edit| edit.0).find(|at| *at > start);
                let end = (start / block * block + block)
                    .min(due.unwrap_or(left.len()))
                    .min(left.len());
                let span = start..end;
                start = end;
                let within =
                    |silence: &Range<usize>| silence.start <= span.start && span.end <= silence.end;
                if let Some(silence) = SILENCES.iter().position(within)
                    && may_rest
                    && effect.tail_exhausted()
                {
                    rested[silence] = true;
                    continue;
                }
                effect.process(
                    [&input[0][span.clone()], &input[1][span.clone()]],
                    [&mut out_left[span.clone()], &mut out_right[span]],
                );
            }
            (output, rested)
        };
        let (reference, _) = hear(left.len(), false);
        for block in [1, 7, 16, 17, 64, 513] {
            let (output, rested) = hear(block, true);
            assert_eq!(rested, rests, "scene {scene}, {block}-frame blocks");
            let pairs = reference.iter().flatten().zip(output.iter().flatten());
            let drift = pairs.fold(0.0_f32, |drift, (a, b)| drift.max((a - b).abs()));
            assert!(
                drift <= 1e-6,
                "scene {scene}, {block}-frame blocks: {drift}"
            );
        }
    }
}

#[kithara::test]
fn empty_process_calls_do_not_commit_pending_switch_edits() {
    const ENABLED: usize = 3;
    let slot = Switch::new(ToneConfig::default());
    let prepare = || slot.prepare(RATE, RATE, &pools()).expect("prepared");
    let settle = |effect: &mut dyn DeckEffect| {
        effect.set(FxParamChange {
            index: 0,
            value: 1.9,
        });
        effect.set(FxParamChange {
            index: ENABLED,
            value: 1.0,
        });
        let _ = play(effect, 0..4_000);
        effect.set(FxParamChange {
            index: ENABLED,
            value: 0.0,
        });
        let _ = play(effect, 4_000..4_000 + 2 * FADE);
    };
    let start = 4_000 + 2 * FADE;
    let end = start + 4_000;

    let mut plain = prepare();
    settle(&mut *plain);
    plain.set(FxParamChange {
        index: ENABLED,
        value: 1.0,
    });
    plain.set(FxParamChange {
        index: 0,
        value: 0.6,
    });
    let without = play(&mut *plain, start..end);

    let mut interrupted = prepare();
    settle(&mut *interrupted);
    interrupted.set(FxParamChange {
        index: ENABLED,
        value: 1.0,
    });
    interrupted.process([&[], &[]], [&mut [], &mut []]);
    interrupted.set(FxParamChange {
        index: 0,
        value: 0.6,
    });
    interrupted.process([&[], &[]], [&mut [], &mut []]);
    let with_empty = play(&mut *interrupted, start..end);

    assert_eq!(bits(&without), bits(&with_empty));

    let change = FxParamChange {
        index: 0,
        value: 0.6,
    };
    let mut reference = alone(&ToneConfig::default(), RATE, change);
    let expected = play(&mut *reference, start..end);
    for (heard, expected) in without.iter().zip(&expected) {
        let pairs = heard.iter().zip(expected).skip(FADE);
        let drift = pairs.fold(0.0_f32, |drift, (a, b)| drift.max((a - b).abs()));
        assert!(drift <= 1e-6);
    }

    let probe = Probe::new();
    let mut switch = Switch::new(probe.clone())
        .prepare(RATE, RATE, &pools())
        .expect("prepared");
    switch.set(FxParamChange {
        index: 1,
        value: 1.0,
    });
    switch.process([&[], &[]], [&mut [], &mut []]);
    switch.set(FxParamChange {
        index: 1,
        value: 0.0,
    });
    assert!(switch.tail_exhausted());
    assert!(probe.heard().is_empty());
    let input = [vec![0.5; FRAMES], vec![-0.25; FRAMES]];
    assert_bypass(&mut *switch, &probe, &input);
}
