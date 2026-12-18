#![forbid(unsafe_code)]

use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex},
};

use kithara_bufpool::PoolRegion;
use kithara_effects::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxPrepareError,
    FxSlot, FxSlotParam, Switch,
    saturator::{Drive, SaturatorConfig},
};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive as _;

/// Frames in a 5 ms fade at 48 kHz.
const FADE: usize = 240;
const BLOCK: usize = 128;
const FRAMES: usize = 4 * BLOCK;
/// What a [`Probe`] multiplies its input by.
const GAIN: f32 = 2.0;
/// Silent frames a [`Probe`] needs to spend its tail.
const TAIL: usize = 100;

type Planes = [Vec<f32>; 2];

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("a nonzero rate");

/// Its output is its input times [`GAIN`]; its tail lasts [`TAIL`] silent
/// frames. It logs every frame it hears, and as a slot it prepares probes that
/// share its log.
#[derive(Clone)]
struct Probe {
    heard: Arc<Mutex<Vec<[f32; 2]>>>,
    parameters: [FxParamDescriptor; 1],
    tail: usize,
}

impl Probe {
    fn new() -> Self {
        let linear = Some(FxParamMapping::Linear);
        let level = FxParamDescriptor::checked(0.0..=1.0, FxParamUnit::Ratio, linear);
        Self {
            heard: Arc::default(),
            parameters: [level.expect("0..=1 is a linear range")],
            tail: 0,
        }
    }

    fn heard(&self) -> Vec<[f32; 2]> {
        self.heard.lock().expect("heard log").clone()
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
                *out = GAIN * sample;
            }
        }
        let silent = left.iter().chain(right).all(|sample| *sample == 0.0);
        self.tail = if silent {
            self.tail.saturating_sub(left.len())
        } else {
            TAIL
        };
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

/// Renders through a switch that has settled off: the input passes bit for
/// bit and the processor gets no calls.
fn assert_bypass(switch: &mut dyn DeckEffect, probe: &Probe, input: &Planes) {
    let calls = probe.heard().len();
    assert_eq!(bits(&render(switch, input)), bits(input));
    assert_eq!(probe.heard().len(), calls);
}

/// Checks the crossfade of `input` with its processed output at the share
/// `t` gives each frame, in fade steps; a settled end is exact to the bit.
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
fn switch_fades_the_full_signal_in_and_out_and_drains_the_processor_while_off() {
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
    let heard = probe.heard();
    let (faded, drained) = heard[FRAMES..].split_at(FADE - 1);
    assert_eq!(faded, &frames(&input)[..FADE - 1]);
    assert!(drained.len() >= TAIL && drained.iter().all(|frame| *frame == [0.0; 2]));
    assert!(switch.tail_exhausted(), "the drain ends with the tail");
    assert_bypass(&mut *switch, &probe, &input);

    enable(&mut *switch, 1.0);
    let again = render(&mut *switch, &input);
    assert_eq!(bits(&again), bits(&on), "on again restarts clean");

    let drive = Switch::new(SaturatorConfig::builder().drive(Drive::MAX).build());
    let prepare = || drive.prepare(RATE, RATE, &pools()).expect("prepared");
    let (mut reused, mut fresh) = (prepare(), prepare());
    enable(&mut *reused, 1.0);
    let _ = render(&mut *reused, &input);
    enable(&mut *reused, 0.0);
    let silence = [vec![0.0; FRAMES], vec![0.0; FRAMES]];
    let drained = (0..1_000).any(|_| {
        let _ = render(&mut *reused, &silence);
        reused.tail_exhausted()
    });
    assert!(drained, "the saturator drains back to rest");
    let quiet = input.map(|plane| plane.iter().map(|s| 0.1 * s).collect());
    enable(&mut *reused, 1.0);
    enable(&mut *fresh, 1.0);
    let power = |planes: Planes| planes.iter().flatten().map(|s| s * s).sum::<f32>();
    let ratio = power(render(&mut *reused, &quiet)) / power(render(&mut *fresh, &quiet));
    assert!(
        ratio.log10().abs() <= 0.01,
        "restarted {ratio} times as loud as fresh"
    );
}
