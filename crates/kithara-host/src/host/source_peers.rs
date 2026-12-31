use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use kithara_bufpool::PoolRegion;
use kithara_command::{Outcome, When};
use kithara_effects::{
    Ceiling, DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, LimiterConfig,
    MasterFx, MasterSlot,
};
use kithara_output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError};
use kithara_platform::{
    CancelScope,
    time::{Duration, Instant},
};
use kithara_play::{
    DeckFxChange, DeckMixSettingsChange, DeckMixerConfig, DeckSource, FxSlotAddress, FxSlotChange,
    FxSlotEdit, PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep, RouteKnob, SourceLayout,
    StreamShape,
};
use kithara_queue::{Queue, QueueConfig};
use kithara_sampler::{Clip, Sampler, SamplerConfig, SlotId, Start};
use kithara_signal::{AudioSpec, FaderValue, FrameCount, PlanarBuffer, SessionFrame};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_warp::RenderContext;

use crate::{
    Host, HostConfig, HostOwned, HostSettingsControl, InstrumentDeck, PrepareInstrument, rt::FxRack,
};

const RATE: NonZeroU32 = match NonZeroU32::new(44_100) {
    Some(value) => value,
    None => unreachable!(),
};
const BLOCK: u64 = 512;
// A fader close settles at the sixth block after it lands, and an echo that
// holds per block rings one block more. A window that closes a fader runs
// six blocks, seven with such an echo, before this tail.
const TAIL: usize = 4 * BLOCK as usize * 2;
const PERIOD: usize = 7;

#[derive(Clone, Copy)]
enum Tone {
    Dc,
    Impulse,
    Square,
}

struct Signal {
    level: [f32; 2],
    tone: Tone,
    phase: usize,
}

impl Signal {
    fn sample(&self, channel: usize) -> f32 {
        match self.tone {
            Tone::Dc => self.level[channel],
            Tone::Impulse if self.phase == 0 => self.level[channel],
            Tone::Impulse => 0.0,
            Tone::Square if self.phase % PERIOD < 3 => self.level[channel],
            Tone::Square => -self.level[channel],
        }
    }
}

impl DeckSource for Signal {
    fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        _context: Option<&RenderContext<'_>>,
        mut bypass: Option<[&mut [f32]; 2]>,
    ) -> bool {
        for index in range {
            let left = self.sample(0);
            let right = self.sample(1);
            bus[0][index] = left;
            bus[1][index] = right;
            if let Some(pair) = &mut bypass {
                pair[0][index] = left;
                pair[1][index] = right;
            }
            self.phase = self.phase.wrapping_add(1);
        }
        self.level != [0.0; 2]
    }

    fn release_notes(&mut self, _at: SessionFrame) {}
}

struct Strip {
    level: [f32; 2],
    tone: Tone,
    layout: SourceLayout,
    prepared: Arc<AtomicUsize>,
}

impl PrepareInstrument<TestPools, ()> for Strip {
    type Source = Signal;

    fn prepare(
        self,
        _sequencer: (),
        _shape: StreamShape,
        _pools: &PoolRegion<TestPools>,
    ) -> Result<(Signal, SourceLayout), PlayError> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        Ok((
            Signal {
                level: self.level,
                tone: self.tone,
                phase: 0,
            },
            self.layout,
        ))
    }
}

struct Peers {
    host: Host<TestPools>,
    sampler: HostOwned<Queue<TestPools>>,
    strips: [HostOwned<InstrumentDeck<(), Strip>>; 2],
}

fn strip(
    level: [f32; 2],
    tone: Tone,
    layout: SourceLayout,
    prepared: Arc<AtomicUsize>,
) -> Result<InstrumentDeck<(), Strip>, PlayError> {
    let config = DeckMixerConfig::builder().slots(0usize).build();
    InstrumentDeck::try_new(
        (),
        Strip {
            level,
            tone,
            layout,
            prepared,
        },
        config,
    )
}

fn dry_config() -> HostConfig<TestPools> {
    HostConfig::offline(pools()).build()
}

fn peers(
    config: HostConfig<TestPools>,
    prepared: Arc<AtomicUsize>,
    strips: [([f32; 2], Tone, SourceLayout); 2],
) -> Result<Peers, PlayError> {
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut host = Host::new(config)?;
    let prep = ResourcePrep::builder().worker(worker).build();
    let sampler = host.insert(Queue::new(QueueConfig::builder().prep(prep).build()))?;
    let [
        (left, left_tone, left_layout),
        (right, right_tone, right_layout),
    ] = strips;
    let left = host.insert(strip(left, left_tone, left_layout, Arc::clone(&prepared))?)?;
    let right = host.insert(strip(right, right_tone, right_layout, prepared)?)?;
    Ok(Peers {
        host,
        sampler,
        strips: [left, right],
    })
}

struct Pcm(Vec<f32>);

impl RenderSink for Pcm {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        self.0.extend_from_slice(samples);
        Ok(())
    }
}

fn render_pcm(host: &mut Host<TestPools>, frames: Range<u64>) -> Vec<f32> {
    let request = OfflineRenderRequest::builder()
        .spec(AudioSpec::stereo(RATE))
        .frames(frames)
        .build();
    let mut capture = Pcm(Vec::new());
    host.render(&request, &CancelScope::new(None).token(), &mut capture)
        .expect("offline render");
    capture.0
}

fn channel(pcm: &[f32], which: usize) -> Vec<f32> {
    pcm.iter().skip(which).step_by(2).copied().collect()
}

fn tail(pcm: &[f32]) -> &[f32] {
    &pcm[pcm.len() - TAIL..]
}

fn flat(samples: &[f32]) -> f32 {
    let level = samples
        .first()
        .copied()
        .expect("a rendered tail is non-empty");
    assert!(
        samples
            .iter()
            .all(|sample| sample.to_bits() == level.to_bits()),
        "the settled window is not flat: {:?}..{:?}",
        samples.first(),
        samples.last()
    );
    level
}

fn close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "level {actual} does not match {expected}"
    );
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |peak, sample| peak.max(*sample))
}

fn enable_master_slot(host: &Host<TestPools>) {
    host.fx(
        When::Next,
        vec![FxSlotChange {
            slot: FxSlotAddress::Master(0),
            edit: FxSlotEdit::Switch(true),
        }],
    )
    .expect("the master slot enables");
}

struct ZeroWet;

impl DeckEffect for ZeroWet {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, _: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for channel in wet {
            channel.fill(0.0);
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

impl FxSlot<TestPools> for ZeroWet {
    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(Self))
    }
}

struct Echo {
    held: [f32; 2],
}

impl DeckEffect for Echo {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for channel in 0..2 {
            let last = input[channel].last().copied().unwrap_or(0.0);
            wet[channel].fill(self.held[channel]);
            self.held[channel] = 0.5 * last;
        }
    }

    fn reset(&mut self) {
        self.held = [0.0; 2];
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.held == [0.0; 2]
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

struct EchoSlot;

impl FxSlot<TestPools> for EchoSlot {
    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(Echo { held: [0.0; 2] }))
    }
}

fn echo_config() -> HostConfig<TestPools> {
    let rack: FxRack<TestPools> = vec![Arc::new(EchoSlot)];
    HostConfig::offline(pools()).fx_rack(rack).build()
}

fn master_zeroing_config(ceiling: Ceiling) -> HostConfig<TestPools> {
    let rack: FxRack<TestPools> = vec![Arc::new(
        MasterSlot::new(MasterFx::Sub).offer(MasterFx::Sub, ZeroWet),
    )];
    HostConfig::offline(pools())
        .master_fx(rack)
        .limiter(LimiterConfig::builder().ceiling(ceiling).build())
        .build()
}

fn dc(level: [f32; 2]) -> ([f32; 2], Tone, SourceLayout) {
    (level, Tone::Dc, SourceLayout::default())
}

#[kithara::test(native)]
fn three_peer_decks_share_one_master_and_independent_strips() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut rig = peers(
        dry_config(),
        Arc::clone(&prepared),
        [dc([0.24, 0.12]), dc([0.12, 0.24])],
    )
    .expect("the sampler and two instrument strips register");
    rig.host
        .set_limiter_enabled(false)
        .expect("the limiter leaves the dry sums alone");
    assert_ne!(rig.sampler.id(), rig.strips[0].id());
    assert_ne!(rig.strips[0].id(), rig.strips[1].id());

    let mixed = render_pcm(&mut rig.host, 0..16 * BLOCK);
    close(flat(&channel(tail(&mixed), 0)), 0.36);
    close(flat(&channel(tail(&mixed), 1)), 0.36);
    assert_eq!(prepared.load(Ordering::SeqCst), 2);

    let _muted = rig.strips[0]
        .post_mix(
            When::Next,
            DeckMixSettingsChange::Volume(FaderValue::from(0.0)),
        )
        .expect("the first fader takes its change");
    let muted = render_pcm(&mut rig.host, 16 * BLOCK..26 * BLOCK);
    close(flat(&channel(tail(&muted), 0)), 0.12);
    close(flat(&channel(tail(&muted), 1)), 0.24);
}

fn fader_window(send: bool) -> (Vec<f32>, Vec<f32>) {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut rig = peers(
        echo_config(),
        Arc::clone(&prepared),
        [dc([0.24, 0.12]), dc([0.12, 0.24])],
    )
    .expect("the peers register");
    rig.host
        .set_limiter_enabled(false)
        .expect("the limiter leaves the dry sums alone");
    if send {
        let ticket = rig.strips[1]
            .post_fx(
                When::Next,
                vec![DeckFxChange::Route {
                    unit: 0,
                    value: RouteKnob::checked(-1.0).expect("unity send"),
                }],
            )
            .expect("send admission");
        crate::session::protocol::settle(ticket)
            .map_err(PlayError::from)
            .expect("send accepted");
    }
    let before = render_pcm(&mut rig.host, 0..16 * BLOCK);
    let ticket = rig.strips[1]
        .post_mix(
            When::Next,
            DeckMixSettingsChange::Volume(FaderValue::from(0.0)),
        )
        .expect("fader admission");
    crate::session::protocol::settle(ticket)
        .map_err(PlayError::from)
        .expect("fader accepted");
    let after = render_pcm(&mut rig.host, 16 * BLOCK..27 * BLOCK);
    assert_eq!(prepared.load(Ordering::SeqCst), 2);
    assert!(!rig.host.is_empty());
    (before, after)
}

#[kithara::test(native)]
fn closing_one_fader_preserves_shared_tails_and_other_dry_signals() {
    let (dry_before, dry_after) = fader_window(false);
    let (wet_before, wet_after) = fader_window(true);
    close(flat(&channel(tail(&dry_before), 0)), 0.36);
    assert!(
        flat(&channel(tail(&wet_before), 0)) > 0.36 + 1e-6,
        "the shared return adds its tail above the dry sum"
    );
    let first = 2 * BLOCK as usize;
    assert!(
        wet_after[..first]
            .iter()
            .zip(&dry_after[..first])
            .any(|(wet, dry)| wet - dry > 1e-6),
        "the admitted tail rings after its fader closes"
    );
    close(flat(&channel(tail(&wet_after), 0)), 0.24);
    close(flat(&channel(tail(&wet_after), 1)), 0.12);
    assert_eq!(tail(&wet_after), tail(&dry_after));
}

#[kithara::test(native)]
fn equal_latency_impulses_reach_the_limiter_once() {
    let mut rig = peers(
        HostConfig::offline(pools())
            .limiter(
                LimiterConfig::builder()
                    .ceiling(Ceiling::try_from(0.4).expect("a ceiling below the mixed level"))
                    .build(),
            )
            .build(),
        Arc::new(AtomicUsize::new(0)),
        [
            ([0.25, 0.25], Tone::Impulse, SourceLayout::default()),
            ([0.25, 0.25], Tone::Impulse, SourceLayout::default()),
        ],
    )
    .expect("two equal strips register");
    let limited = render_pcm(&mut rig.host, 0..16 * BLOCK);
    close(peak(&channel(&limited, 0)), 0.4);
    close(peak(&channel(&limited, 1)), 0.4);
    let reduction = rig.host.take_limiter_reduction();
    assert!(
        reduction > 0.0,
        "the master limiter reduced once: {reduction}"
    );
}

#[kithara::test(native)]
fn bypass_skips_master_fx_but_remains_limited() {
    let mut bypassed = peers(
        master_zeroing_config(Ceiling::try_from(0.2).expect("a ceiling below the dry level")),
        Arc::new(AtomicUsize::new(0)),
        [
            (
                [0.25, 0.25],
                Tone::Dc,
                SourceLayout {
                    bypass: true,
                    ..SourceLayout::default()
                },
            ),
            dc([0.0, 0.0]),
        ],
    )
    .expect("the bypass strip registers");
    enable_master_slot(&bypassed.host);
    let limited = render_pcm(&mut bypassed.host, 0..16 * BLOCK);
    // The inter-sample detector reads a DC input a little above its level, so
    // the limiter holds it just under the ceiling.
    assert!((0.199..=0.2).contains(&flat(&channel(tail(&limited), 0))));
    assert!((0.199..=0.2).contains(&flat(&channel(tail(&limited), 1))));

    let mut stripped = peers(
        master_zeroing_config(Ceiling::try_from(0.2).expect("a ceiling below the dry level")),
        Arc::new(AtomicUsize::new(0)),
        [dc([0.25, 0.25]), dc([0.0, 0.0])],
    )
    .expect("the stripped strip registers");
    enable_master_slot(&stripped.host);
    let silenced = render_pcm(&mut stripped.host, 0..16 * BLOCK);
    close(flat(&channel(tail(&silenced), 0)), 0.0);
    close(flat(&channel(tail(&silenced), 1)), 0.0);
}

fn phase_rig(prepared: Arc<AtomicUsize>) -> Peers {
    let rig = peers(
        dry_config(),
        prepared,
        [
            ([0.25, 0.25], Tone::Square, SourceLayout::default()),
            ([0.25, 0.25], Tone::Square, SourceLayout::default()),
        ],
    )
    .expect("the sampler and two instruments register");
    rig.host
        .set_limiter_enabled(false)
        .expect("the limiter leaves the phase alone");
    rig
}

#[kithara::test(native)]
fn player_seek_and_stop_do_not_restart_instrument_phase() {
    let reference_prepared = Arc::new(AtomicUsize::new(0));
    let mut reference = phase_rig(Arc::clone(&reference_prepared));
    let _steady = render_pcm(&mut reference.host, 0..8 * BLOCK);
    let uninterrupted = render_pcm(&mut reference.host, 8 * BLOCK..16 * BLOCK);
    assert_ne!(
        uninterrupted[0],
        uninterrupted[2 * 3],
        "the instruments carry a phase"
    );
    assert_eq!(reference_prepared.load(Ordering::SeqCst), 2);

    let operated_prepared = Arc::new(AtomicUsize::new(0));
    let mut operated = phase_rig(Arc::clone(&operated_prepared));
    let sampler = operated.sampler.control().clone();
    let _track = sampler
        .append("file:///unopened.wav")
        .expect("the player admits its own track");
    let _steady = render_pcm(&mut operated.host, 0..8 * BLOCK);
    let _ = sampler.seek(1.0);
    sampler.pause();
    sampler.clear().expect("the player releases its track");
    let after = render_pcm(&mut operated.host, 8 * BLOCK..16 * BLOCK);
    assert_eq!(tail(&uninterrupted), tail(&after));
    assert_eq!(operated_prepared.load(Ordering::SeqCst), 2);
}

#[kithara::test(native)]
fn direct_sampler_and_instrument_registration_remain_independent() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut rig = peers(
        dry_config(),
        Arc::clone(&prepared),
        [dc([0.25, 0.25]), dc([0.25, 0.25])],
    )
    .expect("the sampler and two instruments register");
    rig.host
        .set_limiter_enabled(false)
        .expect("the limiter leaves the dry sums alone");
    let mut buffer =
        PlanarBuffer::new(&pools(), AudioSpec::mono(RATE), FrameCount::new(16_384)).expect("bank");
    buffer.channel_mut(0).expect("mono").fill(0.125);
    let clip = Clip::try_new(Arc::new(buffer)).expect("resident clip");
    let sampler = Sampler::new(
        SamplerConfig::builder()
            .initial_slots(vec![Some(clip.into())])
            .horizon(NonZeroUsize::new(448).expect("horizon"))
            .build(),
    )
    .expect("sampler");
    let mut direct = rig
        .host
        .insert_sampler(sampler)
        .expect("direct sampler registration");
    let baseline = render_pcm(&mut rig.host, 0..8 * BLOCK);
    close(flat(&channel(tail(&baseline), 0)), 0.5);

    let mut batch = direct.batch();
    batch.start(Start::new(SlotId(0))).expect("resident voice");
    let seq = batch.submit_next().expect("voice admission");
    let sounding = render_pcm(&mut rig.host, 8 * BLOCK..16 * BLOCK);
    assert!(direct.receipts().any(|receipt| {
        receipt.seq() == seq && matches!(receipt.outcome(), Outcome::Applied { .. })
    }));
    assert!(peak(&channel(tail(&sounding), 0)) > 0.5 + 1e-6);

    let ticket = rig.host.remove_sampler(&direct).expect("release");
    assert!(matches!(
        ticket.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(()))
    ));
    assert!(matches!(direct.resume(), Err(crate::SamplerError::Retired)));

    let after = render_pcm(&mut rig.host, 16 * BLOCK..24 * BLOCK);
    assert_eq!(tail(&baseline), tail(&after));
    let ticket = rig.strips[0]
        .post_mix(
            When::Next,
            DeckMixSettingsChange::Volume(FaderValue::from(0.0)),
        )
        .expect("surviving instrument");
    crate::session::protocol::settle(ticket)
        .map_err(PlayError::from)
        .expect("surviving fader");
    let survivor = render_pcm(&mut rig.host, 24 * BLOCK..34 * BLOCK);
    close(flat(&channel(tail(&survivor), 0)), 0.25);
    close(flat(&channel(tail(&survivor), 1)), 0.25);
    assert_eq!(prepared.load(Ordering::SeqCst), 2);
}
