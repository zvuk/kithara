#![cfg(not(target_arch = "wasm32"))]

use std::{
    num::{NonZeroU32, NonZeroUsize},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use kithara::{
    command::When,
    effects::{
        DeckEffect, LimiterConfig, MasterFx, PeakLimiter, Switch,
        glue_compressor::GlueCompressorConfig, graphic_eq::GraphicEqConfig,
        saturator::SaturatorConfig, sub_mono::SubMonoConfig, tone::ToneConfig,
    },
    host::{
        DEFAULT_MAX_SAMPLE_RATE, FxParamChange, FxParamDescriptor, FxRackSnapshot,
        FxSlotParamSnapshot, Host, HostConfig, HostSettings, HostSettingsControl,
        MetronomeConfigControl, RealtimeOutput, Tap, production_master_fx,
    },
    output::{LiveOutput, OutputGroup},
    platform::time::{Duration, WallInstant},
    play::{
        DeckFxChange,
        FxSlotAddress::{self, Master},
        FxSlotChange, FxSlotEdit, PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep, RouteKnob,
        SessionDuckingMode,
    },
    queue::{Queue, QueueConfig, QueueControl, TrackSource, Transition},
    signal::{AudioSpec, SessionFrame},
};
use kithara_integration_tests::{
    audio_artifact::{AudioArtifactTap, artifact_label},
    bufpool_ext::TestPools,
    mock::PcmDeck,
    offline::{
        OfflinePlayer, OfflinePlayerOptions, ROOMY_CAPACITY, append_source_loaded, asset_source,
        fx_slot, host::FxSlot, load_source, play_source, render_blocks,
    },
};
use kithara_test_fixtures::assets;
use kithara_test_utils::{bufpool::pools, off_thread::OffThread};

use crate::deck_fx::route_to;

const SAMPLE_RATE: u32 = 44_100;
const LEVEL: f32 = 0.2;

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
            (wet_left[frame], wet_right[frame]) = (late, -late);
        }
    }

    fn reset(&mut self) {
        self.line.fill(0.0);
        self.quiet = self.line.len();
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.quiet >= self.line.len()
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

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

    fn reset(&mut self) {}

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

const TICK: f32 = 1.0 / 65_536.0;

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

    fn reset(&mut self) {}

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

async fn constant_deck(rack: Vec<FxSlot>) -> OfflinePlayer {
    ducked_deck(rack, SessionDuckingMode::default()).await
}

async fn ducked_deck(rack: Vec<FxSlot>, ducking: SessionDuckingMode) -> OfflinePlayer {
    mastered_deck(rack, Vec::new(), ducking).await
}

async fn mastered_deck(
    rack: Vec<FxSlot>,
    master: Vec<FxSlot>,
    ducking: SessionDuckingMode,
) -> OfflinePlayer {
    play_source(
        session(rack, master, ducking).await,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()).into(),
    )
    .await
}

async fn session(
    rack: Vec<FxSlot>,
    master: Vec<FxSlot>,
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

fn left(take: &[f32]) -> Vec<f32> {
    take.iter().step_by(2).copied().collect()
}

fn right(take: &[f32]) -> Vec<f32> {
    take.iter().skip(1).step_by(2).copied().collect()
}

#[kithara::test(tokio, platform = all)]
async fn the_send_tail_sounds_in_the_master_after_the_deck_fader_closes() {
    let dry = closed_take(RouteKnob::DEFAULT, SessionDuckingMode::default(), 1.0).await;
    let sent = closed_take(RouteKnob::MIN, SessionDuckingMode::default(), 1.0).await;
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

#[kithara::test(tokio, platform = all)]
async fn the_master_gain_scales_the_send_return() {
    let open = closed_take(RouteKnob::MIN, SessionDuckingMode::default(), 1.0).await;
    let ducked = closed_take(RouteKnob::MIN, SessionDuckingMode::Hard, 1.0).await;
    let half = closed_take(RouteKnob::MIN, SessionDuckingMode::Hard, 0.5).await;
    let window = DELAY / 2..DELAY - 512;
    let share = ducked[window.start] / open[window.start];
    assert!(
        share > 0.0 && share < 0.5,
        "the ducked master lowers the return, kept {share}"
    );
    for frame in window {
        assert!(
            (half[frame] - ducked[frame] * 0.5).abs() <= 1e-5,
            "tail at {frame}"
        );
        assert!(
            (ducked[frame] - share * open[frame]).abs() <= 1e-5,
            "frame {frame}: the return is scaled by the master gain alone"
        );
    }
}

fn select(slot: FxSlotAddress, choice: Option<MasterFx>) -> FxSlotChange {
    let edit = FxSlotEdit::Select(choice);
    FxSlotChange { edit, slot }
}

fn switch(slot: FxSlotAddress, on: bool) -> FxSlotChange {
    let edit = FxSlotEdit::Switch(on);
    FxSlotChange { edit, slot }
}

fn control(slot: FxSlotAddress, choice: MasterFx, index: usize, value: f64) -> FxSlotChange {
    let edit = FxSlotEdit::Control(choice, FxParamChange { index, value });
    FxSlotChange { edit, slot }
}

const BLOCK: usize = 512;

const LIVE: usize = 17 * BLOCK - 1;

const DRIVEN: f64 = 1.0;

#[kithara::test(tokio, platform = all)]
async fn an_idle_master_chain_leaves_both_taps_untouched() {
    let whole = SessionDuckingMode::Off;
    let absent = mastered_take(Vec::new(), whole, &[], Vec::new()).await;
    let idle = mastered_take(production_master_fx(), whole, &[], Vec::new()).await;
    let bits = |take: &[f32]| take.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
    assert_eq!(bits(&absent.master), bits(&idle.master));
    assert_eq!(bits(&absent.output), bits(&idle.output));
}

#[kithara::test(tokio, platform = all)]
#[case::whole(SessionDuckingMode::Off)]
#[case::ducked(SessionDuckingMode::Hard)]
async fn the_master_chain_processes_the_mix_ahead_of_ducking(#[case] ducking: SessionDuckingMode) {
    const WRONG_FRAMES: usize = 8 * BLOCK;

    let whole = SessionDuckingMode::Off;
    let absent = mastered_take(Vec::new(), whole, &[], Vec::new()).await;
    assert!(absent.master.iter().all(|s| s.abs() < 0.98));

    let boost = 10.0_f64.powf(6.0 / 20.0);
    let curve = [6.0, -6.0, -4.0, -2.0, 0.0, 2.0, 4.0, 2.0, 0.0, -2.0, -4.0];
    let slots: [(Option<MasterFx>, FxSlot, Vec<f64>); 5] = [
        (
            Some(MasterFx::Sub),
            Arc::new(Switch::new(SubMonoConfig::default())),
            vec![150.0],
        ),
        (
            Some(MasterFx::Tone),
            Arc::new(Switch::new(ToneConfig::default())),
            vec![boost; 3],
        ),
        (
            Some(MasterFx::Glue),
            Arc::new(Switch::new(GlueCompressorConfig::default())),
            vec![1.0],
        ),
        (
            Some(MasterFx::Drive),
            Arc::new(Switch::new(SaturatorConfig::default())),
            vec![0.25],
        ),
        (
            None,
            Arc::new(Switch::new(GraphicEqConfig::default())),
            curve.into(),
        ),
    ];
    let mut switches = Vec::new();
    let mut recall = Vec::new();
    for (slot, (choice, _, values)) in slots.iter().enumerate() {
        let values = values.iter().enumerate();
        if let Some(choice) = *choice {
            switches.push(switch(Master(slot), true));
            switches
                .extend(values.map(|(index, value)| control(Master(slot), choice, index, *value)));
        } else {
            switches.push(FxSlotChange::new(Master(slot), values.len(), 1.0));
            recall.extend(
                values.map(|(index, value)| FxSlotChange::new(Master(slot), index, *value)),
            );
        }
    }
    let live = vec![control(Master(3), MasterFx::Drive, 0, DRIVEN)];
    let on = mastered_take(production_master_fx(), ducking, &[switches, recall], live).await;
    for (slot, (choice, _, values)) in slots.iter().enumerate() {
        let slot = &on.fx.master()[slot];
        assert_eq!(slot.choice(), *choice);
        let want = if *choice == Some(MasterFx::Drive) {
            &[DRIVEN][..]
        } else {
            values
        };
        let shown = slot.params().map(FxSlotParamSnapshot::value);
        assert!(
            shown.eq(want.iter().chain(&[1.0]).copied()),
            "{choice:?} confirmed"
        );
    }

    let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
    let through = |[l, r]: [Vec<f32>; 2], slot: usize| {
        let (_, definition, values) = &slots[slot];
        let processor = definition.prepare(rate, DEFAULT_MAX_SAMPLE_RATE, &pools());
        let mut processor = processor.expect("prepared");
        for (index, value) in values.iter().chain(&[1.0]).copied().enumerate() {
            processor.set(FxParamChange { index, value });
        }
        let mut out = [vec![0.0; l.len()], vec![0.0; r.len()]];
        let [out_l, out_r] = &mut out;
        let live = LIVE.min(l.len());
        processor.process(
            [&l[..live], &r[..live]],
            [&mut out_l[..live], &mut out_r[..live]],
        );
        if slot == 3 {
            processor.set(FxParamChange {
                index: 0,
                value: DRIVEN,
            });
        }
        processor.process(
            [&l[live..], &r[live..]],
            [&mut out_l[live..], &mut out_r[live..]],
        );
        out
    };
    let chain = |mix, order: &[usize]| order.iter().copied().fold(mix, through);
    let gain = ducking.volume().amp();
    let duck = |planes: [Vec<f32>; 2]| planes.map(|p| p.iter().map(|s| gain * s).collect());
    let limit = |mut planes: [Vec<f32>; 2]| {
        let stereo = NonZeroUsize::new(2).expect("stereo");
        let limiter = PeakLimiter::new(rate, rate, stereo, LimiterConfig::default(), &pools());
        let mut limiter = limiter.expect("a limiter");
        let [l, r] = &mut planes;
        for (l, r) in l.chunks_mut(BLOCK).zip(r.chunks_mut(BLOCK)) {
            limiter.process_planar(&mut [l, r], []);
        }
        planes
    };
    let peak =
        |planes: &[Vec<f32>; 2]| planes.iter().flatten().fold(0.0_f32, |p, s| p.max(s.abs()));
    let latency = LimiterConfig::default().latency_frames(rate);
    let heard = [left(&on.master), right(&on.master)];
    let miss = |planes| {
        let expected = limit(planes);
        let planes = heard.iter().zip(&expected);
        let frames = planes.flat_map(|(h, e)| h.iter().zip(e).skip(latency));
        frames.fold(0.0_f32, |miss, (h, e)| miss.max((h - e).abs()))
    };

    let mix = [left(&absent.master), right(&absent.master)].map(|plane| plane[latency..].to_vec());
    let start = mix.each_ref().map(|plane| plane[..WRONG_FRAMES].to_vec());
    let summed = duck(chain(mix, &[0, 1, 2, 3, 4]));
    assert_eq!(
        peak(&summed) > 1.0,
        ducking == whole,
        "the limiter works while undimmed"
    );
    let missed = miss(summed);
    assert!(missed <= 1e-5, "missed by {missed}");
    assert!(peak(&heard) <= 0.98, "the limiter holds its ceiling");
    let mut wrong = vec![
        ("no Sub", duck(chain(start.clone(), &[1, 2, 3, 4]))),
        (
            "Glue before Tone",
            duck(chain(start.clone(), &[0, 2, 1, 3, 4])),
        ),
    ];
    if ducking != whole {
        wrong.push(("ducking first", chain(duck(start), &[0, 1, 2, 3, 4])));
    }
    for (order, planes) in wrong {
        let missed = miss(planes);
        assert!(missed > 1e-3, "{order} would miss by {missed}");
    }
    let clicks = on.output.iter().zip(&on.master).filter(|(o, m)| o != m);
    assert!(
        (1..on.master.len()).contains(&clicks.count()),
        "the output tap adds the click"
    );
}

struct Mastered {
    master: Vec<f32>,
    output: Vec<f32>,
    fx: FxRackSnapshot,
}

pub(super) async fn master_mix(
    master: Vec<FxSlot>,
    ducking: SessionDuckingMode,
) -> (OfflinePlayer, kithara::host::HostOwned<Queue<TestPools>>) {
    mix_with_send(master, ducking, Late::slot(64)).await
}

async fn mix_with_send(
    master: Vec<FxSlot>,
    ducking: SessionDuckingMode,
    send: FxSlot,
) -> (OfflinePlayer, kithara::host::HostOwned<Queue<TestPools>>) {
    let harness = load_source(
        session(vec![send], master, ducking).await,
        asset_source(&assets::metronome_sine_wav_full()).into(),
    )
    .await;
    let (owned, other) = second_deck(&harness).await;
    let half = route_to(0, RouteKnob::checked(-0.5).expect("a send"));
    let sent = harness
        .run(&other, |queue| queue.fx(When::Next, half))
        .await;
    sent.expect("the constant deck sends");
    (harness, owned)
}

async fn mastered_take(
    master: Vec<FxSlot>,
    ducking: SessionDuckingMode,
    edits: &[Vec<FxSlotChange>],
    live: Vec<FxSlotChange>,
) -> Mastered {
    const MASTERED_BLOCKS: usize = 48;

    let (harness, owned) = master_mix(master, ducking).await;
    let host = harness.host();
    let clicking = host.with(|host| host.metronome().set_enabled(true)).await;
    clicking.expect("the metronome turns on");
    for batch in edits {
        let edited = host.fx(When::Next, batch.clone()).await;
        edited.expect("edited");
    }
    if !live.is_empty() {
        let frame = host.position() + u64::try_from(LIVE).expect("a frame");
        let at = When::At(SessionFrame::new(i64::try_from(frame).expect("a frame")));
        host.fx(at, live).await.expect("scheduled");
    }
    let tap = host.attach_tap(Tap::Master, ROOMY_CAPACITY).await;
    let mut master = tap.expect("master tap");
    let output = render_blocks(&harness, MASTERED_BLOCKS).await;
    let master = master.drain();
    assert_eq!(harness.metrics().underruns(), 0);
    let fx = host.fx_snapshot().await;
    drop(owned);
    harness.close().await;
    Mastered { master, output, fx }
}

#[kithara::test(tokio, platform = all)]
async fn master_volume_scales_the_processed_return_without_changing_the_deck() {
    use kithara::{platform::sync::mpsc, play::MixTapWriter};
    use kithara_integration_tests::offline::TapProbe;

    struct Probe {
        writer: MixTapWriter,
        effect: Late,
    }

    impl DeckEffect for Probe {
        fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
            self.writer.write_stereo(input[0].len(), input[0], input[1]);
            if self.effect.line.is_empty() {
                for (out, plane) in wet.into_iter().zip(input) {
                    out.copy_from_slice(plane);
                }
            } else {
                self.effect.process(input, wet);
            }
        }

        delegate::delegate! {
            to self.effect {
                fn parameters(&self) -> &[FxParamDescriptor];
                fn reset(&mut self);
                fn set(&mut self, change: FxParamChange);
                fn tail_exhausted(&self) -> bool;
                fn update_sample_rate(&mut self, rate: NonZeroU32);
            }
        }
    }

    fn probe(delay: usize) -> (FxSlot, mpsc::Receiver<TapProbe>) {
        let (tx, rx) = mpsc::channel();
        let slot = fx_slot(move || {
            let (writer, tap) = TapProbe::channel(ROOMY_CAPACITY);
            tx.send(tap).expect("fixture: live probe receiver");
            let effect = Late {
                line: vec![0.0; delay],
                cursor: 0,
                quiet: delay,
            };
            Box::new(Probe { writer, effect })
        });
        (slot, rx)
    }

    async fn take(volume: f32) -> (Vec<f32>, [Vec<f32>; 3]) {
        let [(send, a), (glue, b), (drive, c)] = [64, 0, 0].map(probe);
        let mut rack = production_master_fx();
        rack.insert(3, drive);
        rack.insert(2, glue);
        let (harness, second) = mix_with_send(rack, SessionDuckingMode::Off, send).await;
        let host = harness.host();
        host.with(|host| host.set_limiter_enabled(false))
            .await
            .expect("fixture: bypass limiter");
        let edits = vec![
            switch(Master(3), true),
            control(Master(3), MasterFx::Glue, 0, 1.0),
            switch(Master(5), true),
            control(Master(5), MasterFx::Drive, 0, DRIVEN),
        ];
        host.fx(When::Next, edits)
            .await
            .expect("fixture: active FX");
        let _ = render_blocks(&harness, 8).await;
        let probes = [a, b, c].map(|rx| {
            let mut active = rx
                .try_iter()
                .filter_map(|mut tap| tap.drain().iter().any(|s| s.abs() > 0.0).then_some(tap));
            let tap = active.next().expect("fixture: audible input");
            assert!(active.next().is_none());
            tap
        });
        let before = harness.with_queue(QueueControl::mix_settings).await;
        let other = second.mix_settings();
        host.with(move |host| host.set_master_volume(volume))
            .await
            .expect("fixture: set volume");
        let mut tap = host
            .attach_tap(Tap::Master, ROOMY_CAPACITY)
            .await
            .expect("fixture: master tap");
        let _ = render_blocks(&harness, 48).await;
        let samples = tap.drain();
        assert_eq!(samples.len(), 48 * BLOCK * 2);
        let inputs = probes.map(|mut tap| {
            assert_eq!(tap.drops(), 0);
            let input = tap.drain();
            assert_eq!(input.len(), samples.len());
            assert!(input.iter().any(|s| s.abs() > 0.0));
            input
        });
        assert_eq!(harness.with_queue(QueueControl::mix_settings).await, before);
        assert_eq!(second.mix_settings(), other);
        assert_eq!(harness.metrics().underruns(), 0);
        drop(second);
        harness.close().await;
        (samples, inputs)
    }

    let (full, upstream) = take(1.0).await;
    let (half, inputs) = take(0.5).await;
    assert_eq!(upstream, inputs);
    let settled = full.len() / 2;
    assert!(full[settled..].iter().any(|s| s.abs() > 0.1));
    for (index, (a, b)) in full.iter().zip(half).enumerate().skip(settled) {
        assert!(
            (a * 0.5 - b).abs() <= 1e-5,
            "sample {index}: {a} at half volume gave {b}"
        );
    }
}

const DELAY: usize = 8192;

async fn closed_take(route: RouteKnob, ducking: SessionDuckingMode, volume: f32) -> Vec<f32> {
    let harness = ducked_deck(vec![Late::slot(DELAY)], ducking).await;
    set_fx(&harness, route_to(0, route)).await;
    let _ = render_blocks(&harness, 2 * DELAY / 512).await;
    harness.set_volume(0.0).await.expect("the fader closes");
    harness
        .host()
        .with(move |host| host.set_master_volume(volume))
        .await
        .expect("set volume over the tail");
    let closed = left(&render_blocks(&harness, 2 * DELAY / 512).await);
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    closed
}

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

async fn second_deck(
    harness: &OfflinePlayer,
) -> (
    kithara::host::HostOwned<Queue<TestPools>>,
    QueueControl<TestPools>,
) {
    second_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()).into(),
    )
    .await
}

async fn second_source(
    harness: &OfflinePlayer,
    source: TrackSource<TestPools>,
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
    let id = append_source_loaded(harness, &control, source).await;
    harness
        .run(&control, move |queue| {
            queue
                .select(id, Transition::None)
                .expect("select the second deck");
            queue.play();
        })
        .await;
    (owned, control)
}

fn listening_decks(period: usize) -> [PcmDeck; 2] {
    use std::f64::consts::TAU;

    use num_traits::ToPrimitive as _;

    let spec = AudioSpec::stereo(NonZeroU32::new(SAMPLE_RATE).expect("fixture rate"));
    let mut quiet = Vec::new();
    let mut loud = Vec::new();
    for frame in 0..17 * period {
        let phase = (frame % period).to_f64().expect("phase") / period.to_f64().expect("period");
        let cycle = frame / period;
        let incoming = match cycle {
            0 | 13 => 0.0,
            1 => 0.60 * phase,
            12 => 0.60 * (1.0 - phase),
            14 => phase,
            15.. => 1.0,
            _ => 0.60,
        };
        let outgoing = match cycle {
            0..=13 => 1.0,
            14 => 1.0 - phase,
            _ => 0.0,
        };
        let sine = |cycles: f64| (TAU * phase * cycles).sin();
        let kick = (-18.0 * (2.0 * phase).fract()).exp() * sine(52.0);
        for side in [-1.0, 1.0] {
            let older = 0.09 * sine(204.0) + 0.22 * kick + side * 0.05 * sine(79.0);
            let modern =
                (2.0 * sine(307.0) + 0.4 * kick + side * 0.25 * sine(619.0)).clamp(-0.88, 0.88);
            quiet.push((outgoing * older).to_f32().expect("bounded signal"));
            loud.push((incoming * modern).to_f32().expect("bounded signal"));
        }
    }
    [quiet, loud].map(|samples| PcmDeck::from_interleaved(spec, &samples))
}

#[kithara::test(tokio, platform = all, timeout(Long))]
async fn master_glue_switches_during_deck_overlap() {
    const PERIOD: usize = 160;
    let [quiet, loud] = listening_decks(PERIOD * BLOCK);
    let player = session(Vec::new(), production_master_fx(), SessionDuckingMode::Off).await;
    let h = load_source(player, quiet.source()).await;
    let (owned, _control) = second_source(&h, loud.source()).await;
    let mut artifact =
        AudioArtifactTap::from_env(&artifact_label(), SAMPLE_RATE, 2).expect("listening tap");
    let slot = Master(2);
    for (label, edit) in [
        ("off", switch(slot, false)),
        ("default", switch(slot, true)),
        ("full", control(slot, MasterFx::Glue, 0, 1.0)),
        ("off", switch(slot, false)),
    ] {
        h.host()
            .fx(When::Next, vec![edit])
            .await
            .expect("Glue edit");
        let take = render_blocks(&h, 3 * PERIOD).await;
        assert_eq!(take.len(), 6 * PERIOD * BLOCK);
        assert!(take.iter().all(|x| x.is_finite() && x.abs() <= 0.98001));
        assert!(take.iter().any(|x| x.abs() > 0.5));
        if let Some(tap) = &mut artifact {
            tap.mark(label);
            tap.push(&take);
        }
    }
    assert_eq!(h.metrics().underruns(), 0);
    drop(owned);
    h.close().await;
}

#[kithara::test(tokio, platform = all, timeout(Long))]
#[case::neutral(0.0)]
#[case::default_amount(1.0 / 3.0)]
#[case::full(1.0)]
async fn overlapping_decks_through_each_master_position_and_the_whole_chain(#[case] amount: f64) {
    const BLOCKS: usize = 80;
    let [quiet, loud] = listening_decks(BLOCKS * BLOCK);
    let player = session(Vec::new(), production_master_fx(), SessionDuckingMode::Off).await;
    let h = load_source(player, quiet.source()).await;
    let (owned, _control) = second_source(&h, loud.source()).await;
    let mut artifact =
        AudioArtifactTap::from_env(&artifact_label(), SAMPLE_RATE, 2).expect("listening tap");
    let edits = vec![
        control(Master(0), MasterFx::Sub, 0, 150.0),
        control(Master(1), MasterFx::Tone, 1, 1.4),
        control(Master(2), MasterFx::Glue, 0, amount),
        control(Master(3), MasterFx::Drive, 0, 1.0),
    ];
    h.host()
        .fx(When::Next, edits)
        .await
        .expect("native controls");
    let mut dry = Vec::new();
    let mut quiet_energy = 0.0;
    for (cycle, (label, mask)) in [
        ("quiet", 0),
        ("overlap", 0),
        ("dry", 0),
        ("Sub", 1),
        ("Sub off", 0),
        ("Tone", 2),
        ("Tone off", 0),
        ("Glue", 4),
        ("Glue off", 0),
        ("Drive", 8),
        ("Drive off", 0),
        ("all", 15),
        ("return to quiet", 15),
        ("quiet mastered", 15),
        ("crossfade", 15),
        ("loud", 15),
    ]
    .into_iter()
    .enumerate()
    {
        let edits = (0..4)
            .map(|i| switch(Master(i), mask & (1 << i) != 0))
            .collect();
        h.host()
            .fx(When::Next, edits)
            .await
            .expect("switch positions");
        let take = render_blocks(&h, BLOCKS).await;
        assert_eq!(take.len(), 2 * BLOCKS * BLOCK);
        assert!(
            take.iter()
                .all(|sample| sample.is_finite() && sample.abs() <= 0.98001)
        );
        let steady = &take[BLOCKS * BLOCK..];
        assert!(steady.iter().any(|sample| sample.abs() > 0.01), "{label}");
        let energy = steady.iter().map(|sample| sample * sample).sum::<f32>();
        if cycle == 0 || cycle == 13 {
            quiet_energy = energy;
        } else if cycle == 2 || cycle == 15 {
            assert!(energy > 2.0 * quiet_energy, "{label}: missing loud deck");
        }
        if cycle == 2 {
            dry.extend_from_slice(steady);
        } else if (3..=11).contains(&cycle) {
            let error = steady
                .iter()
                .zip(&dry)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0_f32, f32::max);
            if mask == 0 || (mask == 4 && amount == 0.0) {
                assert!(error < 1e-5, "{label}: bypass error {error}");
            } else {
                assert!(error > 1e-5, "{label}: processor must change the overlap");
            }
        }
        let snapshot = h.host().fx_snapshot().await;
        assert_eq!(
            snapshot.master()[2]
                .params()
                .next()
                .expect("Amount")
                .value(),
            amount
        );
        for (i, slot) in snapshot.master()[..4].iter().enumerate() {
            assert_eq!(
                slot.params().last().expect("Enabled").value(),
                f64::from(mask & (1 << i) != 0),
                "{label}"
            );
        }
        if let Some(tap) = &mut artifact {
            tap.mark(label);
            tap.push(&take);
        }
    }
    assert_eq!(h.metrics().underruns(), 0);
    drop(owned);
    h.close().await;
}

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

struct Ring(usize);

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

    fn reset(&mut self) {
        self.0 = 0;
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.0 == 0
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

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
    use kithara::{
        config::Configure,
        dsp::param::{SmoothedParam64, SmootherConfig},
        effects::{
            FxPrepareError, FxSlotParam,
            MasterFx::{Drive, Glue, Sub, Tone},
            chorus::{BaseDelay, ChorusConfig, Depth},
            glue_compressor::{Amount, GlueCompressor},
        },
        host::{
            DeckControl, FxParamMapping, FxParamUnit, HostOwned, HostSettingsChange,
            MetronomeConfig, production_fx_rack,
        },
        platform::tokio::sync::mpsc::{UnboundedSender, unbounded_channel},
        play::{
            CurveShape, DeckParameter, DeckPass, DeckProgram, FxSlotAddress::Rack, FxSlotRefusal,
            FxTarget, HostedDeck, Outbox, ParameterKnot, Tempo, TrackReceipt,
        },
        render::{
            bridge::{DeckPart, Returned},
            rt::DeckMixerConfig,
        },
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

        fn reset(&mut self) {}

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
        let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
        let mut glide = SmoothedParam64::new(0.0, 1.0, SmootherConfig::default(), rate);
        glide.set_value(1.0);
        let mut applied = [1.5];
        for sample in &after[101..] {
            glide.next_smoothed();
            glide.settle();
            applied[0] = glide.current_value();
            CurveShape::LINEAR.process(&mut applied, [1.5, 0.25]);
            assert_level(
                std::slice::from_ref(sample),
                1.5 + applied[0].to_f32().expect("gain"),
            );
        }
        assert_eq!(receipts.try_recv().ok(), Some(PARAM_0));
        let rs = h.host().fx_snapshot().await;
        let (root_auth, dp) = (rs.parameter(Rack(0), 0).expect("s").authority(), ap());
        assert!(root_auth.is_some() && dp.program().is_none());
        assert_eq!((dp.value(), dp.authority()), (Some(applied[0]), root_auth));
        let settled = left(&h.render(4096).await);
        assert_level(&settled[4032..], 1.75);
        assert_eq!((ap().value(), ap().authority()), (Some(0.25), root_auth));
        drop((manual_owned, auto_owned));
        h.close().await;
    }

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

    fn shown(snapshot: &FxRackSnapshot, slot: usize) -> (Option<MasterFx>, Vec<f64>) {
        let slot = snapshot.slot(Master(slot)).expect("a master slot");
        let values = slot.params().map(FxSlotParamSnapshot::value);
        (slot.choice(), values.collect())
    }

    #[kithara::test(tokio, platform = all)]
    async fn master_positions_recall_one_value_per_processor() {
        let h = mastered_deck(Vec::new(), production_master_fx(), SessionDuckingMode::Off).await;
        let edit = async |edits: Vec<FxSlotChange>| {
            h.host().fx(When::Next, edits).await.expect("an edit");
            let _ = h.render(8_192).await;
            let heard = left(&h.render(512).await);
            (h.host().fx_snapshot().await, heard)
        };
        let [first, second, third] = [0, 1, 2].map(Master);
        let start = h.host().fx_snapshot().await;
        let initial = [Sub, Tone, Glue, Drive].map(Some);
        for (slot, published) in start.master().iter().enumerate() {
            let assignable = slot < initial.len();
            assert_eq!(published.choice(), initial.get(slot).copied().flatten());
            assert!(
                published
                    .choices()
                    .eq([Sub, Tone, Glue, Drive].into_iter().filter(|_| assignable))
            );
            let enabled = published.params().last().expect("Enabled comes last");
            let domain = enabled.descriptor();
            assert_eq!((domain.range(), domain.mapping()), (&(0.0..=1.0), None));
            assert_eq!(enabled.value(), 0.0, "every position starts off");
        }
        let shown_counts = (0..5).map(|slot| shown(&start, slot).1.len());
        assert!(shown_counts.eq([2, 4, 2, 2, 12]));

        let (tone, heard) = edit(vec![
            switch(second, true),
            control(second, Tone, 0, 1.5),
            control(second, Glue, 0, 0.9),
            select(third, Some(Tone)),
            control(third, Tone, 0, 0.8),
            control(third, Glue, 0, 0.2),
            switch(third, true),
        ])
        .await;
        assert_eq!(shown(&tone, 1), (Some(Tone), vec![1.5, 1.0, 1.0, 1.0]));
        assert_eq!(shown(&tone, 2), (Some(Tone), vec![0.8, 1.0, 1.0, 1.0]));
        assert_level(&heard, 1.5 * 0.8);

        for refused in [
            select(Master(4), Some(Glue)),
            switch(Master(4), true),
            select(Master(5), None),
            control(second, Glue, 1, 0.5),
            control(second, Glue, 0, 1.5),
            control(second, Tone, 0, 0.0),
            FxSlotChange::new(second, 0, 1.0),
        ] {
            let batch = vec![select(second, None), refused];
            let refusal = h.host().fx(When::Next, batch).await;
            assert!(matches!(refusal, Err(PlayError::FxSlot(_))));
        }
        let _ = h.render(512).await;
        assert_eq!(h.host().fx_snapshot().await, tone, "nothing changed");

        let (glue, _) = edit(vec![
            select(first, Some(Tone)),
            control(first, Tone, 0, 1.9),
            switch(first, true),
            select(second, Some(Glue)),
            select(third, Some(Glue)),
        ])
        .await;
        assert_eq!(shown(&glue, 1), (Some(Glue), vec![0.9, 1.0]));
        assert_eq!(shown(&glue, 2), (Some(Glue), vec![0.2, 1.0]));
        let (drive, _) = edit(vec![select(second, Some(Drive))]).await;
        assert_eq!(shown(&drive, 1).0, Some(Drive));
        const ATTACK_FRAME: usize = 2048;
        let rate = NonZeroU32::new(SAMPLE_RATE).expect("rate");
        let latency = LimiterConfig::default().latency_frames(rate);
        h.host()
            .fx(When::Next, vec![select(second, Some(Glue))])
            .await
            .expect("recall Glue");
        let _ = h.render(ATTACK_FRAME + latency).await;
        let heard = left(&h.render(512).await);
        let back = h.host().fx_snapshot().await;
        assert_eq!(shown(&back, 1), shown(&glue, 1), "its own Amount returns");
        let distance_to_a_lone_glue = |amount| {
            let amount = Amount::checked(amount).expect("an Amount");
            let config = GlueCompressorConfig::builder().amount(amount).build();
            let mut alone = GlueCompressor::new(rate, rate, config).expect("a processor");
            let level = vec![LEVEL * 1.9; ATTACK_FRAME + heard.len()];
            let [mut pressed, mut right] = [level.clone(), level.clone()];
            let wet = [&mut pressed[..], &mut right[..]];
            alone.process([&level, &level], wet).expect("equal lengths");
            let pairs = heard.iter().zip(&pressed[ATTACK_FRAME..]);
            pairs.fold(0.0_f32, |far, (out, alone)| far.max((out - alone).abs()))
        };
        assert!(distance_to_a_lone_glue(0.9) <= 1e-4);
        let default = distance_to_a_lone_glue(f64::from(Amount::DEFAULT));
        assert!(default > 1e-2, "the default Amount sounds {default} apart");

        let off = vec![switch(third, false), switch(first, false)];
        let (empty, heard) = edit([vec![select(second, None)], off].concat()).await;
        assert_eq!(shown(&empty, 1), (None, Vec::new()), "EMPTY shows no knobs");
        assert_level(&heard, 1.0);
        h.host()
            .invalidate_audio_route("restart")
            .await
            .expect("restarted");
        let (refilled, heard) = edit(vec![select(second, Some(Tone))]).await;
        assert_eq!(shown(&refilled, 1), (Some(Tone), vec![1.5, 1.0, 1.0, 0.0]));
        assert_level(&heard, 1.0);
        let (_, heard) = edit(vec![switch(second, true)]).await;
        assert_level(&heard, 1.5);
        assert_eq!(shown(&refilled, 2), (Some(Glue), vec![0.2, 0.0]));

        let cleared = vec![select(second, None)];
        let _ = edit(cleared.clone()).await;
        let _ = edit(vec![switch(second, true)]).await;
        let (filled, heard) = edit(vec![select(second, Some(Tone))]).await;
        assert_eq!(shown(&filled, 1), shown(&refilled, 1), "EMPTY stays off");
        assert_level(&heard, 1.0);

        let _ = edit(cleared).await;
        let (at_once, heard) = edit(vec![switch(second, true), select(second, Some(Tone))]).await;
        assert_eq!(
            shown(&at_once, 1).1.last(),
            Some(&1.0),
            "one batch fills and enables"
        );
        assert_level(&heard, 1.5);

        let low = |slot, gain| {
            let slot = Master(slot);
            [
                select(slot, Some(Tone)),
                control(slot, Tone, 0, gain),
                switch(slot, true),
            ]
        };
        let peaks = [(0, 1.9), (1, 1.9), (2, 1.9), (3, 0.6)];
        let (_, heard) = edit(peaks.map(|(slot, gain)| low(slot, gain)).concat()).await;
        let full = LEVEL * 1.9 * 1.9 * 1.9 * 0.6;
        assert!(heard.iter().all(|s| (s / full - 1.0).abs() < 0.01));
        let (_, heard) = edit(low(3, 1.0).into()).await;
        assert!(heard.iter().all(|s| (0.9..=0.98).contains(s)), "limited");
        assert_eq!(h.metrics().underruns(), 0);
        h.close().await;
    }

    #[derive(Clone, Copy, Debug)]
    enum TempoCase {
        Release,
        EnableAfter,
        ReselectAfter,
        Coincident,
    }

    const RETURN: usize = 4 * BLOCK;

    impl TempoCase {
        fn returning(self) -> bool {
            matches!(self, Self::EnableAfter | Self::ReselectAfter)
        }
    }

    async fn tempo_take(wet: bool, case: TempoCase, split: usize) -> [Vec<f32>; 2] {
        let session = session(Vec::new(), production_master_fx(), SessionDuckingMode::Off).await;
        let source = asset_source(&assets::fixed_constant_wav_cd_half_441000());
        let h = play_source(session, source.into()).await;
        let host = h.host();
        let slot = Master(2);
        let returning = case.returning();
        let reselect = matches!(case, TempoCase::ReselectAfter);
        if returning {
            host.fx(When::Next, vec![switch(slot, true)])
                .await
                .expect("first enable");
            let _ = render_blocks(&h, 8).await;
            let away = if reselect {
                select(slot, Some(Tone))
            } else {
                switch(slot, false)
            };
            host.fx(When::Next, vec![away]).await.expect("retire Glue");
            let _ = render_blocks(&h, 4).await;
            let tempo = Tempo::new(150.0).expect("tempo");
            host.with(move |host| host.set_tempo(tempo))
                .await
                .expect("tempo before return");
            let _ = render_blocks(&h, 8).await;
            assert_eq!(host.with(|host| host.tempo()).await, tempo);
        }
        let start = host.position();
        let at = |offset: usize| {
            let frame = start + u64::try_from(offset).expect("frame offset");
            When::At(SessionFrame::new(i64::try_from(frame).expect("frame")))
        };
        if wet {
            let on = if reselect {
                select(slot, Some(Glue))
            } else {
                switch(slot, true)
            };
            if returning {
                let other = Master(3);
                host.fx(
                    When::Next,
                    vec![
                        select(other, Some(Glue)),
                        control(other, Glue, 0, 0.85),
                        switch(other, true),
                    ],
                )
                .await
                .expect("first Glue");
            }
            let when = if returning { at(RETURN) } else { When::Next };
            host.fx(when, vec![control(slot, Glue, 0, 1.0), on])
                .await
                .expect("Glue");
        }
        let mut shelves = vec![control(Master(1), Tone, 0, 0.51), switch(Master(1), true)];
        if !matches!(case, TempoCase::Coincident) {
            shelves.extend([
                select(Master(0), Some(Tone)),
                control(Master(0), Tone, 0, 0.51),
                switch(Master(0), true),
            ]);
        }
        host.fx(at(20 * BLOCK), shelves).await.expect("low shelf");
        if !returning {
            let when = at(split);
            let tempo = Tempo::new(100.0).expect("tempo");
            host.with(move |host| host.configure(HostSettingsChange::Tempo(tempo), when))
                .await
                .expect("tempo during release");
            if wet && matches!(case, TempoCase::Coincident) {
                host.fx(at(split), vec![control(slot, Glue, 0, 0.75)])
                    .await
                    .expect("coincident Amount");
            }
        }
        let rendered = render_blocks(&h, 40).await;
        assert_eq!(h.metrics().underruns(), 0);
        h.close().await;
        [left(&rendered), right(&rendered)]
    }

    fn reference_glue(
        [l, r]: [&[f32]; 2],
        case: TempoCase,
        split: usize,
        timed: bool,
        (start, amount): (usize, f64),
    ) -> [Vec<f32>; 2] {
        let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
        let definition: FxSlot = Arc::new(Switch::new(GlueCompressorConfig::default()));
        let mut glue = definition
            .prepare(rate, DEFAULT_MAX_SAMPLE_RATE, &pools())
            .expect("Glue");
        if timed && case.returning() {
            glue.set_half_beat(0.20);
        }
        let mut out = [l.to_vec(), r.to_vec()];
        let [a, b] = &mut out;
        glue.set(FxParamChange {
            index: 0,
            value: amount,
        });
        glue.set(FxParamChange {
            index: 1,
            value: 1.0,
        });
        glue.process(
            [&l[start..split], &r[start..split]],
            [&mut a[start..split], &mut b[start..split]],
        );
        if timed && !case.returning() {
            glue.set_half_beat(0.30);
        }
        if matches!(case, TempoCase::Coincident) {
            glue.set(FxParamChange {
                index: 0,
                value: 0.75,
            });
        }
        glue.process(
            [&l[split..], &r[split..]],
            [&mut a[split..], &mut b[split..]],
        );
        out
    }

    #[kithara::test(tokio, platform = all)]
    #[case::release(TempoCase::Release)]
    #[case::enable_after(TempoCase::EnableAfter)]
    #[case::reselect_after(TempoCase::ReselectAfter)]
    #[case::coincident(TempoCase::Coincident)]
    async fn master_glue_tempo_tracks_the_applied_frame(#[case] case: TempoCase) {
        let split = 24 * BLOCK + 173;
        let [l, r] = tempo_take(false, case, split).await;
        let heard = tempo_take(true, case, split).await;
        let range = if matches!(case, TempoCase::Coincident) {
            0.24..0.27
        } else {
            0.01..0.17
        };
        for probe in [&l[split..], &r[split..]] {
            assert!(probe.iter().all(|x| range.contains(&x.abs())));
        }
        let reference = |timed: bool| {
            let start = if case.returning() { RETURN } else { 0 };
            let first = reference_glue([&l, &r], case, split, timed, (start, 1.0));
            if case.returning() {
                reference_glue(
                    first.each_ref().map(Vec::as_slice),
                    case,
                    split,
                    timed,
                    (0, 0.85),
                )
            } else {
                first
            }
        };
        let expected = reference(true);
        let held = reference(false);
        if matches!(case, TempoCase::Coincident) {
            let unchanged = reference_glue([&l, &r], TempoCase::Release, split, true, (0, 1.0));
            for (edited, original) in expected.iter().zip(&unchanged) {
                assert!(
                    edited[split..]
                        .iter()
                        .zip(&original[split..])
                        .any(|(a, b)| (a - b).abs() > 1e-4),
                    "the Amount edit must change the release"
                );
            }
        }
        for (channel, actual) in heard.iter().enumerate() {
            assert_eq!(actual.len(), 40 * BLOCK);
            for (frame, (sample, target)) in actual.iter().zip(&expected[channel]).enumerate() {
                assert!(
                    (sample - target).abs() <= 1e-6,
                    "{case:?} channel {channel}, frame {frame}"
                );
            }
            assert!(
                actual[split..]
                    .iter()
                    .zip(&held[channel][split..])
                    .any(|(a, b)| (a - b).abs() > 1e-4),
                "fixed release must differ"
            );
        }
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
        let r0 = set.sample_rate();
        let rack_bytes = |mr| {
            let reg = pools_with_budget(usize::MAX);
            let r = production_fx_rack::<TestPools>(r0, mr);
            let prep_s = |s: &FxSlot| s.prepare(r0, mr, &reg).expect("p");
            let _h: Vec<_> = r.iter().map(prep_s).collect();
            reg.stats().allocated_bytes
        };
        let (fx_192k, fx_768k) = (5 * rack_bytes(r192), 5 * rack_bytes(r768));
        assert!(
            fx_192k < fx_768k && fx_192k <= 48 * 1024 * 1024 && fx_768k <= 56 * 1024 * 1024,
            "five racks reserve {fx_192k} bytes at 192 kHz and {fx_768k} bytes at 768 kHz"
        );
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let prep = ResourcePrep::builder().worker(worker).build();
        let q = || Queue::new(QueueConfig::builder().prep(prep.clone()).build());
        for (ceiling, fx) in [(r192, fx_192k), (r768, fx_768k)] {
            let out_reg = pools_with_budget(usize::MAX);
            let cfg = |reg, rack| {
                HostConfig::offline(reg)
                    .fx_rack(rack)
                    .max_sample_rate(ceiling)
                    .settings(set)
                    .build()
            };
            let c0 = cfg(out_reg.clone(), Vec::new());
            let base = OfflineHostHarness::new(c0).await.expect("b");
            let b0 = base.insert(q()).await.expect("b0");
            let live_exact = out_reg.stats().allocated_bytes + fx;
            base.render(512).await;
            let render_exact = out_reg.stats().allocated_bytes + fx;
            drop(b0);
            base.close().await;
            for (lim, want) in [(live_exact - 1, 3), (render_exact, 4)] {
                let reg = pools_with_budget(lim);
                let c = cfg(reg.clone(), production_fx_rack(r0, ceiling));
                let host = OfflineHostHarness::new(c).await.expect("h");
                let mut decks = Vec::new();
                for _ in 0..want {
                    decks.push(host.insert(q()).await.expect("d"));
                }
                if want == 3 {
                    assert!(matches!(host.insert(q()).await, Err(PlayError::Fx(_))));
                } else {
                    for rate in [r0, ceiling] {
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
}
