#![cfg(not(target_arch = "wasm32"))]
//! The shared SEND of an FX slot as the session output hears it.

use std::{
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use kithara::{
    command::When,
    effects::{
        DeckEffect, FxParamChange, FxParamDescriptor, Switch,
        glue_compressor::GlueCompressorConfig,
        graphic_eq::{BANDS, BandLevelReader, GraphicEqConfig, band_levels},
        saturator::SaturatorConfig,
        sub_mono::SubMonoConfig,
    },
    host::{
        DEFAULT_MAX_SAMPLE_RATE, FxRackSnapshot, FxSlotParamSnapshot, Host, HostConfig,
        HostSettings, RealtimeOutput, Tap, production_master_fx,
    },
    output::{LiveOutput, OutputGroup},
    platform::time::{Duration, WallInstant},
    play::{
        DeckFxChange, FxSlotAddress::Master, FxSlotChange, PlayError, PlayWorker, PlayWorkerConfig,
        ResourcePrep, RouteKnob, SessionDuckingMode,
    },
    queue::{Queue, QueueConfig, QueueControl, Transition},
    signal::AudioSpec,
};
use kithara_integration_tests::{
    bufpool_ext::TestPools,
    offline::{
        OfflinePlayer, OfflinePlayerOptions, ROOMY_CAPACITY, append_source_loaded, asset_source,
        fx_slot, host::FxSlot, load_source, play_source, render_blocks,
    },
};
use kithara_test_fixtures::assets;
use kithara_test_utils::{bufpool::pools, off_thread::OffThread};

use crate::deck_fx::route_to;

const SAMPLE_RATE: u32 = 44_100;
/// The level of the constant the decks play.
const LEVEL: f32 = 0.2;

/// Its wet signal is its input `line.len()` frames late; its tail is spent
/// once it has heard that many silent frames.
struct Late {
    line: Vec<f32>,
    cursor: usize,
    quiet: usize,
}

impl Late {
    fn slot(delay: usize) -> FxSlot {
        fx_slot(move || {
            Box::new(Self {
                line: vec![0.0; delay],
                cursor: 0,
                quiet: delay,
            })
        })
    }
}

impl DeckEffect for Late {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, [left, _]: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        for frame in 0..left.len() {
            let late = std::mem::replace(&mut self.line[self.cursor], left[frame]);
            self.cursor = (self.cursor + 1) % self.line.len();
            self.quiet = if left[frame] == 0.0 {
                self.quiet + 1
            } else {
                0
            };
            (wet_left[frame], wet_right[frame]) = (late, late);
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.quiet >= self.line.len()
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// Its wet signal is its input times eight.
struct Loud;

impl DeckEffect for Loud {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for (input, wet) in input.into_iter().zip(wet) {
            for (sample, out) in input.iter().zip(wet) {
                *out = 8.0 * sample;
            }
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// One frame of count, exact in an `f32` far beyond any take.
const TICK: f32 = 1.0 / 65_536.0;

/// Left wet output counts processed frames to expose resets, drops, or extra
/// instances in its slope. Right wet output echoes the left input.
#[derive(Default)]
struct Clock(f32);

impl DeckEffect for Clock {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, [input, _]: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        for ((left, right), heard) in wet_left.iter_mut().zip(wet_right).zip(input) {
            self.0 += TICK;
            (*left, *right) = (self.0, *heard);
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// A deck blocking on underrun with `rack` that plays the constant.
async fn constant_deck(rack: Vec<FxSlot>) -> OfflinePlayer {
    ducked_deck(rack, SessionDuckingMode::default()).await
}

/// A constant deck with `rack` on a session ducked by `ducking`.
async fn ducked_deck(rack: Vec<FxSlot>, ducking: SessionDuckingMode) -> OfflinePlayer {
    mastered_deck(rack, Vec::new(), ducking).await
}

/// A constant deck with `rack` on a session that passes its mix through
/// `master` ahead of `ducking`.
async fn mastered_deck(
    rack: Vec<FxSlot>,
    master: Vec<FxSlot>,
    ducking: SessionDuckingMode,
) -> OfflinePlayer {
    play_source(
        session(rack, master, None, ducking).await,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()).into(),
    )
    .await
}

/// A session blocking on underrun with `rack` and `master`, ducked by `ducking`.
/// `levels` reads the band levels of its master EQ.
async fn session(
    rack: Vec<FxSlot>,
    master: Vec<FxSlot>,
    levels: Option<BandLevelReader>,
    ducking: SessionDuckingMode,
) -> OfflinePlayer {
    let settings = HostSettings::builder()
        .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate"))
        .ducking(ducking)
        .build();
    OfflinePlayer::with_options(
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .build(),
        HostConfig::offline(pools())
            .fx_rack(rack)
            .master_fx(master)
            .maybe_master_band_levels(levels)
            .settings(settings)
            .build(),
    )
    .await
}

async fn set_fx(harness: &OfflinePlayer, changes: Vec<DeckFxChange>) {
    harness
        .with_queue(move |queue| queue.fx(When::Next, changes))
        .await
        .expect("the deck takes the FX batch");
}

/// The left channel of an interleaved take.
fn left(take: &[f32]) -> Vec<f32> {
    take.iter().step_by(2).copied().collect()
}

/// The right channel of an interleaved take.
fn right(take: &[f32]) -> Vec<f32> {
    take.iter().skip(1).step_by(2).copied().collect()
}

/// After closing a deck fader, its main output stops while its delay return
/// continues in master. Once the delay drains, master turns silent.
#[kithara::test(tokio, platform = all)]
async fn the_send_tail_sounds_in_the_master_after_the_deck_fader_closes() {
    let dry = closed_take(RouteKnob::DEFAULT, SessionDuckingMode::default()).await;
    let sent = closed_take(RouteKnob::MIN, SessionDuckingMode::default()).await;
    // A fader settles well inside a delay: from then the dry deck is silent.
    let settled = DELAY / 2;
    assert!(
        dry[settled..].iter().all(|sample| *sample == 0.0),
        "the closed fader silences the deck"
    );
    assert!(
        sent[settled..DELAY - 512]
            .iter()
            .all(|sample| (sample - LEVEL).abs() <= 1e-4),
        "the delay returns what the deck sent before its fader closed"
    );
    assert!(
        sent[DELAY + settled..].iter().all(|sample| *sample == 0.0),
        "the return ends once the send has nothing left"
    );
}

/// The master gain scales the return: a ducked session hears the tail of a
/// closed deck by the same share as an open one.
#[kithara::test(tokio, platform = all)]
async fn the_master_gain_scales_the_send_return() {
    let open = closed_take(RouteKnob::MIN, SessionDuckingMode::default()).await;
    let ducked = closed_take(RouteKnob::MIN, SessionDuckingMode::Hard).await;
    let window = DELAY / 2..DELAY - 512;
    let share = ducked[window.start] / open[window.start];
    assert!(
        share > 0.0 && share < 0.5,
        "the ducked master lowers the return, kept {share}"
    );
    for frame in window {
        assert!(
            (ducked[frame] - share * open[frame]).abs() <= 1e-5,
            "frame {frame}: the return is scaled by the master gain alone"
        );
    }
}

/// Blocks of a master chain take.
const MASTERED_BLOCKS: usize = 32;

/// Enabled production chain with full Glue runs Sub, Glue, Drive and EQ
/// before hard ducking. Full Glue compresses the sine deck, constant deck, and
/// return. One batch recalls the EQ curve and keeps it on; the session
/// confirms it and reads ten band peaks. When off, master tap matches no
/// chain bit for bit and reads no band levels.
#[kithara::test(tokio, platform = all)]
async fn the_master_chain_processes_the_mix_ahead_of_ducking() {
    let (absent, ..) = mastered_take(Vec::new(), None, SessionDuckingMode::Off, &[]).await;
    let (writer, reader) = band_levels();
    let production = production_master_fx(Some(writer));
    let (off, _, levels) =
        mastered_take(production, Some(reader), SessionDuckingMode::Off, &[]).await;
    let bits = |take: &[f32]| take.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
    assert_eq!(bits(&absent), bits(&off));
    assert_eq!(levels, None, "the EQ is off");
    assert!(absent.iter().all(|s| s.abs() < 0.98));
    let switches: Vec<_> = [(1, 0), (0, 1), (1, 1), (2, 1), (3, 11)]
        .map(|(slot, index)| FxSlotChange::new(Master(slot), index, 1.0))
        .into();
    let curve = [-6.0, 6.0, 4.0, 2.0, 0.0, -2.0, -4.0, -2.0, 0.0, 2.0, 4.0];
    let recall = curve.iter().enumerate();
    let recall: Vec<_> = recall
        .map(|(index, gain)| FxSlotChange::new(Master(3), index, *gain))
        .collect();
    let hard = SessionDuckingMode::Hard;
    let (writer, reader) = band_levels();
    let production = production_master_fx(Some(writer));
    let batches = [switches.clone(), recall.clone()];
    let (on, fx, levels) = mastered_take(production, Some(reader), hard, &batches).await;
    let eq = fx.slot(Master(3)).expect("the EQ slot").params();
    let confirmed: Vec<_> = eq.iter().map(FxSlotParamSnapshot::value).collect();
    assert_eq!(confirmed, [&curve[..], &[1.0]].concat(), "recalled and on");
    assert!(levels.is_some_and(|peaks| peaks.iter().all(|peak| *peak > 0.0)));
    let edits = [switches, recall].concat();
    let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
    let reference: [FxSlot; 4] = [
        Arc::new(Switch::new(SubMonoConfig::default())),
        Arc::new(Switch::new(GlueCompressorConfig::default())),
        Arc::new(Switch::new(SaturatorConfig::default())),
        Arc::new(Switch::new(GraphicEqConfig::default())),
    ];
    let through = |planes: [Vec<f32>; 2]| {
        let chain = reference.iter().enumerate();
        chain.fold(planes, |[l, r], (slot, definition)| {
            let mut processor = definition.prepare(rate, DEFAULT_MAX_SAMPLE_RATE, &pools());
            let processor = processor.as_mut().expect("prepared");
            for edit in edits.iter().filter(|edit| edit.slot == Master(slot)) {
                processor.set(edit.change);
            }
            let mut out = [vec![0.0; l.len()], vec![0.0; r.len()]];
            let [out_l, out_r] = &mut out;
            processor.process([&l, &r], [out_l, out_r]);
            out
        })
    };
    let gain = hard.volume().amp();
    let duck = |planes: [Vec<f32>; 2]| planes.map(|p| p.iter().map(|s| gain * s).collect());
    let mix = [left(&absent), right(&absent)];
    let moved = through(duck(mix.clone()));
    let expected: [Vec<f32>; 2] = duck(through(mix));
    let mut gap = 0.0_f32;
    for (ch, take) in [left(&on), right(&on)].into_iter().enumerate() {
        for (frame, sample) in take.iter().enumerate() {
            let want = expected[ch][frame];
            assert!((sample - want).abs() <= 1e-5, "ch {ch} frame {frame}");
            gap = gap.max((want - moved[ch][frame]).abs());
        }
    }
    assert!(gap > 1e-4, "ducking first would miss by only {gap}");
}

/// Master tap of a sine deck and constant deck sending half to [`Late`].
/// Runs through `master` before `ducking`, after each batch of `edits`.
/// Also returns the confirmed FX values and the band levels `levels` reads.
async fn mastered_take(
    master: Vec<FxSlot>,
    levels: Option<BandLevelReader>,
    ducking: SessionDuckingMode,
    edits: &[Vec<FxSlotChange>],
) -> (Vec<f32>, FxRackSnapshot, Option<[f32; BANDS]>) {
    let harness = load_source(
        session(vec![Late::slot(64)], master, levels, ducking).await,
        asset_source(&assets::metronome_sine_wav_half()).into(),
    )
    .await;
    let (owned, other) = second_deck(&harness).await;
    let half = route_to(0, RouteKnob::checked(-0.5).expect("a send"));
    let sent = harness
        .run(&other, |queue| queue.fx(When::Next, half))
        .await;
    sent.expect("the constant deck sends");
    for batch in edits {
        let edited = harness.host().fx(When::Next, batch.clone()).await;
        edited.expect("edited");
    }
    let tap = harness.host().attach_tap(Tap::Master, ROOMY_CAPACITY).await;
    let mut tap = tap.expect("master tap");
    let _ = render_blocks(&harness, MASTERED_BLOCKS).await;
    let take = tap.drain();
    assert_eq!(harness.metrics().underruns(), 0);
    let fx = harness.host().fx_snapshot().await;
    let levels = harness.host().take_master_band_levels().await;
    drop(owned);
    harness.close().await;
    (take, fx, levels)
}

/// The frames a [`Late`] slot holds back.
const DELAY: usize = 8192;

/// Left output of a constant deck sending at `route` to [`Late`].
/// Session uses `ducking`; capture starts when its fader closes.
async fn closed_take(route: RouteKnob, ducking: SessionDuckingMode) -> Vec<f32> {
    let harness = ducked_deck(vec![Late::slot(DELAY)], ducking).await;
    set_fx(&harness, route_to(0, route)).await;
    let _ = render_blocks(&harness, 2 * DELAY / 512).await;
    harness.set_volume(0.0).await.expect("the fader closes");
    let closed = left(&render_blocks(&harness, 2 * DELAY / 512).await);
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    closed
}

/// The return joins the mix before the limiter: a loud return is held under
/// its ceiling.
#[kithara::test(tokio, platform = all)]
async fn the_limiter_holds_the_send_return_under_its_ceiling() {
    let harness = constant_deck(vec![fx_slot(|| Box::new(Loud))]).await;
    set_fx(&harness, route_to(0, RouteKnob::MIN)).await;
    let take = render_blocks(&harness, 64).await;
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    let tail = &take[take.len() / 2..];
    assert!(
        tail.iter().all(|sample| sample.abs() <= 0.98),
        "the limiter holds the master under its ceiling"
    );
    assert!(
        tail.iter().all(|sample| sample.abs() > 2.0 * LEVEL),
        "the loud return reaches the master"
    );
}

/// A second deck on the harness's session, playing the constant.
async fn second_deck(
    harness: &OfflinePlayer,
) -> (
    kithara::host::HostOwned<Queue<TestPools>>,
    QueueControl<TestPools>,
) {
    let owned = harness
        .insert(Queue::new(
            QueueConfig::builder()
                .prep(harness.resource_prep().clone())
                .build(),
        ))
        .await;
    let control = owned.control().clone();
    let id = append_source_loaded(
        harness,
        &control,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()),
    )
    .await;
    harness
        .run(&control, move |queue| {
            queue
                .select(id, Transition::None)
                .expect("select the constant");
            queue.play();
        })
        .await;
    (owned, control)
}

/// Two decks feed one shared send. Disabling one send leaves the shared effect
/// active and unreset. Its count keeps ticking once per frame.
#[kithara::test(tokio, platform = all)]
async fn one_deck_leaving_the_shared_send_keeps_it_running_for_the_other() {
    let harness = constant_deck(vec![fx_slot(|| Box::<Clock>::default())]).await;
    let (owned, other) = second_deck(&harness).await;
    set_fx(&harness, route_to(0, RouteKnob::MIN)).await;
    harness
        .run(&other, |queue| {
            queue.fx(
                When::Next,
                route_to(0, RouteKnob::checked(-0.5).expect("a send")),
            )
        })
        .await
        .expect("the second deck sends");
    let _ = render_blocks(&harness, 8).await;
    let both = render_blocks(&harness, 4).await;
    set_fx(&harness, route_to(0, RouteKnob::DEFAULT)).await;
    let after = render_blocks(&harness, 8).await;
    assert_eq!(harness.metrics().underruns(), 0);
    drop(owned);
    harness.close().await;
    // The right channel is the two decks' mains plus what the send hears.
    let heard = |take: &[f32]| right(take).into_iter().map(|sample| sample - 2.0 * LEVEL);
    assert!(
        heard(&both).all(|sample| (sample - 1.5 * LEVEL).abs() <= 1e-4),
        "the send hears both decks summed"
    );
    assert!(
        heard(&after)
            .skip(512)
            .all(|sample| (sample - 0.5 * LEVEL).abs() <= 1e-4),
        "the send goes on hearing the deck that stayed"
    );
    let take = left(&after);
    for (frame, pair) in take.windows(2).enumerate() {
        let slope = pair[1] - pair[0];
        assert!(
            (slope - TICK).abs() <= TICK / 8.0,
            "frame {frame}: the shared count moves {slope} against one tick"
        );
    }
}

/// Its wet signal is a level it holds for the frames it was given, whatever it
/// hears; its tail is spent once they have run.
struct Ring(usize);

/// The level a [`Ring`] holds.
const RING: f32 = 0.25;

impl DeckEffect for Ring {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, _: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        for (left, right) in wet_left.iter_mut().zip(wet_right) {
            let level = if self.0 == 0 { 0.0 } else { RING };
            self.0 = self.0.saturating_sub(1);
            (*left, *right) = (level, level);
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.0 == 0
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// Counts the frames it plays at the level a [`Ring`] holds.
struct Ringing(Arc<AtomicUsize>);

impl LiveOutput for Ringing {
    fn reconfigure(&mut self, _: AudioSpec) {}

    fn write_stereo(&mut self, _: usize, left: &[f32], _: &[f32]) {
        let ringing = left
            .iter()
            .filter(|sample| (*sample - RING).abs() <= 1e-3)
            .count();
        self.0.fetch_add(ringing, Ordering::SeqCst);
    }
}

/// Closing the last deck does not stop the output while a shared send still
/// holds a tail: a device keeps playing it out.
#[kithara::test(native, tokio)]
async fn the_shared_send_rings_out_after_the_last_deck_leaves() {
    const HELD: usize = 16_384;
    let ringing = Arc::new(AtomicUsize::new(0));
    let heard = Arc::clone(&ringing);
    let host = OffThread::spawn("send-ring-out", move || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::<TestPools>::new(
            HostConfig::builder(worker.pools().clone())
                .output(RealtimeOutput::Null)
                .fx_rack(vec![fx_slot(|| Box::new(Ring(HELD)))])
                .build(),
        )?;
        let mut outputs = OutputGroup::new();
        outputs.push(Ringing(heard));
        host.attach_outputs(Tap::Output, outputs)?;
        let deck = host.insert(Queue::new(
            QueueConfig::builder()
                .prep(ResourcePrep::builder().worker(worker).build())
                .build(),
        ))?;
        host.remove(&deck)?;
        Ok::<_, PlayError>(host)
    })
    .await
    .expect("a null realtime host takes and hands back the deck");
    let started = WallInstant::now();
    // The limiter's lookahead holds back the first frames of the ring.
    while ringing.load(Ordering::SeqCst) < HELD / 2 {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the output plays the send out once the last deck has left, heard {}",
            ringing.load(Ordering::SeqCst)
        );
        kithara::platform::time::sleep(Duration::from_millis(5)).await;
    }
    host.close().await;
}

mod slot_params_and_production_rack {
    use std::num::NonZeroUsize;

    use kithara::{
        effects::{
            FxParamMapping, FxParamUnit, FxPrepareError, FxSlotParam,
            chorus::{BaseDelay, ChorusConfig, Depth},
        },
        host::{DeckControl, HostOwned, MetronomeConfig, production_fx_rack},
        platform::tokio::sync::mpsc::{UnboundedSender, unbounded_channel},
        play::{
            CurveShape, DeckParameter, DeckPass, DeckProgram, FxSlotAddress::Rack, FxSlotRefusal,
            FxTarget, HostedDeck, Outbox, ParameterKnot, TrackReceipt,
        },
        render::{
            bridge::{DeckPart, Returned},
            rt::DeckMixerConfig,
        },
        signal::SessionFrame,
        warp::WarpConfig,
    };
    use kithara_integration_tests::offline::{OfflineHostHarness, fx_slot_with_params};
    use kithara_test_utils::bufpool::pools_with_budget;
    use num_traits::ToPrimitive as _;

    use super::*;

    const PARAM_0: DeckParameter = DeckParameter::Fx {
        unit: 0,
        target: FxTarget::Param(0),
    };

    struct SlotScale([FxParamDescriptor; 2], f64);

    impl SlotScale {
        fn slot(gain: f64) -> FxSlot {
            let m = Some(FxParamMapping::Linear);
            let lin = FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, m).expect("l");
            let step = FxParamDescriptor::checked(0.0..=3.0, FxParamUnit::Frames, None).expect("s");
            let p0 = FxSlotParam::checked(lin.clone(), gain).expect("g");
            let p1 = FxSlotParam::checked(step.clone(), 1.0).expect("m");
            let ps = [lin, step];
            fx_slot_with_params(vec![p0, p1], move || Box::new(Self(ps.clone(), gain)))
        }
    }

    impl DeckEffect for SlotScale {
        fn parameters(&self) -> &[FxParamDescriptor] {
            &self.0
        }

        fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
            for (src, dst) in input.into_iter().zip(wet) {
                for (sample, out) in src.iter().zip(dst) {
                    *out = (f64::from(*sample) * self.1).to_f32().expect("f32");
                }
            }
        }

        fn set(&mut self, c: FxParamChange) {
            if c.index == 0 {
                self.1 = c.value;
            }
        }

        fn tail_exhausted(&self) -> bool {
            true
        }

        fn update_sample_rate(&mut self, _: NonZeroU32) {}
    }

    struct ProgramReceiptDeck(Queue<TestPools>, UnboundedSender<DeckParameter>);

    impl DeckControl for ProgramReceiptDeck {
        type Control = QueueControl<TestPools>;

        fn control(&self) -> Self::Control {
            self.0.control()
        }
    }

    impl HostedDeck<TestPools> for ProgramReceiptDeck {
        fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
            if let TrackReceipt::Deck { batch, .. } = &receipt {
                for part in &batch.commands {
                    if let DeckPart::Returned(Returned::Program(p)) = part {
                        let _ = self.1.send(p.parameter());
                    }
                }
            }
            self.0.settle(receipt, pass, out);
        }

        delegate::delegate! {
            to self.0 {
                fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);
                fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>);
                fn wants_output(&self) -> bool;
                fn worker(&self) -> Option<&PlayWorker<TestPools>>;
                fn mixer_config(&self) -> DeckMixerConfig;
                fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
                fn hold(&mut self, waker: std::task::Waker);
                fn release(&mut self);
            }
        }
    }

    fn frame_after(h: &OfflinePlayer, d: u64) -> SessionFrame {
        SessionFrame::new(i64::try_from(h.host().position() + d).expect("frame"))
    }

    fn assert_level(samples: &[f32], factor: f32) {
        assert!(samples.iter().all(|s| (*s - factor * LEVEL).abs() <= 1e-4));
    }

    async fn set_slot(h: &OfflinePlayer, at: When<SessionFrame>, v: f64) {
        let b = vec![FxSlotChange::new(Rack(0), 0, v)];
        h.host().fx(at, b).await.expect("fx");
    }

    async fn scale_player(gain: f64, block: u32) -> OfflinePlayer {
        let b = NonZeroU32::new(block).expect("b");
        let q = NonZeroUsize::try_from(b).expect("q");
        let warp = WarpConfig::builder().render_quantum_frames(q).build();
        let ob = OfflinePlayerOptions::builder().block_on_underrun(true);
        let opts = ob.output_block_frames(b).warp(warp).build();
        let src = asset_source(&assets::fixed_constant_wav_cd_fifth_1323000());
        let p = OfflinePlayer::with_fx_rack(vec![SlotScale::slot(gain)], opts, SAMPLE_RATE).await;
        play_source(p, src.into()).await
    }

    async fn pair_player(b: u32) -> (OfflinePlayer, HostOwned<Queue<TestPools>>) {
        let h = scale_player(0.5, b).await;
        let (owned, c) = second_deck(&h).await;
        set_fx(&h, route_to(0, RouteKnob::MIN)).await;
        let open = route_to(0, RouteKnob::MAX);
        h.run(&c, move |q| q.fx(When::Next, open)).await.expect("o");
        let _ = h.render(1024).await;
        (h, owned)
    }

    #[kithara::test(tokio, platform = all)]
    async fn slot_parameter_updates_send_and_inserts_on_one_frame_in_any_partition() {
        let mut results = [Vec::new(), Vec::new()];
        for (dst, step) in results.iter_mut().zip([64, 13]) {
            let (h, other) = pair_player(64).await;
            set_slot(&h, When::At(frame_after(&h, 173)), 1.5).await;
            for n in (0..512).step_by(step).map(|i| step.min(512 - i)) {
                dst.extend(h.render(n).await);
            }
            let snap = h.host().fx_snapshot().await;
            let p = snap.parameter(Rack(0), 0).expect("p");
            assert!(p.value() == 1.5 && p.authority().is_some());
            drop(other);
            h.close().await;
        }
        let [reg, prm] = &results;
        assert!(reg.iter().zip(prm).all(|(a, b)| a.to_bits() == b.to_bits()));
        let mono = left(reg);
        assert_level(&mono[..173], 2.0);
        assert_level(&mono[173..300], 4.0);
    }

    #[kithara::test(tokio, platform = all)]
    async fn rejected_slot_parameter_changes_apply_nowhere() {
        let r = vec![SlotScale::slot(0.5)];
        let cfg = HostConfig::offline(pools()).fx_rack(r).build();
        let u = OfflineHostHarness::new(cfg).await.expect("u");
        let ok = FxSlotChange::new(Rack(0), 0, 1.5);
        let res = u.fx(When::At(SessionFrame::new(10)), vec![ok]).await;
        assert!(matches!(res, Err(PlayError::Untimed)));
        assert_eq!(u.fx_snapshot().await.value(Rack(0), 0), Some(0.5));
        u.close().await;
        let (h, other_owned) = pair_player(512).await;
        let host = h.host();
        for (s, i, v) in [(1, 0, 1.0), (0, 2, 1.0), (0, 0, 2.5), (0, 1, 1.5)] {
            let res = host
                .fx(When::Next, vec![ok, FxSlotChange::new(Rack(s), i, v)])
                .await;
            assert!(matches!(res, Err(PlayError::FxSlot(_))));
        }
        let late = host.fx(When::At(SessionFrame::new(0)), vec![ok]).await;
        assert!(matches!(late, Err(PlayError::Late)));
        let inside_lead = host.fx(When::At(frame_after(&h, 511)), vec![ok]).await;
        assert!(matches!(inside_lead, Err(PlayError::Late)));
        assert_eq!(host.fx_snapshot().await.value(Rack(0), 0), Some(0.5));
        set_slot(&h, When::At(frame_after(&h, 512)), 1.5).await;
        host.invalidate_audio_route("cancel").await.expect("r");
        assert_level(&left(&h.render(1024).await)[512..], 2.0);
        assert_eq!(host.fx_snapshot().await.value(Rack(0), 0), Some(0.5));
        drop(other_owned);
        h.close().await;
    }

    #[kithara::test(tokio, platform = all)]
    async fn slot_values_seed_closed_and_later_decks_while_programs_override_until_takeover() {
        let h = scale_player(0.25, 64).await;
        set_slot(&h, When::Next, 0.5).await;
        let _ = h.render(128).await;
        let p0 = h.deck_snapshot().parameter(PARAM_0).expect("p");
        assert_eq!(p0.value(), Some(0.5));
        set_fx(&h, route_to(0, RouteKnob::MAX)).await;
        let opened = left(&h.render(512).await);
        assert!(opened.iter().all(|s| *s >= 0.5 * LEVEL - 1e-4));
        assert_level(&opened[511..], 0.5);
        set_fx(&h, route_to(0, RouteKnob::MIN)).await;
        let (tx, mut receipts) = unbounded_channel();
        let prep = h.resource_prep().clone();
        let obs = ProgramReceiptDeck(Queue::new(QueueConfig::builder().prep(prep).build()), tx);
        let (auto_owned, auto_snap) = h.host().insert_observed(obs).await.expect("auto");
        let ap = || auto_snap.lock().parameter(PARAM_0).expect("p");
        let auto_c = auto_owned.control().clone();
        let src = asset_source(&assets::fixed_constant_wav_cd_fifth_1323000());
        let id = append_source_loaded(&h, &auto_c, src).await;
        h.run(&auto_c, move |q| {
            q.select(id, Transition::None).expect("s");
            q.fx(When::Next, route_to(0, RouteKnob::MAX)).expect("o");
            q.play();
        })
        .await;
        let (manual_owned, manual_c) = second_deck(&h).await;
        let open = route_to(0, RouteKnob::MAX);
        let mr = h.run(&manual_c, move |q| q.fx(When::Next, open)).await;
        mr.expect("o");
        let _ = h.render(512).await;
        assert_eq!(ap().value(), Some(0.5));
        let s = frame_after(&h, 64);
        let e = SessionFrame::new(i64::from(s) + 4_096);
        let k0 = ParameterKnot::new(s, 1.5, CurveShape::LINEAR).expect("s");
        let k1 = ParameterKnot::new(e, 1.5, CurveShape::HOLD).expect("e");
        let progs = vec![DeckProgram::new(PARAM_0, vec![k0, k1]).expect("program")];
        let pr = h.run(&auto_c, move |q| q.deck_programs(progs)).await;
        pr.expect("p");
        assert_level(&left(&h.render(256).await)[128..], 3.5);
        assert_eq!(h.host().fx_snapshot().await.value(Rack(0), 0), Some(0.5));
        assert!(ap().program().is_some() && receipts.try_recv().is_err());
        set_slot(&h, When::At(frame_after(&h, 101)), 0.25).await;
        let after = left(&h.render(256).await);
        assert_level(&after[100..101], 3.5);
        assert_level(&after[101..], 1.75);
        assert_eq!(receipts.try_recv().ok(), Some(PARAM_0));
        let rs = h.host().fx_snapshot().await;
        let (root_auth, dp) = (rs.parameter(Rack(0), 0).expect("s").authority(), ap());
        assert!(root_auth.is_some() && dp.program().is_none());
        assert_eq!((dp.value(), dp.authority()), (Some(0.25), root_auth));
        drop((manual_owned, auto_owned));
        h.close().await;
    }

    /// One batch edits the same local index on both targets under separate
    /// addresses. A master slot unique to the rack changes neither target.
    #[kithara::test(tokio, platform = all)]
    async fn one_batch_addresses_rack_and_master_slots_apart() {
        let rack = vec![SlotScale::slot(0.5), SlotScale::slot(0.5)];
        let h = mastered_deck(rack, vec![SlotScale::slot(1.0)], SessionDuckingMode::Off).await;
        set_fx(&h, route_to(0, RouteKnob::MAX)).await;
        let _ = h.render(1024).await;
        let both = vec![
            FxSlotChange::new(Rack(0), 0, 1.5),
            FxSlotChange::new(Master(0), 0, 0.25),
        ];
        let at = When::At(frame_after(&h, 600));
        h.host()
            .fx(at, both)
            .await
            .expect("one batch for both targets");
        let edited = left(&h.render(1024).await);
        assert_level(&edited[..600], 0.5);
        assert_level(&edited[600..], 0.375);
        let deck = h
            .deck_snapshot()
            .parameter(PARAM_0)
            .expect("deck parameter");
        assert_eq!(
            deck.value(),
            Some(1.5),
            "the deck reads the rack value alone"
        );
        let missing = vec![
            FxSlotChange::new(Rack(0), 0, 1.0),
            FxSlotChange::new(Master(1), 0, 1.0),
        ];
        assert!(matches!(
            h.host().fx(When::Next, missing).await,
            Err(PlayError::FxSlot(FxSlotRefusal::MissingSlot {
                slot: Master(1)
            }))
        ));
        assert_level(&left(&h.render(1024).await), 0.375);
        let snapshot = h.host().fx_snapshot().await;
        for (slot, value) in [(Rack(0), 1.5), (Master(0), 0.25)] {
            let parameter = snapshot.parameter(slot, 0).expect("published");
            assert!(parameter.value() == value && parameter.authority().is_some());
        }
        h.close().await;
    }

    #[kithara::test(tokio, platform = all)]
    async fn mismatched_slot_declarations_fail_rack_preparation() {
        let m = Some(FxParamMapping::Linear);
        let d2 = FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, m).expect("d2");
        let d4 = FxParamDescriptor::checked(0.0..=4.0, FxParamUnit::Ratio, m).expect("d4");
        let step = FxParamDescriptor::checked(0.0..=3.0, FxParamUnit::Frames, None).expect("s");
        let count_bad = fx_slot_with_params(
            vec![FxSlotParam::checked(d2.clone(), 1.0).expect("p")],
            || Box::new(Loud),
        );
        let ps = [d2, step.clone()];
        let domain_bad = fx_slot_with_params(
            vec![
                FxSlotParam::checked(d4, 1.0).expect("wrong"),
                FxSlotParam::checked(step, 1.0).expect("step"),
            ],
            move || Box::new(SlotScale(ps.clone(), 1.0)),
        );
        let cases = [
            (vec![count_bad], 0),
            (vec![fx_slot(|| Box::new(Loud)), domain_bad], 1),
        ];
        for (rack, want_slot) in cases {
            let cfg = HostConfig::offline(pools()).fx_rack(rack).build();
            let host = OfflineHostHarness::new(cfg).await.expect("host");
            let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
            let prep = ResourcePrep::builder().worker(worker).build();
            let deck = Queue::new(QueueConfig::builder().prep(prep).build());
            assert!(matches!(
                host.insert(deck).await,
                Err(PlayError::Fx(FxPrepareError::ParameterMismatch { slot })) if slot == want_slot
            ));
            host.with(|inner| assert!(inner.is_empty())).await;
            host.close().await;
        }
    }

    #[kithara::test(tokio, platform = all)]
    async fn chorus_slot_jumps_stay_click_free_on_send_and_insert_routes() {
        let b = NonZeroU32::new(64).expect("b");
        let q = NonZeroUsize::try_from(b).expect("q");
        for route in [RouteKnob::MIN, RouteKnob::MAX] {
            let chorus = ChorusConfig::builder()
                .base_delay(BaseDelay::MIN)
                .depth(Depth::MIN)
                .build();
            let warp = WarpConfig::builder().render_quantum_frames(q).build();
            let opts = OfflinePlayerOptions::builder()
                .block_on_underrun(true)
                .output_block_frames(b)
                .warp(warp)
                .build();
            let rack: Vec<FxSlot> = vec![Arc::new(chorus)];
            let p = OfflinePlayer::with_fx_rack(rack, opts, SAMPLE_RATE).await;
            let src = asset_source(&assets::metronome_sine_wav_half()).into();
            let h = play_source(p, src).await;
            set_fx(&h, route_to(0, route)).await;
            let _ = h.render(4_096).await;
            set_slot(&h, When::At(frame_after(&h, 128)), 0.0175).await;
            let mut pcm = h.render(1_525).await;
            let min_delay = f64::from(BaseDelay::MIN);
            set_slot(&h, When::At(frame_after(&h, 128)), min_delay).await;
            pcm.extend(h.render(2_048).await);
            for (ch, plane) in [left(&pcm), right(&pcm)].into_iter().enumerate() {
                assert!(
                    plane.iter().any(|s| s.abs() > 0.2),
                    "route {route:?} ch {ch} silent"
                );
                let max_step = plane
                    .windows(2)
                    .map(|w| (w[1] - w[0]).abs())
                    .fold(0.0_f32, f32::max);
                assert!(
                    max_step <= 0.12,
                    "route {route:?} ch {ch} clicked: max step {max_step}"
                );
            }
            h.close().await;
        }
    }

    #[kithara::test(tokio)]
    async fn production_fx_rack_four_decks_fit_exact_pool_reserve_up_to_ceiling() {
        let [r192, r768] = [192_000, 768_000].map(|h| NonZeroU32::new(h).expect("hz"));
        let metro = MetronomeConfig::builder().enabled(true).build();
        let set = HostSettings::builder().metronome(metro).build();
        let out_reg = pools_with_budget(usize::MAX);
        let r0 = set.sample_rate();
        let rack_bytes = |mr| {
            let reg = pools_with_budget(usize::MAX);
            let r = production_fx_rack::<TestPools>(r0, mr);
            let prep_s = |s: &FxSlot| s.prepare(r0, mr, &reg).expect("p");
            let _h: Vec<_> = r.iter().map(prep_s).collect();
            reg.stats().allocated_bytes
        };
        let (fx_192k, fx_768k) = (5 * rack_bytes(r192), 5 * rack_bytes(r768));
        assert!(fx_192k < fx_768k && fx_192k <= 12 * 1024 * 1024 && fx_768k <= 44 * 1024 * 1024);
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let prep = ResourcePrep::builder().worker(worker).build();
        let q = || Queue::new(QueueConfig::builder().prep(prep.clone()).build());
        let cfg = |reg, rack| HostConfig::offline(reg).fx_rack(rack).settings(set).build();
        let c0 = cfg(out_reg.clone(), Vec::new());
        let base = OfflineHostHarness::new(c0).await.expect("b");
        let b0 = base.insert(q()).await.expect("b0");
        let live_exact = out_reg.stats().allocated_bytes + fx_192k;
        base.render(512).await;
        let render_exact = out_reg.stats().allocated_bytes + fx_192k;
        drop(b0);
        base.close().await;
        for (lim, want) in [(live_exact - 1, 3), (render_exact, 4)] {
            let reg = pools_with_budget(lim);
            let c = cfg(reg.clone(), production_fx_rack(r0, r192));
            let host = OfflineHostHarness::new(c).await.expect("h");
            let mut decks = Vec::new();
            for _ in 0..want {
                decks.push(host.insert(q()).await.expect("d"));
            }
            if want == 3 {
                assert!(matches!(host.insert(q()).await, Err(PlayError::Fx(_))));
            } else {
                for rate in [r0, r192] {
                    host.set_sample_rate(rate).await.expect("rate");
                    host.render(512).await;
                    assert_eq!(reg.stats().allocated_bytes, render_exact);
                }
            }
            drop(decks);
            host.close().await;
        }
    }
}
