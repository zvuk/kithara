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
    effects::{DeckEffect, FxParamChange, FxParamDescriptor},
    host::{Host, HostConfig, HostSettings, RealtimeOutput, Tap},
    output::{LiveOutput, OutputGroup},
    platform::time::{Duration, WallInstant},
    play::{
        DeckFxChange, PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep, RouteKnob,
        SessionDuckingMode,
    },
    queue::{Queue, QueueConfig, QueueControl, Transition},
    signal::AudioSpec,
};
use kithara_command::When;
use kithara_integration_tests::{
    bufpool_ext::TestPools,
    offline::{
        OfflinePlayer, OfflinePlayerOptions, append_source_loaded, asset_source, fx_slot,
        host::FxSlot, play_source, render_blocks,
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

/// Its left wet signal counts the frames it has run, so a reset, a missed
/// frame or a second instance shows in the slope of the output; its right wet
/// signal is the left input it hears.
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
    let settings = HostSettings::builder()
        .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate"))
        .ducking(ducking)
        .build();
    play_source(
        OfflinePlayer::with_options(
            OfflinePlayerOptions::builder()
                .block_on_underrun(true)
                .build(),
            HostConfig::offline(pools())
                .fx_rack(rack)
                .settings(settings)
                .build(),
        )
        .await,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()).into(),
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

/// After a deck sending to a delay closes its fader, its main output is gone
/// while the delayed return still sounds in the master; once the delay has
/// returned all it held, the master falls silent.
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

/// The frames a [`Late`] slot holds back.
const DELAY: usize = 8192;

/// The left channel of a constant deck sending at `route` to a [`Late`] slot,
/// on a session ducked by `ducking`, from the moment its fader closes.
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

/// Two decks feed one shared send. Turning one deck's send off neither resets
/// the shared effect nor stops it serving the other deck: its count goes on
/// one tick a frame through the switch.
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
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        effects::{
            DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxSlot as _,
            FxSlotParam,
        },
        host::{DeckControl, HostConfig, HostSettings, MetronomeConfig, production_fx_rack},
        platform::{
            sync::Mutex,
            tokio::sync::mpsc::{UnboundedSender, unbounded_channel},
        },
        play::{
            CurveShape, DeckParameter, DeckPass, DeckProgram, DeckSnapshot, FxSlotChange,
            FxSlotRefusal, FxTarget, HostedDeck, Outbox, ParameterKnot, ParameterSnapshot,
            PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep, RouteKnob, TrackReceipt,
        },
        queue::{Queue, QueueConfig, QueueControl, Transition},
        signal::SessionFrame,
        warp::WarpConfig,
    };
    use kithara_command::When;
    use kithara_integration_tests::{
        bufpool_ext::TestPools,
        offline::{
            OfflineHostHarness, OfflinePlayer, OfflinePlayerOptions, append_source_loaded,
            asset_source, fx_slot_with_params, host::FxSlot, play_source,
        },
    };
    use kithara_render::{
        bridge::{DeckPart, Returned},
        rt::DeckMixerConfig,
    };
    use kithara_test_fixtures::assets;
    use kithara_test_utils::bufpool::{pools, pools_with_budget};
    use num_traits::ToPrimitive as _;

    use super::{LEVEL, SAMPLE_RATE, left, set_fx};
    use crate::deck_fx::route_to;

    const PARAM_0: DeckParameter = DeckParameter::Fx {
        unit: 0,
        target: FxTarget::Param(0),
    };

    struct SlotScale([FxParamDescriptor; 2], f64);

    impl SlotScale {
        fn new(gain: f64) -> Self {
            let lin_map = Some(FxParamMapping::Linear);
            let lin =
                FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, lin_map).expect("linear");
            let step =
                FxParamDescriptor::checked(0.0..=3.0, FxParamUnit::Frames, None).expect("stepped");
            Self([lin, step], gain)
        }

        fn slot(gain: f64) -> FxSlot {
            let s = Self::new(gain);
            let p0 = FxSlotParam::checked(s.0[0].clone(), gain).expect("gain");
            let p1 = FxSlotParam::checked(s.0[1].clone(), 1.0).expect("mode");
            fx_slot_with_params(vec![p0, p1], move || Box::new(Self::new(gain)))
        }
    }

    impl DeckEffect for SlotScale {
        fn parameters(&self) -> &[FxParamDescriptor] {
            &self.0
        }

        fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
            for (src, dst) in input.into_iter().zip(wet) {
                for (sample, out) in src.iter().zip(dst) {
                    *out = (f64::from(*sample) * self.1).to_f32().expect("fits f32");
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

    fn snap_p(snap: &Mutex<DeckSnapshot>) -> ParameterSnapshot {
        snap.lock().parameter(PARAM_0).expect("p")
    }

    fn new_queue(worker: PlayWorker<TestPools>) -> Queue<TestPools> {
        let prep = ResourcePrep::builder().worker(worker).build();
        Queue::new(QueueConfig::builder().prep(prep).build())
    }

    fn frame_after(harness: &OfflinePlayer, delta: u64) -> SessionFrame {
        SessionFrame::new(i64::try_from(harness.host().position() + delta).expect("frame"))
    }

    fn assert_level(samples: &[f32], factor: f32) {
        assert!(samples.iter().all(|s| (*s - factor * LEVEL).abs() <= 1e-4));
    }

    async fn set_slot(h: &OfflinePlayer, at: When<SessionFrame>, v: f64) {
        h.host()
            .fx(at, vec![FxSlotChange::new(0, 0, v)])
            .await
            .expect("fx");
    }

    async fn open_deck(h: &OfflinePlayer, c: &QueueControl<TestPools>, knob: RouteKnob) {
        h.run(c, move |q| q.fx(When::Next, route_to(0, knob)))
            .await
            .expect("open");
    }

    async fn scale_player(gain: f64, block: u32) -> OfflinePlayer {
        let b = NonZeroU32::new(block).expect("block");
        let q = NonZeroUsize::try_from(b).expect("q");
        let opts = OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .output_block_frames(b)
            .warp(WarpConfig::builder().render_quantum_frames(q).build())
            .build();
        let src = asset_source(&assets::fixed_constant_wav_cd_fifth_1323000());
        let p = OfflinePlayer::with_fx_rack(vec![SlotScale::slot(gain)], opts, SAMPLE_RATE).await;
        play_source(p, src.into()).await
    }

    async fn render_stepped(h: &OfflinePlayer, mut rem: usize, step: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(rem * 2);
        while rem > 0 {
            let chunk = step.min(rem);
            out.extend(h.render(chunk).await);
            rem -= chunk;
        }
        out
    }

    type OwnedQ = kithara::host::OwnedDeck<QueueControl<TestPools>>;

    async fn play_on(h: &OfflinePlayer, c: &QueueControl<TestPools>, knob: RouteKnob) {
        let src = asset_source(&assets::fixed_constant_wav_cd_fifth_1323000());
        let id = append_source_loaded(h, c, src).await;
        h.run(c, move |q| {
            q.select(id, Transition::None).expect("select");
            q.fx(When::Next, route_to(0, knob)).expect("open");
            q.play();
        })
        .await;
    }

    async fn pair_player(b: u32) -> (OfflinePlayer, OwnedQ) {
        let h = scale_player(0.5, b).await;
        let (owned, c) = super::second_deck(&h).await;
        set_fx(&h, route_to(0, RouteKnob::MIN)).await;
        open_deck(&h, &c, RouteKnob::MAX).await;
        let _ = render_stepped(&h, 1024, usize::try_from(b).expect("b")).await;
        (h, owned)
    }

    #[kithara::test(tokio, platform = all)]
    async fn slot_parameter_updates_send_and_inserts_on_one_frame_in_any_partition() {
        let mut results = [Vec::new(), Vec::new()];
        for (dst, step) in results.iter_mut().zip([64, 13]) {
            let (h, other) = pair_player(64).await;
            set_slot(&h, When::At(frame_after(&h, 173)), 1.5).await;
            *dst = render_stepped(&h, 512, step).await;
            let p = h.host().fx_snapshot().await.parameter(0, 0).cloned();
            assert_eq!(p.as_ref().map(|x| x.value()), Some(1.5));
            assert!(p.and_then(|x| x.authority()).is_some());
            drop(other);
            h.close().await;
        }
        let [reg, prm] = &results;
        for (&a, &b) in reg.iter().zip(prm) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        let mono = left(reg);
        assert_level(&mono[..173], 2.0);
        assert_level(&mono[173..300], 4.0);
    }

    #[kithara::test(tokio, platform = all)]
    async fn rejected_slot_parameter_changes_apply_nowhere() {
        let cfg = HostConfig::offline(pools())
            .fx_rack(vec![SlotScale::slot(0.5)])
            .build();
        let untimed = OfflineHostHarness::new(cfg).await.expect("untimed");
        let c = vec![FxSlotChange::new(0, 0, 1.0)];
        let res = untimed.fx(When::At(SessionFrame::new(10)), c).await;
        assert!(matches!(res, Err(PlayError::Untimed)));
        assert_eq!(untimed.fx_snapshot().await.value(0, 0), Some(0.5));
        untimed.close().await;

        let (harness, other_owned) = pair_player(512).await;
        let host = harness.host();
        for (s, i, v) in [(1, 0, 1.0), (0, 2, 1.0), (0, 0, 2.5), (0, 1, 1.5)] {
            let res = host
                .fx(
                    When::Next,
                    vec![FxSlotChange::new(0, 0, 1.5), FxSlotChange::new(s, i, v)],
                )
                .await;
            assert!(matches!(
                res,
                Err(PlayError::FxSlot(
                    FxSlotRefusal::MissingSlot { .. } | FxSlotRefusal::InvalidParam { .. }
                ))
            ));
        }
        let late = host
            .fx(
                When::At(SessionFrame::new(0)),
                vec![FxSlotChange::new(0, 0, 1.5)],
            )
            .await;
        assert!(matches!(late, Err(PlayError::Late)));

        set_slot(&harness, When::At(frame_after(&harness, 512)), 1.5).await;
        host.invalidate_audio_route("cancel").await.expect("r");
        let after = render_stepped(&harness, 1024, 512).await;
        assert_level(&left(&after)[512..], 2.0);
        assert_eq!(host.fx_snapshot().await.value(0, 0), Some(0.5));
        drop(other_owned);
        harness.close().await;
    }

    #[kithara::test(tokio, platform = all)]
    async fn slot_values_seed_closed_and_later_decks_while_programs_override_until_takeover() {
        let harness = scale_player(0.25, 64).await;
        set_slot(&harness, When::Next, 0.5).await;
        let _ = render_stepped(&harness, 128, 64).await;
        let p0 = harness.deck_snapshot().parameter(PARAM_0).expect("p");
        assert_eq!(p0.value(), Some(0.5));
        set_fx(&harness, route_to(0, RouteKnob::MAX)).await;
        let opened = left(&render_stepped(&harness, 512, 64).await);
        assert!(opened.iter().all(|s| *s >= 0.5 * LEVEL - 1e-4));
        assert_level(&opened[511..], 0.5);
        set_fx(&harness, route_to(0, RouteKnob::MIN)).await;

        let (tx, mut receipts) = unbounded_channel();
        let obs = ProgramReceiptDeck(new_queue(harness.worker().clone()), tx);
        let (auto_owned, auto_snap) = harness.host().insert_observed(obs).await.expect("auto");
        let auto_c = auto_owned.control().clone();
        play_on(&harness, &auto_c, RouteKnob::MAX).await;
        let (manual_owned, manual_c) = super::second_deck(&harness).await;
        open_deck(&harness, &manual_c, RouteKnob::MAX).await;

        let _ = render_stepped(&harness, 512, 64).await;
        assert_eq!(snap_p(&auto_snap).value(), Some(0.5));
        let s = frame_after(&harness, 64);
        let k0 = ParameterKnot::new(s, 1.5, CurveShape::LINEAR).expect("s");
        let k1 = ParameterKnot::new(
            SessionFrame::new(i64::from(s) + 4_096),
            1.5,
            CurveShape::HOLD,
        )
        .expect("e");
        let prog = DeckProgram::new(PARAM_0, vec![k0, k1]).expect("program");
        harness
            .run(&auto_c, move |q| q.deck_programs(vec![prog]))
            .await
            .expect("admit");

        assert_level(&left(&render_stepped(&harness, 256, 64).await)[128..], 3.5);
        assert_eq!(harness.host().fx_snapshot().await.value(0, 0), Some(0.5));
        assert!(snap_p(&auto_snap).program().is_some());
        assert!(receipts.try_recv().is_err());

        set_slot(&harness, When::At(frame_after(&harness, 37)), 0.25).await;
        let after = left(&render_stepped(&harness, 192, 64).await);
        assert_level(&after[36..37], 3.5);
        assert_level(&after[37..], 1.75);
        assert_eq!(receipts.try_recv().ok(), Some(PARAM_0));
        let root = harness.host().fx_snapshot().await;
        let root_auth = root.parameter(0, 0).expect("s").authority();
        assert!(root_auth.is_some());
        let dp = snap_p(&auto_snap);
        assert_eq!(
            (dp.program(), dp.value(), dp.authority()),
            (None, Some(0.25), root_auth)
        );
        drop(manual_owned);
        drop(auto_owned);
        harness.close().await;
    }

    #[kithara::test(tokio)]
    async fn production_fx_rack_four_decks_fit_exact_pool_reserve_up_to_ceiling() {
        let [r48, r192, r768] = [48_000, 192_000, 768_000].map(|h| NonZeroU32::new(h).expect("hz"));
        let metro = MetronomeConfig::builder().enabled(true).build();
        let set = HostSettings::builder()
            .sample_rate(r48)
            .metronome(metro)
            .build();
        let rack_bytes = |max_rate: NonZeroU32| -> usize {
            let reg = pools_with_budget(usize::MAX);
            let held: Vec<_> = production_fx_rack::<TestPools>(max_rate)
                .into_iter()
                .map(|s| s.prepare(r48, max_rate, &reg).expect("prepare"))
                .collect();
            let b = reg.stats().allocated_bytes;
            drop(held);
            b
        };
        let (fx_192k, fx_768k) = (5 * rack_bytes(r192), 5 * rack_bytes(r768));
        assert!(fx_192k < fx_768k && fx_192k <= 12 * 1024 * 1024 && fx_768k <= 44 * 1024 * 1024);

        let out_reg = pools_with_budget(usize::MAX);
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let q = || new_queue(worker.clone());
        let host_with = |reg, rack| {
            let cfg = HostConfig::offline(reg)
                .fx_rack(rack)
                .max_sample_rate(r192)
                .settings(set)
                .build();
            OfflineHostHarness::new(cfg)
        };
        let base = host_with(out_reg.clone(), Vec::new()).await.expect("b");
        base.render(512).await;
        let exact = out_reg.stats().allocated_bytes + fx_192k;
        base.close().await;

        let short_reg = pools_with_budget(exact - 1);
        let short = host_with(short_reg, production_fx_rack(r192))
            .await
            .expect("s");
        short.render(512).await;
        let s0 = short.insert(q()).await.expect("d");
        let s1 = short.insert(q()).await.expect("d");
        let s2 = short.insert(q()).await.expect("d");
        assert!(matches!(short.insert(q()).await, Err(PlayError::Fx(_))));
        drop((s0, s1, s2));
        short.close().await;

        let tight = pools_with_budget(exact);
        let host = host_with(tight.clone(), production_fx_rack(r192))
            .await
            .expect("e");
        let mut decks = Vec::with_capacity(4);
        for _ in 0..4 {
            decks.push(host.insert(q()).await.expect("d"));
        }
        for rate in [r48, r192] {
            host.set_sample_rate(rate).await.expect("rate");
            host.render(512).await;
            assert_eq!(tight.stats().allocated_bytes, exact);
        }
        drop(decks);
        host.close().await;
    }
}
