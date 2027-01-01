use std::{
    num::{NonZeroU32, NonZeroUsize},
    sync::atomic::{AtomicUsize, Ordering},
};

use kithara::{
    beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION},
    bufpool::PoolRegion,
    command::When,
    effects::{DeckEffect, FxPrepareError, FxSlot, MasterFx, MasterSlot},
    events::EventBus,
    host::{
        BeatCycle, Binding, CycleEdit, CycleEvent, CycleRequest, CycleSnapshot, DestinationId,
        FxParamChange, FxParamDescriptor, Host, HostCommand, HostConfig, HostOwned, HostSettings,
        HostSettingsChange, HostSettingsControl, InstrumentDeck, MusicalEvent, NoteId, SamplerDeck,
        SamplerDeckControl, SamplerError, SamplerOutputs, TimedEvent,
    },
    link::{
        GridAnswer, LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        SyncStatus, Unlinked,
    },
    output::{LiveOutput, OutputGroup},
    platform::{
        sync::{Arc, Mutex},
        time::{self, Duration, Instant},
    },
    play::{
        DeckFxChange, DeckMixSettingsChange, DeckMixerConfig, FxSlotAddress, FxSlotChange,
        FxSlotEdit, PlayWorker, PlayWorkerConfig, ResourcePrep, RouteKnob, SourceGeneration, Tempo,
        TrackStatus,
    },
    queue::{Queue, QueueConfig, TrackSource, Transition},
    sampler::{Clip, Sampler, SamplerConfig, SlotId, Start},
    signal::{AudioSpec, FaderValue, FrameCount, PlanarBuffer},
};
use kithara_integration_tests::{
    offline::{
        OfflineHostHarness, fx_slot,
        linked::{LinkObservation, LinkedOwner, LinkedQueueHandle, ObservedFactory},
    },
    waits::wait_for_loader_done,
};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
};

const SAMPLE_RATE: u32 = 44_100;
const BLOCK: usize = 512;
const BEAT_FRAMES: usize = 22_050;
const HALF_BEAT: usize = 11_025;
const PEAK: f32 = 0.08;
const SLOT0: f32 = 0.8;
const SLOT1: f32 = 0.4;
const DEST_A: u16 = 1;
const DEST_B: u16 = 2;

type LinkedHarness = OfflineHostHarness<TestPools, LinkedOwner<TestPools>>;
type CycleDeck = InstrumentDeck<SamplerDeck<BeatCycle>, Sampler>;
type DeckRegistration = (CycleDeck, SamplerDeckControl);
type SamplerMember = HostOwned<Unlinked<CycleDeck>>;

struct Rig {
    host: LinkedHarness,
    _files: TestTempDir,
    player: LinkedQueueHandle<TestPools>,
    deck_a: SamplerMember,
    deck_b: SamplerMember,
    control_a: SamplerDeckControl,
    control_b: SamplerDeckControl,
}

fn rate() -> NonZeroU32 {
    NonZeroU32::new(SAMPLE_RATE).expect("sample rate")
}

fn mixer() -> DeckMixerConfig {
    DeckMixerConfig::builder().slots(0usize).build()
}

fn impulse_clip(pools: &PoolRegion<TestPools>, amplitude: f32) -> Clip {
    let mut pcm = PlanarBuffer::new(pools, AudioSpec::stereo(rate()), FrameCount::new(1))
        .expect("impulse PCM");
    pcm.channel_mut(0).expect("left")[0] = amplitude;
    pcm.channel_mut(1).expect("right")[0] = 0.0;
    Clip::try_new(Arc::new(pcm)).expect("impulse clip")
}

fn sampler(pools: &PoolRegion<TestPools>) -> Sampler {
    Sampler::new(
        SamplerConfig::builder()
            .buses(NonZeroUsize::new(1).expect("buses"))
            .voices(NonZeroUsize::new(4).expect("voices"))
            .initial_slots(vec![
                Some(impulse_clip(pools, SLOT0).into()),
                Some(impulse_clip(pools, SLOT1).into()),
            ])
            .build(),
    )
    .expect("sampler")
}

fn sampler_deck(
    pools: &PoolRegion<TestPools>,
    destination: u16,
) -> Result<DeckRegistration, SamplerError> {
    let sampler = sampler(pools);
    let buses = sampler.buses().to_vec();
    SamplerDeck::try_new(
        sampler,
        BeatCycle::new(Binding::new(DestinationId::new(destination), 0)),
        &buses,
        &[],
        SamplerOutputs::new(),
        mixer(),
    )
}

struct Half;

impl DeckEffect for Half {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for (src, dst) in input.into_iter().zip(wet) {
            for (sample, out) in src.iter().zip(dst) {
                *out = *sample * 0.5;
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

fn note(offset: f64, midi: u8, id: u16) -> TimedEvent {
    TimedEvent::new(
        offset,
        MusicalEvent::NoteOn {
            note: midi,
            velocity: 127,
            id: NoteId::new(id),
        },
    )
}

fn cycle_edit(destination: u16, offset: f64, midi: u8) -> CycleEdit {
    CycleEdit::Install {
        snapshot: CycleSnapshot::compile(1.0, &[note(offset, midi, 1)]).expect("cycle snapshot"),
        bindings: vec![Binding::new(DestinationId::new(destination), 0)],
        origin: 0.0,
        grid: Some(1.0),
    }
}

fn impulses(pcm: &[f32]) -> Vec<(usize, f32)> {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .filter_map(|(index, [left, right])| {
            let delta = left - right;
            (delta.abs() > PEAK).then_some((index, delta))
        })
        .collect()
}

fn offsets(pcm: &[f32], amplitude: f32) -> Vec<usize> {
    impulses(pcm)
        .into_iter()
        .filter_map(|(index, value)| ((value - amplitude).abs() < 1e-5).then_some(index))
        .collect()
}

async fn render_span(host: &LinkedHarness, frames: usize, block: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * 2);
    let mut left_frames = frames;
    while left_frames > 0 {
        let chunk = left_frames.min(block);
        out.extend(host.render(chunk).await);
        left_frames -= chunk;
    }
    out
}

async fn install_cycle(host: &LinkedHarness, destination: u16, offset: f64, midi: u8) {
    let bus = EventBus::new(64);
    let mut events = bus.subscribe::<CycleEvent>();
    let edit = cycle_edit(destination, offset, midi);
    host.with(move |session| {
        session
            .submit_cycle(CycleRequest::new(edit, bus))
            .expect("cycle request");
    })
    .await;
    let _ = host.render(BLOCK).await;
    let admitted = std::iter::from_fn(|| events.try_recv().ok())
        .any(|envelope| matches!(envelope.event, CycleEvent::Admitted { .. }));
    assert!(admitted, "cycle {destination} admits");
}

fn click_track() -> (TestTempDir, String) {
    const FRAMES: u32 = SAMPLE_RATE * 12;
    const BYTES: u32 = FRAMES * 4;
    let files = TestTempDir::new();
    let path = files.path().join("click.wav");
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + BYTES).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend(SAMPLE_RATE.to_le_bytes());
    wav.extend((SAMPLE_RATE * 4).to_le_bytes());
    wav.extend(4_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(BYTES.to_le_bytes());
    for frame in 0..FRAMES {
        let sample = if frame % (SAMPLE_RATE / 2) == SAMPLE_RATE / 8 {
            16_384_i16
        } else {
            0
        };
        wav.extend(sample.to_le_bytes());
        wav.extend(sample.to_le_bytes());
    }
    std::fs::write(&path, wav).expect("stereo click track");
    (files, path.to_string_lossy().into_owned())
}

fn player_clicks(pcm: &[f32]) -> Vec<usize> {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .filter_map(|(index, pair)| (pair[1] > 0.25).then_some(index))
        .collect()
}

async fn open_rig() -> Rig {
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region.clone()).build());
    let settings = HostSettings::builder().sample_rate(rate()).build();
    let config = HostConfig::offline(region.clone())
        .settings(settings)
        .max_block_frames(NonZeroU32::new(512).expect("block"))
        .fx_rack(vec![fx_slot(|| Box::new(Half))])
        .build();
    let observation = Arc::new(Mutex::new(LinkObservation::default()));
    let factory = LinkedFactory::new(
        LinkedConfig::builder()
            .inner(ObservedFactory::new(observation.clone()))
            .trajectory(config.settings().trajectory())
            .build(),
    );
    let queue = Queue::new(
        QueueConfig::with_factory(factory)
            .prep(
                ResourcePrep::builder()
                    .worker(worker)
                    .block_on_underrun(true)
                    .build(),
            )
            .build(),
    );
    let host: LinkedHarness = OfflineHostHarness::layered(config, None, |core| {
        LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
    })
    .await
    .expect("offline linked Host");
    let player = host
        .insert_linked(queue, observation)
        .await
        .expect("linked deck");
    let deck = player.id();
    let control = player.control().clone();
    let (files, path) = host.run(click_track).await;
    let item = host
        .run(move || {
            let item = control
                .append(TrackSource::Uri(path))
                .expect("append clicks");
            control
                .select(item, Transition::None)
                .expect("select clicks");
            control.play();
            item
        })
        .await;
    wait_for_loader_done(player.control(), item, Duration::from_secs(30))
        .await
        .expect("loaded clicks");
    for block in 0..40 {
        if player.track_snapshot(item).is_some_and(|snapshot| {
            matches!(snapshot.track.status, TrackStatus::Playing { .. })
                && snapshot.track.consumed_epoch.is_some()
        }) {
            break;
        }
        assert!(block < 39, "the deck consumes PCM");
        let _ = host.render(BLOCK).await;
        time::sleep(Duration::from_millis(12)).await;
    }
    let model = BeatGridModel::try_from(RawBeatGrid {
        schema_version: SCHEMA_VERSION,
        model_id: "sampler-deck".into(),
        revision: 1,
        state: BeatGridState::Final,
        duration: None,
        bpm: 120.0,
        beats: (0..32u32)
            .map(|index| GridBeat {
                at: f64::from(index) * 0.5,
                ordinal: i64::from(index),
            })
            .collect(),
        meter: None,
    })
    .expect("regular grid");
    host.with(move |session| {
        session
            .ask(LinkedHostCommand::Grid {
                deck,
                answer: GridAnswer {
                    item,
                    model: Ok(model),
                },
            })
            .expect("grid accepted");
        assert!(matches!(
            session.ask(LinkedHostCommand::Sync { deck, on: true }),
            Ok(None)
        ));
        session
            .ask(HostCommand::Configure(
                HostSettingsChange::LimiterEnabled(false),
                When::Next,
            ))
            .expect("limiter accepted");
    })
    .await;
    player.observe(|view| {
        let request = view.sync_requests.last().expect("SYNC reached the deck");
        assert!(matches!(
            request.tracks[0].sync,
            SyncStatus::Scheduled { .. }
        ));
    });
    let (deck_a, control_a) = host
        .with({
            let region = region.clone();
            move |session| {
                let (deck, control) = sampler_deck(&region, DEST_A).expect("sampler deck A");
                let owned = session.insert(Unlinked::new(deck)).expect("insert A");
                (owned, control)
            }
        })
        .await;
    let (deck_b, control_b) = host
        .with({
            let region = region.clone();
            move |session| {
                let (deck, control) = sampler_deck(&region, DEST_B).expect("sampler deck B");
                let owned = session.insert(Unlinked::new(deck)).expect("insert B");
                (owned, control)
            }
        })
        .await;
    let _ = host.render(BLOCK).await;
    Rig {
        host,
        _files: files,
        player,
        deck_a,
        deck_b,
        control_a,
        control_b,
    }
}

async fn running() -> Rig {
    let rig = open_rig().await;
    assert_ne!(rig.deck_a.id(), rig.deck_b.id());
    install_cycle(&rig.host, DEST_A, 0.0, 0).await;
    install_cycle(&rig.host, DEST_B, 0.5, 1).await;
    let _ = render_span(&rig.host, BEAT_FRAMES * 2, BLOCK).await;
    rig
}

#[kithara::test(tokio, timeout(Long))]
async fn linked_player_and_two_unlinked_sampler_decks_keep_independent_cycles() {
    let mut rig = running().await;
    let span = BEAT_FRAMES * 2;
    let pcm = render_span(&rig.host, span, BLOCK).await;
    let clicks = player_clicks(&pcm);
    assert_eq!(clicks.len(), 2);
    assert_eq!(clicks[1] - clicks[0], BEAT_FRAMES);
    let a = offsets(&pcm, SLOT0);
    let b = offsets(&pcm, SLOT1);
    assert_eq!(a.len(), 2);
    assert_eq!(b.len(), 2);
    assert_eq!(a[1] - a[0], BEAT_FRAMES);
    assert_eq!(b[1] - b[0], BEAT_FRAMES);
    assert_eq!(a[0].abs_diff(b[0]), HALF_BEAT);
    let odd = render_span(&rig.host, span, 127).await;
    assert_eq!(player_clicks(&odd), clicks);
    assert_eq!(offsets(&odd, SLOT0), a);
    assert_eq!(offsets(&odd, SLOT1), b);
    rig.control_a.stop();
    let stopped = render_span(&rig.host, span, BLOCK).await;
    assert_eq!(impulses(&stopped).len(), 2);
    assert_eq!(offsets(&stopped, SLOT1), b);
    rig.control_a.resume();
    let resumed = render_span(&rig.host, span, BLOCK).await;
    assert_eq!(offsets(&resumed, SLOT0), a);
    rig.control_b.stop();
    let solo = render_span(&rig.host, span, BLOCK).await;
    assert_eq!(impulses(&solo).len(), 2);
    assert_eq!(offsets(&solo, SLOT0), a);
    drop(rig.player);
    rig.host.close().await;
}

#[kithara::test(tokio, timeout(Long))]
async fn closing_a_keeps_the_player_and_b_send() {
    let rig = running().await;
    let _fader = rig
        .deck_a
        .post_mix(When::Next, DeckMixSettingsChange::Volume(0.0.into()))
        .expect("fader");
    let _send = rig
        .deck_b
        .post_fx(
            When::Next,
            vec![DeckFxChange::Route {
                unit: 0,
                value: RouteKnob::checked(-1.0).expect("unity send"),
            }],
        )
        .expect("send");
    let _ = render_span(&rig.host, BEAT_FRAMES, BLOCK).await;
    let mix = render_span(&rig.host, BEAT_FRAMES * 2, BLOCK).await;
    assert_eq!(impulses(&mix).len(), 2);
    assert_eq!(offsets(&mix, SLOT1 * 1.5).len(), 2);
    assert!(mix.iter().skip(1).step_by(2).any(|right| right.abs() > 0.1));
    drop(rig.player);
    rig.host.close().await;
}

#[kithara::test(tokio, timeout(Long))]
async fn tempo_and_removal_keep_b_on_the_grid() {
    let rig = running().await;
    let tempo = Tempo::new(90.0).expect("tempo");
    rig.host
        .with(move |session| {
            session
                .ask(HostCommand::Configure(
                    HostSettingsChange::Tempo(tempo),
                    When::Next,
                ))
                .expect("tempo accepted")
        })
        .await;
    let beat = 29_400;
    let _ = render_span(&rig.host, beat * 2, BLOCK).await;
    let slowed = render_span(&rig.host, beat * 2, BLOCK).await;
    let b = offsets(&slowed, SLOT1);
    assert_eq!(b.len(), 2);
    assert_eq!(b[1] - b[0], beat);
    let deck = rig.deck_a;
    rig.host
        .with(move |session| session.remove(&deck).expect("remove A"))
        .await;
    let after = render_span(&rig.host, beat * 2, BLOCK).await;
    assert!(offsets(&after, SLOT0).is_empty());
    assert_eq!(offsets(&after, SLOT1), b);
    for pcm in [&slowed, &after] {
        assert!(
            pcm.iter()
                .skip(1)
                .step_by(2)
                .any(|sample| sample.abs() > 0.01)
        );
    }
    drop(rig.player);
    rig.host.close().await;
}

impl FxSlot<TestPools> for Half {
    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(Self))
    }
}

fn check_level(host: &mut Host<TestPools>, span: std::ops::Range<u64>, expected: f32) {
    let mut capture = crate::sampler_host::Capture::default();
    crate::sampler_host::render_span(host, rate(), span, &mut capture);
    assert!(capture.0.len() >= 2048);
    assert!(
        capture
            .0
            .iter()
            .rev()
            .take(2048)
            .all(|value| (value - expected).abs() < 1e-6)
    );
}

struct Raw(Arc<AtomicUsize>);

impl LiveOutput for Raw {
    fn reconfigure(&mut self, _: AudioSpec) {}

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        if left.first() == Some(&0.125) && right.first() == Some(&0.125) {
            self.0.fetch_add(frames, Ordering::Relaxed);
        }
    }
}

fn deck_bank() -> Sampler {
    let mut buffer = PlanarBuffer::new(&pools(), AudioSpec::mono(rate()), FrameCount::new(65_536))
        .expect("bank");
    buffer.channel_mut(0).expect("mono").fill(0.125);
    let clip = Clip::try_new(Arc::new(buffer)).expect("resident clip");
    Sampler::new(
        SamplerConfig::builder()
            .buses(NonZeroUsize::new(3).expect("three buses"))
            .initial_slots(vec![Some(clip.into())])
            .build(),
    )
    .expect("bank")
}

fn cycle() -> BeatCycle {
    BeatCycle::new(Binding::new(DestinationId::new(1), 0))
}

#[kithara::test(native)]
fn overlapping_and_duplicate_buses_cannot_install() {
    for index in [0, 1, 2] {
        let bank = deck_bank();
        let buses = bank.buses().to_vec();
        let duplicate = buses[index];
        let result = SamplerDeck::try_new(
            bank,
            cycle(),
            &buses[..2],
            &[duplicate, buses[2]],
            SamplerOutputs::new(),
            DeckMixerConfig::builder().slots(0usize).build(),
        );
        assert!(matches!(result, Err(SamplerError::Bus(bus)) if bus == duplicate));
    }
}

#[kithara::test(native)]
fn dry_audition_bypasses_the_closed_strip_and_master_effect() {
    let master = MasterSlot::new(MasterFx::Sub).offer(MasterFx::Sub, Half);
    let mut host = Host::new(
        HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .master_fx(vec![Arc::new(master)])
            .fx_rack(vec![fx_slot(|| Box::new(Half))])
            .build(),
    )
    .expect("host");
    let bank = deck_bank();
    let buses = bank.buses().to_vec();
    let observed = Arc::new(AtomicUsize::new(0));
    let mut tap = OutputGroup::new();
    tap.push(Raw(Arc::clone(&observed)));
    let mut outputs = SamplerOutputs::new();
    outputs.attach(buses[0], tap).expect("raw tap");
    let (deck, mut control) = SamplerDeck::try_new(
        bank,
        cycle(),
        &buses[..2],
        &buses[2..],
        outputs,
        DeckMixerConfig::builder().slots(0usize).build(),
    )
    .expect("partition");
    let (owned, ticket) = host.post_deck(deck).expect("post");
    assert!(matches!(
        ticket.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(None))
    ));
    host.set_limiter_enabled(false).expect("unity");
    let live = control.live().expect("producer");
    for &bus in &buses[..2] {
        live.trigger_next(Start::new(SlotId(0)).with_bus(bus))
            .expect("dry");
    }
    check_level(&mut host, 0..16 * 512, 0.25);
    let fader = owned
        .post_mix(
            When::Next,
            DeckMixSettingsChange::Volume(FaderValue::from(0.0)),
        )
        .expect("fader");
    assert!(matches!(
        fader.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(()))
    ));
    check_level(&mut host, 16 * 512..32 * 512, 0.0);
    let before = observed.load(Ordering::Relaxed);
    host.submit_cycle(CycleRequest::new(cycle_edit(1, 0.0, 0), EventBus::new(32)))
        .expect("cycle");
    host.fx(
        When::Next,
        vec![FxSlotChange {
            slot: FxSlotAddress::Master(0),
            edit: FxSlotEdit::Switch(true),
        }],
    )
    .expect("master");
    let insert = owned
        .post_fx(
            When::Next,
            vec![DeckFxChange::Route {
                unit: 0,
                value: RouteKnob::checked(1.0).expect("insert"),
            }],
        )
        .expect("insert");
    assert!(matches!(
        insert.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(()))
    ));
    live.trigger_next(Start::new(SlotId(0)).with_bus(buses[2]))
        .expect("audition");
    check_level(&mut host, 32 * 512..80 * 512, 0.125);
    assert!(observed.load(Ordering::Relaxed) > before);
    control.stop();
    check_level(&mut host, 80 * 512..96 * 512, 0.0);
}

#[kithara::test(native)]
fn replacing_the_source_refuses_the_displaced_banks_future_attack() {
    let mut host = Host::new(
        HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .build(),
    )
    .expect("host");
    host.set_limiter_enabled(false).expect("unity");
    let bank = deck_bank();
    let buses = bank.buses().to_vec();
    let (old, mut control) =
        SamplerDeck::try_new(bank, cycle(), &buses, &[], SamplerOutputs::new(), mixer())
            .expect("old deck");
    let owned = host.insert(old).expect("deck");
    control
        .live()
        .expect("producer")
        .trigger_next(Start::new(SlotId(0)))
        .expect("start");
    check_level(&mut host, 0..8192, 0.125);
    let output = control.applied().expect("playing").clone();
    let at = output.output_frames().end + FrameCount::new(1024);
    let (_, seq) = control
        .live()
        .expect("producer")
        .trigger_at(&output, at, Start::new(SlotId(0)))
        .expect("future");
    let (next, _next_control) = sampler_deck(&pools(), DEST_B).expect("next deck");
    let mut swap = host
        .replace_source(owned.id(), SourceGeneration::INITIAL, When::Next, next)
        .expect("replacement");
    check_level(&mut host, 8192..16384, 0.0);
    assert!(swap.try_activation().expect("activation").is_some());
    assert!(
        control
            .live()
            .expect("old producer")
            .receipts()
            .any(|receipt| receipt.seq() == seq
                && matches!(
                    receipt.outcome(),
                    kithara::sampler::Outcome::Rejected(kithara::sampler::Rejection::Refused(
                        kithara::sampler::Refusal::Inactive
                    ))
                ))
    );
}
