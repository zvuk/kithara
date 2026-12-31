use std::{
    num::NonZeroU32,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use kithara_bufpool::PoolRegion;
use kithara_command::When;
use kithara_effects::{
    Ceiling, DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, LimiterConfig,
    MasterFx, MasterSlot,
};
use kithara_output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError};
use kithara_platform::CancelScope;
use kithara_play::{
    DeckMixSettingsChange, DeckMixerConfig, DeckSource, PlayError, PlayWorker, PlayWorkerConfig,
    ResourcePrep, SourceLayout, StreamShape,
};
use kithara_queue::{Queue, QueueConfig};
use kithara_signal::{AudioSpec, FaderValue, SessionFrame};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_warp::RenderContext;

use crate::{Host, HostConfig, HostOwned, InstrumentDeck, PrepareInstrument, rt::FxRack};

/// The offline session rate; `HostConfig::offline` keeps it unless overridden.
const RATE: NonZeroU32 = match NonZeroU32::new(44_100) {
    Some(value) => value,
    None => unreachable!(),
};
const BLOCK: u64 = 512;
const TAIL: usize = 4 * BLOCK as usize * 2;

struct Dc {
    level: [f32; 2],
}

impl DeckSource for Dc {
    fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        _context: Option<&RenderContext<'_>>,
        bypass: Option<[&mut [f32]; 2]>,
    ) -> bool {
        for index in range.clone() {
            bus[0][index] = self.level[0];
            bus[1][index] = self.level[1];
        }
        if let Some([left, right]) = bypass {
            for index in range {
                left[index] = self.level[0];
                right[index] = self.level[1];
            }
        }
        self.level != [0.0; 2]
    }

    fn release_notes(&mut self, _at: SessionFrame) {}
}

struct Strip {
    level: [f32; 2],
    layout: SourceLayout,
    prepared: Arc<AtomicUsize>,
}

impl PrepareInstrument<TestPools, ()> for Strip {
    type Source = Dc;

    fn prepare(
        self,
        _sequencer: (),
        _shape: StreamShape,
        _pools: &PoolRegion<TestPools>,
    ) -> Result<(Dc, SourceLayout), PlayError> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        Ok((Dc { level: self.level }, self.layout))
    }
}

struct Peers {
    host: Host<TestPools>,
    sampler: HostOwned<Queue<TestPools>>,
    strips: [HostOwned<InstrumentDeck<(), Strip>>; 2],
}

fn strip(
    level: [f32; 2],
    layout: SourceLayout,
    prepared: Arc<AtomicUsize>,
) -> Result<InstrumentDeck<(), Strip>, PlayError> {
    let config = DeckMixerConfig::builder().slots(0usize).build();
    InstrumentDeck::try_new(
        (),
        Strip {
            level,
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
    strips: [([f32; 2], SourceLayout); 2],
) -> Result<Peers, PlayError> {
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut host = Host::new(config)?;
    let prep = ResourcePrep::builder().worker(worker).build();
    let sampler = host.insert(Queue::new(QueueConfig::builder().prep(prep).build()))?;
    let [(left, left_layout), (right, right_layout)] = strips;
    let left = host.insert(strip(left, left_layout, Arc::clone(&prepared))?)?;
    let right = host.insert(strip(right, right_layout, prepared))?;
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

fn master_zeroing_config(ceiling: Ceiling) -> HostConfig<TestPools> {
    let rack: FxRack<TestPools> = vec![kithara_platform::sync::Arc::new(
        MasterSlot::new(MasterFx::Sub).offer(MasterFx::Sub, ZeroWet),
    )];
    HostConfig::offline(pools())
        .master_fx(rack)
        .limiter(LimiterConfig::builder().ceiling(ceiling).build())
        .build()
}

#[kithara::test(native)]
fn three_peer_decks_share_one_master_and_independent_strips() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut rig = peers(
        dry_config(),
        Arc::clone(&prepared),
        [
            ([0.24, 0.12], SourceLayout::default()),
            ([0.12, 0.24], SourceLayout::default()),
        ],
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
    let muted = render_pcm(&mut rig.host, 16 * BLOCK..24 * BLOCK);
    close(flat(&channel(tail(&muted), 0)), 0.12);
    close(flat(&channel(tail(&muted), 1)), 0.24);
}

#[kithara::test(native)]
fn closing_one_fader_preserves_shared_tails_and_other_dry_signals() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut rig = peers(
        dry_config(),
        Arc::clone(&prepared),
        [
            ([0.24, 0.12], SourceLayout::default()),
            ([0.12, 0.24], SourceLayout::default()),
        ],
    )
    .expect("the sampler and two instrument strips register");
    rig.host
        .set_limiter_enabled(false)
        .expect("the limiter leaves the dry sums alone");
    let _muted = rig.strips[1]
        .post_mix(
            When::Next,
            DeckMixSettingsChange::Volume(FaderValue::from(0.0)),
        )
        .expect("the second fader takes its change");
    let _settle = render_pcm(&mut rig.host, 0..8 * BLOCK);
    let before = render_pcm(&mut rig.host, 8 * BLOCK..16 * BLOCK);
    close(flat(&channel(tail(&before), 0)), 0.24);
    close(flat(&channel(tail(&before), 1)), 0.12);

    rig.host
        .remove(&rig.strips[1])
        .expect("the second fader closes");
    let after = render_pcm(&mut rig.host, 16 * BLOCK..24 * BLOCK);
    assert_eq!(tail(&before), tail(&after));
    assert!(
        !rig.host.is_empty(),
        "the surviving strip keeps the master busy"
    );
    assert_eq!(prepared.load(Ordering::SeqCst), 2);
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
        [([0.25, 0.25], SourceLayout::default()); 2],
    )
    .expect("two equal strips register");
    let limited = render_pcm(&mut rig.host, 0..16 * BLOCK);
    close(flat(&channel(tail(&limited), 0)), 0.4);
    close(flat(&channel(tail(&limited), 1)), 0.4);
    let reduction = rig.host.take_limiter_reduction();
    assert!(
        reduction.is_positive(),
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
                SourceLayout {
                    bypass: true,
                    ..SourceLayout::default()
                },
            ),
            ([0.0, 0.0], SourceLayout::default()),
        ],
    )
    .expect("the bypass strip registers");
    let limited = render_pcm(&mut bypassed.host, 0..16 * BLOCK);
    close(flat(&channel(tail(&limited), 0)), 0.2);
    close(flat(&channel(tail(&limited), 1)), 0.2);

    let mut stripped = peers(
        master_zeroing_config(Ceiling::try_from(0.2).expect("a ceiling below the dry level")),
        Arc::new(AtomicUsize::new(0)),
        [
            ([0.25, 0.25], SourceLayout::default()),
            ([0.0, 0.0], SourceLayout::default()),
        ],
    )
    .expect("the stripped strip registers");
    let silenced = render_pcm(&mut stripped.host, 0..16 * BLOCK);
    close(flat(&channel(tail(&silenced), 0)), 0.0);
    close(flat(&channel(tail(&silenced), 1)), 0.0);
}

#[kithara::test(native)]
fn player_seek_and_stop_do_not_restart_instrument_phase() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut rig = peers(
        dry_config(),
        Arc::clone(&prepared),
        [([0.25, 0.25], SourceLayout::default()); 2],
    )
    .expect("the sampler and two instruments register");
    rig.host
        .set_limiter_enabled(false)
        .expect("the limiter leaves the phase alone");
    let sampler = rig.sampler.control().clone();
    let _track = sampler
        .append("file:///unopened.wav")
        .expect("the sampler admits its own track");
    let steady = render_pcm(&mut rig.host, 0..8 * BLOCK);
    let _ = sampler.seek(1.0);
    sampler.pause();
    let after = render_pcm(&mut rig.host, 8 * BLOCK..16 * BLOCK);
    assert_eq!(tail(&steady), tail(&after));
    assert_eq!(prepared.load(Ordering::SeqCst), 2);
}

#[kithara::test(native)]
fn direct_sampler_and_instrument_registration_remain_independent() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut rig = peers(
        dry_config(),
        Arc::clone(&prepared),
        [([0.25, 0.25], SourceLayout::default()); 2],
    )
    .expect("the sampler and two instruments register");
    rig.host
        .set_limiter_enabled(false)
        .expect("the limiter leaves the dry sums alone");
    assert_ne!(rig.sampler.id(), rig.strips[0].id());
    assert_ne!(rig.sampler.id(), rig.strips[1].id());
    let sampler = rig.sampler.control().clone();
    let _track = sampler
        .append("file:///unopened.wav")
        .expect("the sampler admits its own track");
    let before = render_pcm(&mut rig.host, 0..8 * BLOCK);
    rig.host.remove(&rig.sampler).expect("the sampler leaves");
    assert!(!rig.host.is_empty(), "the instruments stay mounted alone");
    let after = render_pcm(&mut rig.host, 8 * BLOCK..16 * BLOCK);
    assert_eq!(tail(&before), tail(&after));
    assert!(
        sampler.append("file:///unopened.wav").is_err(),
        "the closed sampler refuses further tracks"
    );
    assert_eq!(prepared.load(Ordering::SeqCst), 2);
}
