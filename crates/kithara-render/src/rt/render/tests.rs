use std::num::NonZeroU32;

use kithara_command::{Batch, Port as _, When};
use kithara_effects::{DeckEffect, FxParamChange, FxParamDescriptor, FxParamUnit, FxSlotParam};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::RenderPass;
use crate::{
    bridge::{DeckFxChange, DeckProtocol, FxCellChange, FxRackSnapshot, FxSlotAddress, RouteKnob},
    rt::{
        DeckMixerConfig, FxSlotStore,
        command::DeckPrograms,
        processor::StreamShape,
        test_effects::{Heard, Scaled, TRANSITION as N, feedback_delay, heard},
    },
    test_pools::pools,
};

const RATE: u32 = 44_100;
const BLOCK: usize = 512;
/// Frames of history the test echo holds.
const LINE: usize = 1024;

/// Its wet signal is its input late by its one stepped parameter, in frames;
/// it keeps the left input it hears.
struct Echo {
    parameters: [FxParamDescriptor; 1],
    line: Vec<[f32; 2]>,
    cursor: usize,
    delay: usize,
    quiet: usize,
    heard: Heard,
}

struct EchoConfig {
    delay: usize,
    heard: Heard,
}

impl Echo {
    fn boxed(delay: usize, heard: &Heard) -> Box<dyn DeckEffect> {
        crate::rt::test_effects::prepare(&EchoConfig {
            delay,
            heard: heard.clone(),
        })
    }
}

impl kithara_effects::FxSlot<crate::test_pools::TestPools> for EchoConfig {
    fn parameters(&self) -> Vec<FxSlotParam> {
        let frames = f64::from(u32::try_from(LINE - 1).expect("a test line fits u32"));
        let descriptor = FxParamDescriptor::checked(0.0..=frames, FxParamUnit::Frames, None)
            .expect("a stepped test domain");
        vec![
            FxSlotParam::checked(
                descriptor,
                self.delay.to_f64().expect("initial delay fits f64"),
            )
            .expect("initial delay fits stepped domain"),
        ]
    }

    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &crate::test_pools::Pools,
    ) -> Result<Box<dyn DeckEffect>, kithara_effects::FxPrepareError> {
        let frames = f64::from(u32::try_from(LINE - 1).expect("a test line fits u32"));
        Ok(Box::new(Echo {
            parameters: [
                FxParamDescriptor::checked(0.0..=frames, FxParamUnit::Frames, None)
                    .expect("a stepped test domain"),
            ],
            line: vec![[0.0; 2]; LINE],
            cursor: 0,
            delay: self.delay,
            quiet: LINE,
            heard: self.heard.clone(),
        }))
    }
}

impl DeckEffect for Echo {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, [left, right]: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        self.heard.lock().extend_from_slice(left);
        for frame in 0..left.len() {
            let input = [left[frame], right[frame]];
            self.line[self.cursor] = input;
            [wet_left[frame], wet_right[frame]] =
                self.line[(self.cursor + LINE - self.delay) % LINE];
            self.cursor = (self.cursor + 1) % LINE;
            self.quiet = if input == [0.0; 2] { self.quiet + 1 } else { 0 };
        }
    }

    fn reset(&mut self) {
        self.line.fill([0.0; 2]);
        self.quiet = LINE;
    }

    fn set(&mut self, change: FxParamChange) {
        self.delay = change.value.to_usize().expect("a stepped delay");
    }

    fn tail_exhausted(&self) -> bool {
        self.quiet >= LINE
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

fn rate() -> NonZeroU32 {
    NonZeroU32::new(RATE).expect("rate")
}

fn sine(frames: usize, step: f32) -> Vec<f32> {
    (0..frames)
        .map(|i| (f32::from(u16::try_from(i).expect("a test frame fits u16")) * step).sin())
        .collect()
}

fn pass(fx: Vec<Box<dyn DeckEffect>>) -> RenderPass {
    let rate = rate();
    let block = NonZeroU32::new(u32::try_from(BLOCK).expect("a block fits u32")).expect("block");
    let mut render = RenderPass::new(
        &pools(),
        StreamShape::new(block, rate),
        DeckMixerConfig::builder().eq_bands(0).build(),
    )
    .expect("deck chain");
    render.hold_fx(fx, rate);
    render
}

#[derive(Clone, Copy)]
enum TestChange {
    Route(DeckFxChange),
    Slot(FxCellChange),
}

fn route(value: f32) -> TestChange {
    TestChange::Route(DeckFxChange::Route {
        unit: 0,
        value: RouteKnob::checked(value).expect("a route"),
    })
}

fn delay_of(frames: usize) -> TestChange {
    TestChange::Slot(FxCellChange::new(
        FxSlotAddress::Rack(0),
        0,
        frames.to_f64().expect("a frame count"),
    ))
}

/// The left output of `render` playing `input` on both channels in blocks of
/// the sizes `blocks` cycles through, each of `changes` applied on its frame.
fn play(
    render: &mut RenderPass,
    input: &[f32],
    blocks: &[usize],
    changes: &[(usize, TestChange)],
) -> Vec<f32> {
    let params: Vec<Vec<FxParamDescriptor>> = (0..render.fx_units())
        .map(|u| {
            (0..)
                .map_while(|i| render.fx_param(u, i))
                .cloned()
                .collect()
        })
        .collect();
    let slot = |ds: &Vec<FxParamDescriptor>| {
        ds.iter()
            .map(|d| FxSlotParam::checked(d.clone(), *d.range().end()).expect("end"))
            .collect()
    };
    let rack = FxRackSnapshot::new(params.iter().map(slot), []);
    let mut store = FxSlotStore::new(&rack, 16);
    let ch = kithara_command::ChannelConfig::builder().targets(1).build();
    let sc = kithara_command::ScopedConfig::builder().scope(ch).build();
    let (mut sender, _inbox) = kithara_command::scoped_channel::<DeckProtocol, DeckProtocol>(sc);
    let scope = sender.open(1).expect("scope");
    let programs = DeckPrograms::new(scope, 0, params.iter().map(Vec::as_slice), BLOCK);
    let (mut left, mut right) = (input.to_vec(), input.to_vec());
    let mut sizes = blocks.iter().cycle();
    let mut pending = changes.iter().peekable();
    let mut start = 0;
    while start < input.len() {
        store.begin_block();
        let mut slot_changed = false;
        while let Some((_, change)) = pending.next_if(|(at, _)| *at <= start) {
            match change {
                TestChange::Route(change) => render.change_fx(change),
                TestChange::Slot(change) => {
                    let empty = Batch {
                        basis: Vec::new(),
                        commands: Vec::new(),
                    };
                    let seq = sender.send(When::Next, empty).expect("seq");
                    store.record_change(0, seq, *change);
                    slot_changed = true;
                }
            }
        }
        let mut end = (start + sizes.next().expect("a block size")).min(input.len());
        if let Some((at, _)) = pending.peek() {
            end = end.min(*at);
        }
        if slot_changed {
            render.sync_fx_slots(&store, &programs, 0);
        }
        render
            .run(&mut left[start..end], &mut right[start..end], None)
            .expect("a stereo chain");
        start = end;
    }
    left
}

/// The value a transition from `from` to `to` carries `k` frames after it
/// takes effect.
fn linear(from: f64, to: f64, k: usize) -> f64 {
    from + (to - from) * (k.min(N).to_f64().expect("k") / N.to_f64().expect("N"))
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|sample| sample.to_bits()).collect()
}

fn assert_near(actual: f32, expected: f64, what: &str) {
    assert!(
        (f64::from(actual) - expected).abs() <= 1e-5,
        "{what}: {actual} against {expected}"
    );
}

#[kithara::test]
fn slots_closed_since_built_pass_their_input_without_calling_the_effect() {
    let heard = heard();
    let mut render = pass(vec![Scaled::boxed(-1.0, &heard)]);
    let input = sine(2048, 0.01);
    let output = play(&mut render, &input, &[BLOCK], &[]);
    assert_eq!(bits(&output), bits(&input));
    assert!(
        heard.lock().is_empty(),
        "a closed slot with no tail calls no effect"
    );
    assert!(
        !render.has_tail() && !render.route_transition(None, BLOCK),
        "a closed slot with no tail keeps nothing rendering"
    );
}

#[kithara::test]
fn a_positive_route_is_the_insert_mix_and_a_negative_one_closes_to_bypass() {
    let heard = heard();
    let mut render = pass(vec![Scaled::boxed(-1.0, &heard)]);
    let input = vec![0.5; 4 * N];
    let output = play(
        &mut render,
        &input,
        &[BLOCK],
        &[(0, route(0.8)), (2 * N, route(-0.65))],
    );
    for sample in &output[N..2 * N] {
        assert_near(*sample, 0.5 * 0.2 - 0.5 * 0.8, "settled at 0.8");
    }
    assert!(
        output[3 * N..]
            .iter()
            .all(|s| s.to_bits() == 0.5_f32.to_bits()),
        "N frames after a negative route the slot passes its input bit for bit"
    );
    assert_eq!(
        heard.lock().len(),
        3 * N,
        "the effect runs until the closing transition ends, then no more"
    );
}

#[kithara::test]
fn a_route_moves_linearly_ignores_a_repeat_and_reverses_from_where_it_is() {
    let mut render = pass(vec![Scaled::boxed(-1.0, &heard())]);
    let input = vec![1.0; 250 + 2 * N];
    let changes = [(100, route(0.8)), (150, route(0.8)), (250, route(0.3))];
    let output = play(&mut render, &input, &[BLOCK], &changes);
    assert!(
        output[..100]
            .iter()
            .all(|s| s.to_bits() == 1.0_f32.to_bits())
    );
    let turned = linear(0.0, 0.8, 150);
    assert!(turned > 0.3, "the mix passed 0.3 before it turns");
    for (frame, sample) in output.iter().enumerate().skip(100) {
        let mix = if frame < 250 {
            linear(0.0, 0.8, frame - 99)
        } else {
            linear(turned, 0.3, frame - 249)
        };
        let gate = linear(0.0, 1.0, frame - 99);
        assert_near(*sample, 1.0 - mix - gate * mix, &format!("frame {frame}"));
    }
}

#[kithara::test]
fn a_rate_change_restarts_both_ramps_from_their_current_values() {
    const BEFORE: usize = 100;
    const NEW_N: usize = 241;
    let heard = heard();
    let mut render = pass(vec![Scaled::boxed(-1.0, &heard)]);
    play(&mut render, &[1.0; BEFORE], &[BEFORE], &[(0, route(0.8))]);

    render.update_sample_rate(NonZeroU32::new(48_001).expect("new rate"));
    let output = play(&mut render, &[1.0; NEW_N + 1], &[13, 64], &[]);
    let mix_before = linear(0.0, 0.8, BEFORE);
    let gate_before = linear(0.0, 1.0, BEFORE);
    let heard = heard.lock();
    for (offset, sample) in output.iter().enumerate() {
        let fraction = (offset + 1).min(NEW_N).to_f64().expect("frame")
            / NEW_N.to_f64().expect("new transition length");
        let mix = mix_before + (0.8 - mix_before) * fraction;
        let gate = gate_before + (1.0 - gate_before) * fraction;
        assert_near(heard[BEFORE + offset], gate, "gate");
        assert_near(*sample, 1.0 - mix - gate * mix, "mixed output");
    }
    assert!(heard[BEFORE + NEW_N - 2] < 1.0);
    assert_eq!(heard[BEFORE + NEW_N - 1], 1.0);
    assert!(output[NEW_N - 2] > output[NEW_N - 1]);
    assert_eq!(output[NEW_N - 1], (1.0 - 0.8_f32) - 0.8_f32);
}

#[kithara::test]
fn transitions_and_parameters_render_the_same_in_any_block_partition() {
    let take = |blocks: &[usize]| {
        let (heard, scaled) = (heard(), heard());
        let mut render = pass(vec![Echo::boxed(300, &heard), Scaled::boxed(0.5, &scaled)]);
        let input = sine(4096, 0.03);
        // Unit 1 still moves when unit 0 reopens just after its close ends.
        let changes = [
            (100, route(0.8)),
            (290, route(0.3)),
            (700, route(0.0)),
            (
                800,
                TestChange::Route(DeckFxChange::Route {
                    unit: 1,
                    value: RouteKnob::checked(0.5).expect("a route"),
                }),
            ),
            (900, delay_of(100)),
            (700 + N + 4, route(1.0)),
            (1300, route(-0.4)),
            (1400, route(1.0)),
        ];
        let output = play(&mut render, &input, blocks, &changes);
        let heard = [heard.lock().clone(), scaled.lock().clone()];
        (output, heard)
    };
    let (regular, heard) = take(&[BLOCK]);
    let (irregular, heard_irregular) = take(&[37, 1, 200, 64, 13, 511]);
    assert_eq!(bits(&regular), bits(&irregular), "the output");
    for (unit, (regular, irregular)) in heard.iter().zip(&heard_irregular).enumerate() {
        assert_eq!(
            bits(regular),
            bits(irregular),
            "what the effect on unit {unit} hears"
        );
    }
}

#[kithara::test]
fn a_delay_hears_the_linear_gate_and_reopening_plays_its_remaining_echo() {
    const DELAY: usize = 1000;
    const CLOSE: usize = 40;
    const OPEN: usize = 600;
    let mut render = pass(vec![feedback_delay(DELAY, 0.5)]);
    let input = vec![0.5; OPEN + DELAY];
    let output = play(
        &mut render,
        &input,
        &[BLOCK],
        &[(0, route(1.0)), (CLOSE, route(0.0)), (OPEN, route(1.0))],
    );
    let closing = linear(0.0, 1.0, CLOSE);
    let gated: Vec<f32> = (0..input.len())
        .map(|frame| {
            let gate = if frame < CLOSE {
                linear(0.0, 1.0, frame + 1)
            } else if frame < OPEN {
                linear(closing, 0.0, frame + 1 - CLOSE)
            } else {
                linear(0.0, 1.0, frame + 1 - OPEN)
            };
            (0.5 * gate).to_f32().expect("a gated sample")
        })
        .collect();
    let mut wet = [vec![0.0; gated.len()], vec![0.0; gated.len()]];
    let [wet_left, wet_right] = &mut wet;
    feedback_delay(DELAY, 0.5).process([&gated, &gated], [wet_left, wet_right]);
    assert!(
        wet_left[DELAY..DELAY + CLOSE]
            .iter()
            .any(|s| s.abs() > 1e-3),
        "the burst before closing echoes"
    );
    for frame in OPEN + N..input.len() {
        assert_near(
            output[frame],
            f64::from(wet_left[frame]),
            &format!("frame {frame}"),
        );
    }
}

#[kithara::test]
fn a_closed_tail_rings_on_audio_time_and_stops_calling_the_effect_once_spent() {
    let heard = heard();
    let mut render = pass(vec![Echo::boxed(300, &heard)]);
    play(&mut render, &[0.0; N], &[N], &[(0, route(1.0))]);
    let mut input = vec![0.0; 4 * LINE];
    input[0] = 1.0;
    let mut output = Vec::new();
    for start in (0..input.len()).step_by(64) {
        let changes = if start == 0 {
            vec![(10, route(0.0))]
        } else {
            Vec::new()
        };
        let live = render.has_tail();
        let before = heard.lock().len();
        output.extend(play(
            &mut render,
            &input[start..start + 64],
            &[64],
            &changes,
        ));
        if start == 0 {
            assert!(render.has_tail(), "the impulse starts a tail");
        } else {
            assert_eq!(
                heard.lock().len() > before,
                live,
                "a closed slot clocks only its live tail"
            );
            if start >= N + 10 {
                assert!(heard.lock()[before..].iter().all(|sample| *sample == 0.0));
            }
        }
    }
    assert!(!render.has_tail(), "the tail finishes");
    assert!(
        output.iter().all(|sample| *sample == 0.0),
        "the closed slot discards its echo"
    );
    let before = heard.lock().len();
    play(&mut render, &[0.0; 64], &[64], &[(0, route(0.5))]);
    assert!(
        heard.lock().len() > before,
        "opening calls the effect again"
    );
}

#[kithara::test]
fn a_parameter_changed_while_closed_applies_from_the_first_open_frame() {
    const OPEN: usize = 50;
    let mut render = pass(vec![Echo::boxed(300, &heard())]);
    let mut input = vec![0.0; 1024];
    input[OPEN] = 1.0;
    let output = play(
        &mut render,
        &input,
        &[BLOCK],
        &[(0, delay_of(100)), (OPEN, route(1.0))],
    );
    let steps = N.to_f32().expect("transition length");
    assert_eq!(
        output[OPEN + 100],
        (1.0 / steps) * (101.0 / steps),
        "the echo comes at the delay set while closed"
    );
    assert_eq!(output[OPEN + 300], 0.0, "none at the delay before it");
}
