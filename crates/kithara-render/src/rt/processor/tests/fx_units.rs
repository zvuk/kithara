use kithara_effects::{DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit};
use kithara_platform::sync::{Arc, Mutex};

use super::*;
use crate::{
    bridge::{
        CurveShape, DeckFxChange, DeckParameter, DeckProgram, DeckProtocol, FxMix, FxTarget,
        ParameterKnot,
    },
    mock::mixer_with_shape,
    rt::{DeckMixer, MixerInputs},
};

/// Its wet signal is its input `delay` frames late, scaled by its first
/// parameter; it records every sample rate it is tuned to.
struct Probe {
    parameters: Vec<FxParamDescriptor>,
    line: Vec<f32>,
    cursor: usize,
    gain: f32,
    rates: Arc<Mutex<Vec<u32>>>,
}

impl Probe {
    fn boxed(parameters: usize, delay: usize, rates: &Arc<Mutex<Vec<u32>>>) -> Box<dyn DeckEffect> {
        let descriptor =
            FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, Some(FxParamMapping::Linear))
                .expect("a finite test domain");
        Box::new(Self {
            parameters: vec![descriptor; parameters],
            line: vec![0.0; delay],
            cursor: 0,
            gain: 1.0,
            rates: Arc::clone(rates),
        })
    }
}

impl DeckEffect for Probe {
    fn process(&mut self, [left, right]: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        for frame in 0..left.len() {
            let late = self
                .line
                .get_mut(self.cursor)
                .map_or(left[frame], |slot| std::mem::replace(slot, left[frame]));
            self.cursor = (self.cursor + 1) % self.line.len().max(1);
            wet_left[frame] = late * self.gain;
            wet_right[frame] = (late + right[frame] - left[frame]) * self.gain;
        }
    }

    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn set(&mut self, change: FxParamChange) {
        if change.index == 0 {
            self.gain = change.value.to_f32().expect("a bounded gain");
        }
    }

    fn reset(&mut self) {
        self.line.fill(0.0);
        self.cursor = 0;
    }

    fn tail_exhausted(&self) -> bool {
        self.line.iter().all(|sample| *sample == 0.0)
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.rates.lock().push(sample_rate.get());
    }
}

fn rates() -> Arc<Mutex<Vec<u32>>> {
    Arc::new(Mutex::new(Vec::new()))
}

fn shape_at(hz: u32) -> StreamShape {
    StreamShape::new(
        NonZeroU32::new(512).expect("block"),
        NonZeroU32::new(hz).expect("rate"),
    )
}

/// Units `0..units` on and fully wet from the next frame.
fn open(units: usize) -> Vec<DeckPart> {
    (0..units)
        .flat_map(|unit| {
            [
                DeckPart::Fx(DeckFxChange::Power { unit, on: true }),
                DeckPart::Fx(DeckFxChange::Mix {
                    unit,
                    value: FxMix::MAX,
                }),
            ]
        })
        .collect()
}

#[kithara::test]
fn a_repeated_prepare_keeps_the_effects_and_assemble_retunes_them_once() {
    let config = DeckMixerConfig::default();
    let (mut sender, _inbox) = kithara_command::scoped_channel::<DeckProtocol, DeckProtocol>(
        kithara_command::ScopedConfig::builder()
            .scope(
                kithara_command::ChannelConfig::builder()
                    .targets(config.slots().get())
                    .build(),
            )
            .build(),
    );
    let scope = sender.open(config.slots().get()).expect("deck scope");
    let tuned = rates();
    let (_ends, inputs) = MixerInputs::new(
        scope,
        config,
        vec![Probe::boxed(1, 0, &tuned), Probe::boxed(4, 0, &tuned)],
    );
    let first =
        DeckMixer::<crate::mock::TestSessionInbox>::prepare(&inputs, shape_at(48_000), &pools())
            .expect("first preparation");
    drop(first);
    let prepared =
        DeckMixer::<crate::mock::TestSessionInbox>::prepare(&inputs, shape_at(96_000), &pools())
            .expect("repeated preparation");
    assert!(
        tuned.lock().is_empty(),
        "preparation leaves the effects alone"
    );
    let mixer = DeckMixer::<crate::mock::TestSessionInbox>::assemble(inputs, prepared);
    assert_eq!(
        mixer.deck.render.fx_units(),
        2,
        "both effects reach the deck"
    );
    assert_eq!(
        *tuned.lock(),
        [96_000, 96_000],
        "each is tuned to the stream once"
    );
}

#[kithara::test]
fn two_decks_built_with_the_same_effect_kind_keep_separate_instances() {
    const DELAY: usize = 64;
    const IMPULSE: usize = 2 * BLOCK;
    let deck = |impulse: bool| {
        let mut samples = vec![0.0; 8192];
        if impulse {
            samples[IMPULSE * 2..IMPULSE * 2 + 2].fill(1.0);
        }
        let (mut mixer, mut ends) = mixer_with_shape(
            DeckMixerConfig::default(),
            vec![Probe::boxed(0, DELAY, &rates())],
            64,
            shape(),
        );
        send(
            &mut ends,
            When::Next,
            vec![
                DeckPart::Attach {
                    item_id: kithara_events::TrackId::allocate(),
                    slot: A,
                    pcm: pcm_samples(1.0, &samples, false),
                    segment: SegmentId::FIRST,
                },
                DeckPart::Start {
                    slot: A,
                    fade: Fade::Crossfade(crate::mock::envelope(
                        CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5)
                            .expect("instant start"),
                    )),
                },
            ],
        );
        render(&mut mixer, 0);
        send(&mut ends, at(BLOCK), open(1));
        (mixer, ends)
    };
    let (mut fed, _fed_ends) = deck(true);
    let (mut silent, _silent_ends) = deck(false);
    let mut heard = Vec::new();
    for block in 1..4 {
        heard.extend(render(&mut fed, block * BLOCK));
        let other = render(&mut silent, block * BLOCK);
        assert!(
            other
                .iter()
                .all(|sample| sample.to_bits() == 0.0_f32.to_bits()),
            "block {block}: the silent deck's delay hears only its own silence"
        );
    }
    let impulse = heard
        .iter()
        .position(|sample| *sample != 0.0)
        .expect("the fed deck sounds its impulse");
    assert!(
        heard[impulse + 1..impulse + DELAY]
            .iter()
            .all(|sample| *sample == 0.0),
        "nothing sounds between the impulse and its echo"
    );
    assert!(
        heard[impulse + DELAY] != 0.0,
        "the fed deck's own delay echoes its impulse {DELAY} frames later"
    );
}

#[kithara::test]
fn units_with_one_and_four_parameters_take_changes_and_programs_on_each() {
    let (mut mixer, mut ends) = mixer_with_shape(
        DeckMixerConfig::default(),
        vec![Probe::boxed(1, 0, &rates()), Probe::boxed(4, 0, &rates())],
        64,
        shape(),
    );
    {
        let initial = ends.deck.snapshot.read();
        assert_eq!(initial.fx.len(), 2);
        assert_eq!(initial.fx[0].params.len(), 1);
        assert_eq!(initial.fx[1].params.len(), 4);
    }
    start_dc(&mut mixer, &mut ends, &[A]);
    let param = |unit, index| DeckParameter::Fx {
        unit,
        target: FxTarget::Param(index),
    };
    let manual = send(
        &mut ends,
        at(BLOCK),
        vec![DeckPart::Fx(DeckFxChange::Param {
            unit: 1,
            change: FxParamChange {
                index: 3,
                value: 1.5,
            },
        })],
    );
    let missing = send(
        &mut ends,
        at(BLOCK),
        vec![DeckPart::Fx(DeckFxChange::Param {
            unit: 0,
            change: FxParamChange {
                index: 1,
                value: 1.0,
            },
        })],
    );
    render(&mut mixer, BLOCK);
    let replies = receipts(&mut ends);
    assert_applied_at(outcome_of(&replies, manual), BLOCK);
    assert!(matches!(
        outcome_of(&replies, missing),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::RefusedFxParam { unit: 0 }))
    ));
    let epoch = ends.deck.snapshot.read().epoch.expect("live axis");
    let programs = [param(0, 0), param(1, 0), param(1, 3)]
        .into_iter()
        .map(|parameter| {
            let authority = ends
                .deck
                .snapshot
                .read()
                .parameter(parameter)
                .and_then(|field| field.authority());
            DeckPart::Program {
                epoch,
                authority,
                program: DeckProgram::new(
                    parameter,
                    vec![
                        ParameterKnot::new(frame_at(2 * BLOCK), 0.5, CurveShape::HOLD)
                            .expect("held knot"),
                    ],
                )
                .expect("a parameter program"),
            }
        })
        .collect();
    let programmed = send(&mut ends, at(2 * BLOCK), programs);
    render(&mut mixer, 2 * BLOCK);
    let replies = receipts(&mut ends);
    assert!(
        !matches!(outcome_of(&replies, programmed), Outcome::Rejected(_)),
        "every declared parameter takes a program"
    );
    let snapshot = ends.deck.snapshot.read();
    assert_eq!(snapshot.fx[0].params.len(), 1);
    assert_eq!(snapshot.fx[1].params.len(), 4);
    for (unit, index) in [(0, 0), (1, 0), (1, 3)] {
        let field = snapshot.parameter(param(unit, index)).expect("a record");
        assert_eq!(field.value(), Some(0.5), "unit {unit} parameter {index}");
        assert_eq!(field.program(), Some(programmed));
    }
    assert_eq!(snapshot.parameter(param(0, 1)), None, "unit 0 declares one");
    assert_eq!(
        snapshot
            .parameter(param(1, 1))
            .and_then(|field| field.value()),
        None
    );
}
