use std::{
    num::NonZeroU32,
    sync::atomic::{AtomicU64, Ordering},
    task::Waker,
};

use kithara_bufpool::PoolRegion;
use kithara_command::{Live, When};
use kithara_effects::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxPrepareError,
    FxSlot, FxSlotParam, LimiterConfig, MasterFx, MasterSlot,
};
use kithara_platform::sync::{Arc, Mutex, mpsc};
use kithara_play::{
    DeckPass, FxSlotAddress::Rack, FxSlotChange, HostedDeck, Outbox, PlayError, PlayWorker,
    PlayWorkerConfig, TrackReceipt,
};
use kithara_render::rt::DeckMixerConfig;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_warp::BeatGridId;

use crate::{
    HostCommand, HostCore, HostOwner, HostSettings,
    rt::{FxRack, SessionOutput},
    session::{
        decks::{DeckInbox, DeckMsg},
        graph,
        state::{
            DeviceBackend, HostRoot, OutputPhase, RootView, SessionBufferConfig, SessionState,
            SessionStream,
        },
    },
};

const OFFLINE_BLOCK: usize = 512;

#[derive(Clone, Copy)]
struct Silent;

impl DeckEffect for Silent {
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

impl FxSlot<TestPools> for Silent {
    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(Self))
    }
}

struct QuietDeck {
    worker: PlayWorker<TestPools>,
}

impl QuietDeck {
    fn new() -> Self {
        Self {
            worker: PlayWorker::new(PlayWorkerConfig::builder(pools()).build()),
        }
    }
}

impl HostedDeck<TestPools> for QuietDeck {
    fn close(&mut self, _: &mut Outbox<'_>) -> Result<(), PlayError> {
        Ok(())
    }

    fn drain(&mut self, _: DeckPass<'_>, _: &mut Outbox<'_>) {}

    fn hold(&mut self, _: Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::default()
    }

    fn release(&mut self) {}

    fn settle(&mut self, _: TrackReceipt<'_>, _: DeckPass<'_>, _: &mut Outbox<'_>) {}

    fn tick(&mut self, _: DeckPass<'_>, _: &mut Outbox<'_>) {}

    fn wants_output(&self) -> bool {
        false
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        Some(&self.worker)
    }
}

struct RackHost {
    owner: HostCore<TestPools, QuietDeck>,
    _messages: mpsc::Receiver<DeckMsg>,
}

impl RackHost {
    fn new() -> Self {
        Self::with_rack_and_rates(44_100, 44_100, vec![Arc::new(Silent)])
    }

    fn settle(&mut self) {
        self.owner.begin_pass();
        self.owner.pass();
    }

    fn with_rack_and_rates(requested_hz: u32, actual_hz: u32, fx_rack: FxRack<TestPools>) -> Self {
        Self::with_slots_and_rates(requested_hz, actual_hz, fx_rack, Vec::new())
    }

    fn with_slots_and_rates(
        requested_hz: u32,
        actual_hz: u32,
        fx_rack: FxRack<TestPools>,
        master_fx: FxRack<TestPools>,
    ) -> Self {
        let rate = NonZeroU32::new(requested_hz).expect("fixture rate");
        let root = HostRoot::new(BeatGridId::allocate().expect("fixture grid"), rate);
        let settings = HostSettings::builder().sample_rate(rate).build();
        let root_view = RootView::new(&root, settings);
        let state = SessionState::<DeviceBackend, TestPools>::new(
            root,
            root_view,
            SessionBufferConfig::default(),
            SessionOutput::new(
                LimiterConfig::default(),
                fx_rack,
                master_fx,
                crate::consts::DEFAULT_MAX_SAMPLE_RATE,
                rate,
                pools(),
            )
            .expect("fixture output"),
            Live::new(settings).expect("fixture settings"),
            crate::HostConfig::builder(pools())
                .settings(settings)
                .build()
                .channel_config(),
            move |context, _requested, decks, _previous, _output_device| {
                crate::session::offline::mock::start(context, actual_hz, decks)
            },
        );
        let (sender, messages) = mpsc::channel();
        let inbox = Arc::new(Inbox(Mutex::new(sender)));
        Self {
            owner: HostCore::new(state, inbox),
            _messages: messages,
        }
    }
}

struct Inbox(Mutex<mpsc::Sender<DeckMsg>>);

impl DeckInbox for Inbox {
    fn post(&self, message: DeckMsg) -> Result<(), PlayError> {
        self.0.lock().send(message).map_err(|_| PlayError::Closed)
    }
}

fn suspend_output(host: &mut RackHost) {
    graph::idle(&mut host.owner.session).expect("running output suspends");
    host.owner.session.output_phase = OutputPhase::Suspended;
    host.owner.session.stream_activity = crate::session::activity::StreamActivity::default();
    host.owner.session.publish_root();
}

fn render_quiet(host: &mut RackHost, position: u64) {
    let mut output = vec![0.0; OFFLINE_BLOCK * 2];
    host.owner
        .render_offline(position, OFFLINE_BLOCK, &mut output)
        .expect("quiet render stays prepared");
}

#[kithara::test]
fn closing_the_last_deck_of_a_suspended_fx_rack_idles_without_a_restart() {
    let mut host = RackHost::new();
    let id = BeatGridId::allocate().expect("deck");
    host.owner
        .apply(HostCommand::Register {
            id,
            deck: Box::new(QuietDeck::new()),
        })
        .expect("deck joins the rack");
    assert!(
        !host.owner.session.session_send_node_ids.is_empty(),
        "the rack installs a shared send"
    );
    suspend_output(&mut host);
    assert_eq!(host.owner.session.output_phase, OutputPhase::Suspended);
    assert!(host.owner.session.stream.is_none());
    assert!(host.owner.session.ctx.is_some());

    host.owner
        .apply(HostCommand::Close(id))
        .expect("the last deck closes");
    assert_eq!(
        host.owner.session.output_phase,
        OutputPhase::Idle,
        "closing the last deck while output is suspended and the FX rack is nonempty idles it"
    );
    host.settle();
    assert_eq!(
        host.owner.session.output_phase,
        OutputPhase::Idle,
        "the pass after close must not raise RestartFailed(NoContext)"
    );
    host.settle();
    assert_eq!(
        host.owner.session.output_phase,
        OutputPhase::Idle,
        "a later pass must not raise RestartFailed(NoContext)"
    );
}

#[kithara::test]
fn an_offline_fx_rack_with_no_decks_stays_prepared_through_quiet_renders() {
    const QUIET_RENDERS: u64 = 4;

    let mut host = RackHost::new();
    host.owner.prepare_offline().expect("prepare");
    assert!(
        matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
        "prepare installs the offline stream"
    );
    assert!(
        !host.owner.session.session_send_node_ids.is_empty(),
        "the rack installs a shared send before any deck"
    );
    host.settle();
    assert!(
        host.owner.session.ctx.is_some()
            && matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
        "a pass before any render drops the prepared rack: phase={:?} stream={} ctx={}",
        host.owner.session.output_phase,
        host.owner.session.stream.is_some(),
        host.owner.session.ctx.is_some()
    );
    for index in 0..QUIET_RENDERS {
        render_quiet(
            &mut host,
            index * u64::try_from(OFFLINE_BLOCK).expect("block"),
        );
        host.settle();
        assert!(
            host.owner.session.ctx.is_some()
                && matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
            "quiet render {index} drops the prepared rack: phase={:?}",
            host.owner.session.output_phase
        );
    }
    assert!(
        matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
        "quiet renders drop the prepared offline stream"
    );
    assert!(
        host.owner.session.ctx.is_some(),
        "quiet renders drop the prepared offline context"
    );
    render_quiet(
        &mut host,
        QUIET_RENDERS * u64::try_from(OFFLINE_BLOCK).expect("block"),
    );
}

struct RateDelayProbeEffect {
    params: Vec<FxParamDescriptor>,
    delivered: Arc<AtomicU64>,
}

impl DeckEffect for RateDelayProbeEffect {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.params
    }

    fn process(&mut self, _: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for channel in wet {
            channel.fill(0.0);
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, change: FxParamChange) {
        if change.index == 0 {
            self.delivered
                .store(change.value.to_bits(), Ordering::Relaxed);
        }
    }

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

struct RateDelayProbe {
    descriptor: FxParamDescriptor,
    initial_rate: NonZeroU32,
    delivered: Arc<AtomicU64>,
}

impl RateDelayProbe {
    fn new(initial_rate: NonZeroU32, delivered: Arc<AtomicU64>) -> Self {
        let descriptor = FxParamDescriptor::checked(
            1.0..=192_000.0,
            FxParamUnit::Frames,
            Some(FxParamMapping::Linear),
        )
        .expect("probe descriptor");
        Self {
            descriptor,
            initial_rate,
            delivered,
        }
    }

    fn params_for(&self, rate: NonZeroU32) -> Vec<FxSlotParam> {
        let delay = (f64::from(rate.get()) * 0.375).round();
        vec![FxSlotParam::checked(self.descriptor.clone(), delay).expect("probe default")]
    }
}

impl FxSlot<TestPools> for RateDelayProbe {
    fn parameters(&self) -> Vec<FxSlotParam> {
        self.params_for(self.initial_rate)
    }

    fn parameters_at(&self, rate: NonZeroU32) -> Vec<FxSlotParam> {
        self.params_for(rate)
    }

    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(RateDelayProbeEffect {
            params: vec![self.descriptor.clone()],
            delivered: Arc::clone(&self.delivered),
        }))
    }
}

#[kithara::test]
fn production_fx2_delay_initializes_from_negotiated_rate_and_preserves_user_override() {
    let requested = NonZeroU32::new(44_100).expect("requested rate");
    let rack = crate::production_fx_rack(requested, crate::consts::DEFAULT_MAX_SAMPLE_RATE);
    let mut host = RackHost::with_rack_and_rates(44_100, 48_000, rack);
    assert_eq!(
        host.owner.session.root_view.fx_snapshot().value(Rack(1), 0),
        Some(16_538.0),
        "before activation, FX2 delay reflects the requested rate"
    );
    host.owner.prepare_offline().expect("prepare at 48 kHz");
    assert_eq!(
        host.owner.session.root_view.fx_snapshot().value(Rack(1), 0),
        Some(18_000.0),
        "first activation initializes FX2 default delay to 375 ms at negotiated 48 kHz"
    );
    assert_eq!(
        host.owner.session.fx_values.value(Rack(1), 0),
        Some(18_000.0)
    );

    let rack = crate::production_fx_rack(requested, crate::consts::DEFAULT_MAX_SAMPLE_RATE);
    let mut custom = RackHost::with_rack_and_rates(44_100, 48_000, rack);
    let admission = custom
        .owner
        .apply(HostCommand::Fx {
            at: When::Next,
            changes: vec![FxSlotChange::new(Rack(1), 0, 12_345.0)],
        })
        .expect("explicit FX2 delay before activation");
    assert_eq!(admission, None);
    let view = &custom.owner.session.root_view;
    assert!(view.unsettled().is_empty());
    let direct = view.fx_snapshot();
    let time = direct.parameter(Rack(1), 0).expect("Delay TIME");
    assert_eq!(time.value(), 12_345.0);
    assert_eq!(time.authority(), None);
    custom.owner.prepare_offline().expect("prepare at 48 kHz");
    assert_eq!(
        custom
            .owner
            .session
            .root_view
            .fx_snapshot()
            .value(Rack(1), 0),
        Some(12_345.0),
        "first activation preserves an explicit user FX2 delay"
    );
    assert_eq!(
        custom.owner.session.fx_values.value(Rack(1), 0),
        Some(12_345.0)
    );
}

#[kithara::test]
fn first_activation_syncs_negotiated_default_and_user_override_to_rt_store() {
    let requested = NonZeroU32::new(44_100).expect("requested rate");
    let delivered = Arc::new(AtomicU64::new(f64::NAN.to_bits()));
    let probe: FxRack<TestPools> = vec![Arc::new(RateDelayProbe::new(
        requested,
        Arc::clone(&delivered),
    ))];
    let mut host = RackHost::with_rack_and_rates(44_100, 48_000, probe);
    host.owner.prepare_offline().expect("prepare at 48 kHz");
    render_quiet(&mut host, 0);
    let delivered_value = f64::from_bits(delivered.load(Ordering::Relaxed));
    assert_eq!(
        (!delivered_value.is_nan()).then_some(delivered_value),
        Some(18_000.0),
        "RT FX slot store receives the negotiated-rate default synchronously on first activation"
    );

    let custom_delivered = Arc::new(AtomicU64::new(f64::NAN.to_bits()));
    let custom_probe: FxRack<TestPools> = vec![Arc::new(RateDelayProbe::new(
        requested,
        Arc::clone(&custom_delivered),
    ))];
    let mut custom = RackHost::with_rack_and_rates(44_100, 48_000, custom_probe);
    custom
        .owner
        .apply(HostCommand::Fx {
            at: When::Next,
            changes: vec![FxSlotChange::new(Rack(0), 0, 12_345.0)],
        })
        .expect("explicit delay before activation");
    custom.owner.prepare_offline().expect("prepare at 48 kHz");
    render_quiet(&mut custom, 0);
    let custom_value = f64::from_bits(custom_delivered.load(Ordering::Relaxed));
    assert_eq!(
        (!custom_value.is_nan()).then_some(custom_value),
        Some(12_345.0),
        "RT FX slot store preserves the explicit user value on first activation"
    );
}

#[kithara::test]
#[case::applied(false)]
#[case::refused_late(true)]
fn a_session_fx_batch_stays_unsettled_until_its_final_answer(#[case] late: bool) {
    const FIRST: f64 = 12_345.0;
    let rate = NonZeroU32::new(44_100).expect("fixture: nonzero rate");
    let slot: Arc<dyn FxSlot<TestPools>> = Arc::new(RateDelayProbe::new(rate, Arc::default()));
    let mut host = RackHost::with_rack_and_rates(44_100, 44_100, vec![slot; 2]);
    host.owner.prepare_offline().expect("fixture: offline rack");
    let mut position = 0;
    let mut render = |host: &mut RackHost, blocks: u64| {
        for _ in 0..blocks {
            render_quiet(host, position);
            position += u64::try_from(OFFLINE_BLOCK).expect("fixture: block fits u64");
        }
    };
    render(&mut host, 1);
    host.settle();
    let before = host.owner.session.root_view.fx_snapshot().value(Rack(0), 0);

    host.owner.begin_pass();
    let clock = host.owner.clock().expect("fixture: rendered clock");
    let mut submit = |at, index| {
        host.owner
            .apply(HostCommand::Fx {
                at,
                changes: vec![FxSlotChange::new(Rack(index), 0, FIRST)],
            })
            .expect("fixture: valid FX batch")
            .expect("fixture: queued edit")
    };
    let edits = [
        submit(When::At(clock.now + clock.delivery), 0),
        submit(When::Next, 1),
    ];
    assert_eq!(host.owner.session.root_view.unsettled(), edits);
    if late {
        render(&mut host, 4);
    }
    host.owner.pass();
    assert_eq!(host.owner.session.root_view.unsettled(), edits);

    render(&mut host, 4);
    host.owner.begin_pass();
    let root = &host.owner.session.root_view;
    let rack = root.fx_snapshot();
    let expected = if late { before } else { Some(FIRST) };
    assert_eq!(rack.value(Rack(0), 0), expected);
    assert_eq!(rack.value(Rack(1), 0), Some(FIRST));
    assert_eq!(root.unsettled(), edits);
    assert_eq!(host.owner.session.unsettled, edits);
    host.owner.pass();
    assert_eq!(host.owner.session.root_view.fx_snapshot(), rack);
    assert!(host.owner.session.root_view.unsettled().is_empty());
}

/// Each number is the upper bound of one parameter.
struct SchemaProbe {
    declared: &'static [f64],
    negotiated: &'static [f64],
    prepared: &'static [f64],
    delivered: Arc<AtomicU64>,
}

impl SchemaProbe {
    fn domains(ends: &[f64]) -> impl Iterator<Item = FxParamDescriptor> {
        let domain = |end: &f64| {
            let linear = Some(FxParamMapping::Linear);
            FxParamDescriptor::checked(0.0..=*end, FxParamUnit::Ratio, linear).expect("a domain")
        };
        ends.iter().map(domain)
    }

    fn params(ends: &[f64]) -> Vec<FxSlotParam> {
        let param = |domain: FxParamDescriptor| {
            let half = domain.range().end() / 2.0;
            FxSlotParam::checked(domain, half).expect("a value within its domain")
        };
        Self::domains(ends).map(param).collect()
    }
}

impl FxSlot<TestPools> for SchemaProbe {
    fn parameters(&self) -> Vec<FxSlotParam> {
        Self::params(self.declared)
    }

    fn parameters_at(&self, _: NonZeroU32) -> Vec<FxSlotParam> {
        Self::params(self.negotiated)
    }

    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(RateDelayProbeEffect {
            params: Self::domains(self.prepared).collect(),
            delivered: Arc::clone(&self.delivered),
        }))
    }
}

#[kithara::test]
fn first_activation_refuses_negotiated_defaults_outside_the_declared_schema() {
    const ONE: &[f64] = &[1.0];
    const TWO: &[f64] = &[1.0, 1.0];
    const TEN: &[f64] = &[10.0];
    let delivered = Arc::new(AtomicU64::new(f64::NAN.to_bits()));
    let probe = |[declared, negotiated, prepared]: [&'static [f64]; 3]| SchemaProbe {
        declared,
        negotiated,
        prepared,
        delivered: Arc::clone(&delivered),
    };
    let menu = |sub, drive| -> FxRack<TestPools> {
        let slot = MasterSlot::new(MasterFx::Sub).offer(MasterFx::Sub, probe(sub));
        vec![Arc::new(slot.offer(MasterFx::Drive, probe(drive)))]
    };
    let rack: FxRack<TestPools> = vec![Arc::new(probe([ONE, TEN, ONE]))];
    let master_rate = "FX master slot 0 parameters at the negotiated rate";
    for (rack, master, reason) in [
        (
            rack,
            Vec::new(),
            "FX rack slot 0 parameters at the negotiated rate",
        ),
        (
            vec![],
            menu([TWO, TWO, ONE], [ONE, ONE, TWO]),
            "FX choice Sub",
        ),
        (
            vec![],
            menu([TWO, ONE, TWO], [ONE, TWO, ONE]),
            "FX choice Sub",
        ),
        (
            vec![],
            menu([TWO, ONE, ONE], [ONE, TWO, TWO]),
            "FX choice Sub",
        ),
        (vec![], menu([ONE; 3], [ONE, TEN, ONE]), master_rate),
        (vec![], menu([ONE; 3], [ONE, ONE, TEN]), "FX choice Drive"),
    ] {
        let mut host = RackHost::with_slots_and_rates(44_100, 48_000, rack, master);
        let declared = host.owner.session.fx_values.clone();
        let refused = host.owner.prepare_offline().expect_err(reason);
        assert!(refused.to_string().contains(reason), "{refused}");
        assert_eq!(host.owner.session.fx_values, declared, "{reason}");
        assert!(
            f64::from_bits(delivered.load(Ordering::Relaxed)).is_nan(),
            "no processor receives a value"
        );
    }
}
