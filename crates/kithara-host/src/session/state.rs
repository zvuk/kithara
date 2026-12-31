use std::{mem, num::NonZeroU32};

use arc_swap::ArcSwap;
use firewheel::{
    FirewheelConfig,
    channel_config::ChannelCount,
    node::{AudioNode, NodeID},
};
use kithara_bufpool::HasPool;
use kithara_command::{Live, ScopeId, ScopedConfig, ScopedSender, Seq, When};
use kithara_config::ConfigOwner;
use kithara_events::EventBus;
use kithara_output::OutputGroup;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_play::{
    FxRackSnapshot, FxSlotAddress, FxSlotParamSnapshot, FxSlotRefusal, PlayError,
    SessionOutputView, SessionSampleRate, StreamShape,
};
use kithara_render::bridge::{DeckProtocol, FxCellChange};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_warp::{
    BeatGridId, BeatGridRevision, BeatGridSnapshot, BeatGridStamp, MapAxis, SessionAxis,
};
use ringbuf::HeapProd;
use tracing::{debug, warn};
use triple_buffer::Output;

use super::{
    activity::StreamActivity,
    cycle::{CycleLedger, CycleObservation},
    dispatch::{restart_stream, sample_rate, start_stream, stream_shape, trace_stream_info},
    graph::tap,
    protocol::{Admitted, SessionError, StartStreamFn},
    queue::HostProtocol,
    timeline::SessionTimeline,
    transport::{
        SessionGridGeneration, SessionInboxReturnNode, TransportObservation, install, install_fx,
    },
};
use crate::{
    DeckId, HostSettled,
    api::Tap,
    rt::{
        LimiterNode, LimiterReduction, MasterNode, MetronomeNode, SendNode, SessionLimiter,
        SessionOutput,
    },
    session::context::{FxActivationInit, SessionGraph},
    settings::HostSettings,
};

pub(crate) enum TapSlot {
    Requested(OutputGroup),
    Installed(NodeID),
    Retiring(NodeID),
}

#[derive(Default)]
pub(crate) struct Taps {
    master: Option<TapSlot>,
    output: Option<TapSlot>,
}

impl Taps {
    pub(crate) const fn has_any(&self) -> bool {
        self.master.is_some() || self.output.is_some()
    }

    pub(crate) fn slot(&mut self, tap: Tap) -> &mut Option<TapSlot> {
        match tap {
            Tap::Master => &mut self.master,
            Tap::Output => &mut self.output,
        }
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct HostRoot {
    #[field(get, vis = "pub(crate)")]
    grid: BeatGridSnapshot,
}

impl HostRoot {
    pub(crate) fn new(id: BeatGridId, sample_rate: NonZeroU32) -> Self {
        Self {
            grid: BeatGridSnapshot::unavailable(
                id,
                BeatGridRevision::first(),
                MapAxis::Session(SessionAxis::new(sample_rate, SessionEpoch::new(0))),
            ),
        }
    }

    pub(crate) fn id(&self) -> BeatGridId {
        self.grid.id()
    }

    pub(crate) fn publish(&mut self, grid: BeatGridSnapshot) {
        self.grid = grid;
    }

    pub(crate) fn publish_unavailable(
        &mut self,
        stamp: BeatGridStamp,
        sample_rate: NonZeroU32,
        epoch: SessionEpoch,
    ) {
        self.publish(BeatGridSnapshot::unavailable(
            stamp.grid_id(),
            stamp.revision(),
            MapAxis::Session(SessionAxis::new(sample_rate, epoch)),
        ));
    }
}

struct RootSnapshot {
    decks: Box<[BeatGridId]>,
    fx: FxRackSnapshot,
    grid: BeatGridSnapshot,
    output_device: crate::OutputDeviceSnapshot,
    settings: HostSettings,
    unsettled: Vec<Seq>,
}

#[derive(Clone)]
pub(crate) struct RootView {
    root: Arc<ArcSwap<RootSnapshot>>,
    pub(crate) output: SessionOutputView,
    reduction: LimiterReduction,
}

impl RootView {
    pub(crate) fn new(root: &HostRoot, settings: HostSettings) -> Self {
        Self {
            root: Arc::new(ArcSwap::from_pointee(RootSnapshot {
                decks: Box::default(),
                fx: FxRackSnapshot::default(),
                grid: root.grid.clone(),
                output_device: crate::OutputDeviceSnapshot::default(),
                settings,
                unsettled: Vec::new(),
            })),
            output: SessionOutputView::new(settings.sample_rate()),
            reduction: LimiterReduction::default(),
        }
    }

    pub(crate) fn take_limiter_reduction(&self) -> f32 {
        self.reduction.take()
    }

    pub(crate) fn output_device(&self) -> crate::OutputDeviceSnapshot {
        self.root.load().output_device.clone()
    }

    pub(crate) fn holds(&self, grid_id: BeatGridId) -> bool {
        self.root.load().decks.contains(&grid_id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.root.load().decks.is_empty()
    }

    fn publish(
        &self,
        root: &HostRoot,
        settings: HostSettings,
        stream_shape: Option<StreamShape>,
        sample_rate: SessionSampleRate,
        output_device: &crate::OutputDeviceSnapshot,
        unsettled: &[Seq],
    ) {
        {
            let snapshot = self.root.load();
            if snapshot.settings != settings
                || snapshot.grid != root.grid
                || snapshot.output_device != *output_device
                || snapshot.unsettled != unsettled
            {
                let next = RootSnapshot {
                    decks: snapshot.decks.clone(),
                    fx: snapshot.fx.clone(),
                    grid: root.grid.clone(),
                    output_device: output_device.clone(),
                    settings,
                    unsettled: unsettled.to_vec(),
                };
                drop(snapshot);
                self.root.store(Arc::new(next));
            }
        }
        self.output.publish(sample_rate, stream_shape);
    }

    pub(crate) fn publish_decks(&self, decks: impl Iterator<Item = BeatGridId> + Clone) {
        let snapshot = self.root.load();
        if decks.clone().eq(snapshot.decks.iter().copied()) {
            return;
        }
        let next = RootSnapshot {
            decks: decks.collect(),
            fx: snapshot.fx.clone(),
            grid: snapshot.grid.clone(),
            output_device: snapshot.output_device.clone(),
            settings: snapshot.settings,
            unsettled: snapshot.unsettled.clone(),
        };
        drop(snapshot);
        self.root.store(Arc::new(next));
    }

    pub(crate) fn publish_fx(&self, fx: &FxRackSnapshot) {
        let snapshot = self.root.load();
        if &snapshot.fx == fx {
            return;
        }
        let next = RootSnapshot {
            decks: snapshot.decks.clone(),
            fx: fx.clone(),
            grid: snapshot.grid.clone(),
            output_device: snapshot.output_device.clone(),
            settings: snapshot.settings,
            unsettled: snapshot.unsettled.clone(),
        };
        drop(snapshot);
        self.root.store(Arc::new(next));
    }

    delegate::delegate! {
        to self.root {
            #[call(load)]
            #[expr($.fx.clone())]
            pub(crate) fn fx_snapshot(&self) -> FxRackSnapshot;
            #[call(load)]
            #[expr($.grid.clone())]
            pub(crate) fn grid(&self) -> BeatGridSnapshot;
            #[call(load)]
            #[expr($.settings)]
            pub(crate) fn settings(&self) -> HostSettings;
            #[call(load)]
            #[expr($.unsettled.clone())]
            pub(crate) fn unsettled(&self) -> Vec<Seq>;
        }
        to self.output {
            #[call(get)]
            #[expr($.sample_rate)]
            pub(crate) fn sample_rate(&self) -> SessionSampleRate;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) type DeviceBackend = Box<super::native_engine::NativeStream>;
#[cfg(target_arch = "wasm32")]
pub(crate) type DeviceBackend = super::web_output::WebOutput;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutputPhase {
    Idle,
    Starting,
    Running,
    Suspended,
}

pub(crate) enum SessionStream<T = DeviceBackend> {
    Realtime {
        _backend: T,
    },
    #[cfg(feature = "offline")]
    Offline(Box<crate::session::offline::backend::OfflineStream>),
}

pub(crate) struct DeckNode {
    pub(crate) sampler: Option<crate::sampler::SamplerLink>,
    pub(crate) id: DeckId,
    pub(crate) node: NodeID,
    pub(crate) bus: Option<EventBus>,
    pub(crate) bus_taps: Vec<NodeID>,
    #[cfg(feature = "offline")]
    pub(crate) offline: Option<kithara_render::OfflineDeck<super::transport::TransportState>>,
}

pub(crate) struct RetiredDeck {
    pub(crate) deck: DeckNode,
    pub(crate) staged: bool,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SessionBufferConfig {
    pub(crate) max_block_frames: Option<NonZeroU32>,
    pub(crate) declick_frames: Option<NonZeroU32>,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingRouteChange {
    pub(crate) reason: kithara_play::RouteChangeReason,
    pub(crate) previous_route: kithara_play::RouteDescription,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingSelectionRollback {
    pub(crate) previous_device: crate::OutputDeviceSnapshot,
    pub(crate) previous_fallback: bool,
}

pub(crate) struct SessionState<T, S> {
    pub(crate) settled: Vec<HostSettled>,
    /// Queued root edits without a published final outcome.
    pub(crate) unsettled: Vec<Seq>,
    pub(crate) edit_base: u64,
    pub(crate) last_edit: u64,
    /// Root FX sequences a final pass still has to remove.
    pub(crate) fx_due_removal: Vec<Seq>,
    pub(crate) output_device: crate::OutputDeviceSnapshot,
    pub(crate) pending_route_change: Option<PendingRouteChange>,
    pub(crate) pending_fallback: bool,
    pub(crate) pending_selection_rollback: Option<PendingSelectionRollback>,
    pub(crate) iteration_clock: Option<crate::PassClock>,
    pub(crate) delivery_delay: Option<Duration>,
    pub(crate) deck_nodes: Vec<DeckNode>,
    pub(crate) sampler_interruption: Option<crate::InterruptionKind>,
    pub(crate) retired_decks: Vec<RetiredDeck>,
    pub(crate) channel_config: ScopedConfig,
    pub(crate) root: HostRoot,
    pub(crate) output: SessionOutput<S>,
    pub(crate) fx_values: FxRackSnapshot,
    pub(crate) fx_defaults_initialized: bool,
    pub(crate) fx_user_set: Vec<(FxSlotAddress, usize)>,
    pub(crate) session_metronome_node_id: Option<NodeID>,
    pub(crate) ctx: Option<SessionGraph>,
    pub(super) retired_contexts: Vec<SessionGraph>,
    pub(crate) taps: Taps,
    pub(crate) requested_declick_frames: Option<NonZeroU32>,
    pub(crate) requested_max_block_frames: Option<NonZeroU32>,
    pub(crate) reserved_session_grid: Option<SessionGridGeneration>,
    pub(crate) session_limiter_node_id: Option<NodeID>,
    pub(crate) session_output_node_id: Option<NodeID>,
    pub(crate) session_send_node_ids: Vec<NodeID>,
    pub(crate) stream: Option<SessionStream<T>>,
    pub(crate) abandoned_scopes: Option<HeapProd<ScopeId>>,
    pub(crate) channel: Option<ScopedSender<HostProtocol, DeckProtocol>>,
    pub(crate) transport_observation: Option<Output<TransportObservation>>,
    pub(crate) cycle_observation: Option<Output<CycleObservation>>,
    pub(crate) root_view: RootView,
    pub(crate) settings: Live<HostSettings, HostProtocol>,
    pub(crate) timeline: SessionTimeline,
    pub(crate) tempo_admission: super::tempo::TempoAdmission,
    pub(crate) cycles: CycleLedger,
    pub(crate) start_stream_fn: StartStreamFn<T>,
    pub(crate) retains_output: bool,
    pub(crate) output_phase: OutputPhase,
    pub(crate) stream_activity: StreamActivity,
}

/// Current and retired contexts drop after streams and before other state.
///
/// Firewheel hands the stream its processor and waits, on its own drop, for
/// that processor to come back. Declaration order would drop the context
/// first, leaving it to wait out its whole deactivation timeout for a
/// processor this state still owns.
impl<T, S> Drop for SessionState<T, S> {
    fn drop(&mut self) {
        self.stream.take();
        if self.cycles.retained() {
            self.retire_runtime();
        }
        self.ctx.take();
        self.retired_contexts.clear();
    }
}

impl<T, S> SessionState<T, S> {
    #[must_use]
    pub(crate) fn new<F, E>(
        root: HostRoot,
        root_view: RootView,
        buffers: SessionBufferConfig,
        output: SessionOutput<S>,
        settings: Live<HostSettings, HostProtocol>,
        channel_config: ScopedConfig,
        mut start_stream_fn: F,
    ) -> Self
    where
        F: FnMut(
                &mut SessionGraph,
                u32,
                &mut [DeckNode],
                Option<SessionStream<T>>,
                &mut crate::OutputDeviceSnapshot,
            ) -> Result<SessionStream<T>, E>
            + Send
            + 'static,
        E: Into<super::protocol::StreamStartError>,
    {
        let grid_id = root.id();
        let mut generation = SessionGridGeneration::new(grid_id);
        generation.commit_revision(BeatGridRevision::first());
        let fx_values = output.fx_snapshot();
        let state = Self {
            output_device: crate::OutputDeviceSnapshot::default(),
            pending_route_change: None,
            pending_fallback: false,
            pending_selection_rollback: None,
            timeline: SessionTimeline::new(settings.config().trajectory()),
            tempo_admission: super::tempo::TempoAdmission::default(),
            cycles: CycleLedger::default(),
            settings,
            channel_config,
            requested_max_block_frames: buffers.max_block_frames,
            requested_declick_frames: buffers.declick_frames,
            output,
            fx_values,
            fx_defaults_initialized: false,
            fx_user_set: Vec::new(),
            session_metronome_node_id: None,
            root,
            root_view,
            start_stream_fn: Box::new(move |ctx, rate, decks, previous, output_device| {
                start_stream_fn(ctx, rate, decks, previous, output_device).map_err(Into::into)
            }),
            ctx: None,
            retired_contexts: Vec::new(),
            stream: None,
            abandoned_scopes: None,
            channel: None,
            transport_observation: None,
            cycle_observation: None,
            taps: Taps::default(),
            session_output_node_id: None,
            session_send_node_ids: Vec::new(),
            session_limiter_node_id: None,
            retains_output: false,
            output_phase: OutputPhase::Idle,
            stream_activity: StreamActivity::default(),
            reserved_session_grid: Some(generation),
            settled: Vec::new(),
            unsettled: Vec::new(),
            edit_base: 0,
            last_edit: 0,
            fx_due_removal: Vec::new(),
            iteration_clock: None,
            delivery_delay: None,
            deck_nodes: Vec::new(),
            sampler_interruption: None,
            retired_decks: Vec::new(),
        };
        state.publish_root();
        state
    }

    /// Starts an owner pass. Reads the transport snapshot before the
    /// clock. A block publishes its snapshot after advancing its clock, so
    /// the next clock read counts on the confirmed snapshot's axis.
    pub(crate) fn begin_iteration(&mut self) {
        self.retired_contexts.retain(|ctx| ctx.is_active());
        let snapshot = self
            .transport_observation
            .as_mut()
            .and_then(|observation| observation.read().snapshot());
        self.timeline.observe(snapshot);
        let now = self.ctx.as_ref().and_then(|ctx| {
            if self.output_phase == OutputPhase::Suspended || !ctx.has_session_clock() {
                return None;
            }
            Some(SessionFrame::new(ctx.audio_clock().samples.0))
        });
        self.iteration_clock = now.map(|now| self.clock_at(now));
        self.pump_cycles();
    }

    pub(crate) fn check_when(&self, when: When<SessionFrame>) -> Result<(), PlayError> {
        match when {
            When::Next => Ok(()),
            When::At(frame) => {
                let clock = self.iteration_clock.ok_or(PlayError::Untimed)?;
                if frame < clock.now + clock.delivery {
                    Err(PlayError::Late)
                } else {
                    Ok(())
                }
            }
            When::Deferred => Err(PlayError::Internal(
                "this owner change cannot be deferred".to_owned(),
            )),
        }
    }

    pub(crate) fn clock_at(&self, now: SessionFrame) -> crate::PassClock {
        crate::PassClock {
            now,
            delivery: self.delivery(),
            deck_delivery: self.deck_delivery(),
        }
    }

    pub(crate) fn deck_delivery(&self) -> FrameCount {
        self.delivery_within(
            self.delivery_delay
                .unwrap_or_default()
                .min(crate::consts::SESSION_PUMP_INTERVAL),
        )
    }

    pub(crate) fn delivery(&self) -> FrameCount {
        self.delivery_within(self.delivery_delay.unwrap_or_default())
    }

    fn delivery_within(&self, duration: Duration) -> FrameCount {
        let publication_frames = duration
            .as_nanos()
            .saturating_mul(u128::from(sample_rate(self).output()))
            .div_ceil(1_000_000_000);
        let publication_frames = usize::try_from(publication_frames).unwrap_or(usize::MAX);
        let block_frames =
            stream_shape(self).map_or(0, |shape| shape.max_block_frames.get() as usize);
        FrameCount::new(publication_frames.saturating_add(block_frames))
    }

    pub(crate) fn mark_fx_user_set(&mut self, change: FxCellChange) {
        let set = (change.slot, change.change.index);
        if !self.fx_user_set.contains(&set) {
            self.fx_user_set.push(set);
        }
    }

    pub(crate) fn arm_fx_activation_init(&self, ctx: &mut SessionGraph)
    where
        S: 'static,
    {
        if self.fx_defaults_initialized || self.fx_values.slots().next().is_none() {
            return;
        }
        ctx.set_fx_on_first_activate(build_fx_activation_init(
            &self.output,
            &self.fx_values,
            &self.fx_user_set,
        ));
    }

    pub(crate) fn refresh_fx_activation_init(&mut self)
    where
        S: 'static,
    {
        if self.fx_defaults_initialized || self.fx_values.slots().next().is_none() {
            return;
        }
        let Some(ctx) = self.ctx.as_mut() else {
            return;
        };
        ctx.set_fx_on_first_activate(build_fx_activation_init(
            &self.output,
            &self.fx_values,
            &self.fx_user_set,
        ));
    }

    pub(crate) fn sync_activated_fx(&mut self) {
        if let Some(settled) = self
            .ctx
            .as_mut()
            .and_then(SessionGraph::take_activated_fx_snapshot)
        {
            self.fx_values = settled;
            self.fx_defaults_initialized = true;
        }
    }

    pub(crate) fn has_live_sampler(&self) -> bool {
        self.deck_nodes
            .iter()
            .any(|deck| deck.sampler.as_ref().is_some_and(|link| !link.retired()))
    }

    /// Reports a held output whose callbacks do not run, so no callback can
    /// acknowledge a scope closure.
    pub(crate) fn output_cannot_retire_scopes(&self) -> bool {
        self.stream.is_some()
            && self
                .ctx
                .as_ref()
                .is_some_and(|ctx| ctx.readiness.as_ref().is_some_and(|ready| !ready()))
    }

    pub(crate) fn record_route_change(&mut self, reason: kithara_play::RouteChangeReason) {
        let previous_route = self.active_route_description();
        self.pending_route_change = Some(PendingRouteChange {
            reason,
            previous_route,
        });
    }

    fn active_route_description(&self) -> kithara_play::RouteDescription {
        self.output_device.active.as_ref().map_or_else(
            kithara_play::RouteDescription::default,
            |device| {
                kithara_play::RouteDescription::new(vec![kithara_play::PortDescription::new(
                    kithara_play::PortType::LineOut,
                    device.name.clone(),
                    device.id.as_ref().to_owned(),
                )])
            },
        )
    }

    pub(crate) fn publish_route_change(&mut self) {
        let Some(change) = self.pending_route_change.take() else {
            return;
        };
        for deck in &self.deck_nodes {
            if let Some(bus) = &deck.bus {
                bus.publish(kithara_play::SessionEvent::RouteChanged {
                    reason: change.reason,
                    previous_route: change.previous_route.clone(),
                });
            }
        }
    }

    pub(crate) fn publish_samplers(&self) {
        let links = self
            .deck_nodes
            .iter()
            .filter_map(|deck| deck.sampler.as_ref());
        for link in links {
            link.publish(self);
        }
    }

    pub(crate) fn edit_seq(&self, batch: Seq) -> Seq {
        batch
            .checked_add(self.edit_base)
            .expect("invariant: Host edit sequences fit in u64")
    }

    /// Publishes a queued root edit as unsettled before its caller reads the answer.
    pub(crate) fn admit(&mut self, admitted: Admitted) -> Admitted {
        if let Some(seq) = admitted {
            self.last_edit = self.last_edit.max(seq.get());
            self.unsettled.push(seq);
            self.publish_root();
        }
        admitted
    }

    /// Takes the final answers. The next root publication drops their edits.
    pub(crate) fn take_settled(&mut self) -> Vec<HostSettled> {
        let settled = mem::take(&mut self.settled);
        for answer in &settled {
            if let HostSettled::Settings { seq, .. } = answer {
                self.unsettled.retain(|unsettled| unsettled != seq);
            }
        }
        for seq in mem::take(&mut self.fx_due_removal) {
            self.unsettled.retain(|unsettled| *unsettled != seq);
        }
        settled
    }

    pub(crate) fn publish_root(&self) {
        self.publish_samplers();
        self.root_view.publish_fx(&self.fx_values);
        self.root_view.publish(
            &self.root,
            *self.settings.config(),
            stream_shape(self),
            sample_rate(self),
            &self.output_device,
            &self.unsettled,
        );
    }

    pub(crate) fn publish_staged(&mut self) {
        if let Some(channel) = &mut self.channel {
            match channel.publish() {
                Ok(0) => {}
                Ok(_) => self.stream_activity.mark_pending(),
                Err(error) => warn!(%error, "host publication gate closed"),
            }
        }
    }
}

pub(crate) fn add_graph_node<N: AudioNode + 'static>(
    ctx: &mut SessionGraph,
    node: N,
) -> Result<NodeID, SessionError> {
    ctx.add_node(node, None)
        .map_err(|err| SessionError::Graph(format!("audio graph rejected a node: {err}")))
}

pub(crate) fn ensure_ctx<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    ensure_stream_ready(state)?;
    ensure_session_output(state)
}

fn build_fx_activation_init<S: 'static>(
    output: &SessionOutput<S>,
    fx_values: &FxRackSnapshot,
    fx_user_set: &[(FxSlotAddress, usize)],
) -> FxActivationInit {
    let (rack, master) = output.fx_definitions();
    let base = fx_values.clone();
    let user_set = fx_user_set.to_vec();
    Box::new(move |rate| {
        let defaults = FxRackSnapshot::new(
            rack.iter().map(|slot| slot.parameters_at(rate)),
            master
                .iter()
                .map(|slot| (slot.parameters_at(rate), slot.choices())),
        );
        let mut settled = base.clone();
        merge_fx_defaults(&mut settled, &defaults, &user_set)?;
        Ok(settled)
    })
}

fn merge_fx_defaults(
    base: &mut FxRackSnapshot,
    defaults: &FxRackSnapshot,
    user_set: &[(FxSlotAddress, usize)],
) -> Result<(), FxSlotRefusal> {
    base.validate_defaults(defaults)?;
    for (slot, params) in defaults.slots() {
        for (index, param) in params.cells().iter().enumerate() {
            let overridden = user_set.contains(&(slot, index));
            let has_authority = base
                .slot(slot)
                .and_then(|slot| slot.cells().get(index))
                .and_then(FxSlotParamSnapshot::authority)
                .is_some();
            if !overridden && !has_authority {
                base.apply(FxCellChange::new(slot, index, param.value()), None);
            }
        }
    }
    Ok(())
}

fn ensure_stream_ready<T, S: 'static>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    if state.ctx.is_none() {
        return create_firewheel_context(state);
    }

    if state.output_phase == OutputPhase::Starting || state.stream.is_none() {
        debug!("[KITHARA-ROUTE] ensuring stopped stream is restarted");
        restart_stream(state)?;
    }

    Ok(())
}

fn create_firewheel_context<T, S: 'static>(
    state: &mut SessionState<T, S>,
) -> Result<(), SessionError> {
    let sample_rate = state.settings.config().sample_rate().get();
    debug!(sample_rate, "[KITHARA-ROUTE] creating firewheel context");
    let mut config = FirewheelConfig {
        num_graph_outputs: ChannelCount::STEREO,
        ..FirewheelConfig::default()
    };
    if let Some(declick_frames) = state.requested_declick_frames {
        config.declick_seconds =
            Duration::from_secs_f64(f64::from(declick_frames.get()) / f64::from(sample_rate))
                .as_secs_f32();
    }
    let mut ctx = SessionGraph::new(config);
    let session_grid = state
        .reserved_session_grid
        .ok_or_else(|| SessionError::Graph("session grid generation is missing".to_owned()))?;
    let (channel, transport_observation, abandoned_scopes, cycle_observation) = match install(
        &mut ctx,
        session_grid,
        *state.settings.config(),
        state.channel_config,
        state.cycles.connect(),
    )
    .and_then(|installed| {
        install_fx(&mut ctx, &state.fx_values, state.channel_config)?;
        Ok(installed)
    }) {
        Ok(transport) => transport,
        Err(error) => {
            state.reserved_session_grid = Some(session_grid);
            return Err(SessionError::Graph(error.into()));
        }
    };
    state.arm_fx_activation_init(&mut ctx);
    let stream = match start_stream(
        &mut state.start_stream_fn,
        &mut ctx,
        sample_rate,
        &mut state.deck_nodes,
        None,
        &mut state.output_device,
    ) {
        Ok(stream) => stream,
        Err(error) => {
            state.reserved_session_grid = Some(session_grid);
            return Err(SessionError::StreamStart(error.to_string()));
        }
    };
    state.ctx = Some(ctx);
    state.stream = Some(stream);
    state.abandoned_scopes = Some(abandoned_scopes);
    state.channel = Some(channel);
    state.transport_observation = Some(transport_observation);
    state.cycle_observation = Some(cycle_observation);
    state.sync_activated_fx();
    #[cfg(target_arch = "wasm32")]
    let starting = state
        .ctx
        .as_ref()
        .is_some_and(SessionGraph::output_starting);
    #[cfg(not(target_arch = "wasm32"))]
    let starting = false;
    state.output_phase = if starting {
        OutputPhase::Starting
    } else {
        OutputPhase::Running
    };
    if !starting {
        state.publish_route_change();
    }
    state.publish_root();
    trace_stream_info(state, "start-stream");
    debug!(sample_rate, "[KITHARA-ROUTE] firewheel context ready");
    Ok(())
}

/// Installs the output chain on a running context only. On a stopped
/// context, Firewheel builds processors during the next activation,
/// outside `create_session_output`'s rollback. A stopped context gets
/// the chain on the first call after its stream runs.
fn ensure_session_output<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    let running = state.ctx.as_ref().is_some_and(|ctx| ctx.is_active());
    if running && state.session_output_node_id.is_none() {
        return create_session_output(state);
    }

    Ok(())
}

/// Installs the output chain whole or not at all: a chain the graph rejects
/// leaves none of its nodes behind.
fn create_session_output<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    debug!("[KITHARA-ROUTE] creating session output graph");
    let settings = *state.settings.config();
    let limiter = state
        .output
        .limiter(settings, state.root_view.reduction.clone());
    let metronome = state.output.metronome(settings);
    let Some(ref mut fw_ctx) = state.ctx else {
        return Err(SessionError::NoContext);
    };
    let rate = fw_ctx
        .negotiated_shape()
        .ok_or(SessionError::NoContext)?
        .sample_rate;
    let nodes = |effects: Vec<_>, address: fn(usize) -> FxSlotAddress| {
        effects
            .into_iter()
            .enumerate()
            .map(|(slot, effect)| SendNode::new(address(slot), effect))
            .collect()
    };
    let sends = nodes(state.output.prepare_fx(rate)?, FxSlotAddress::Rack);
    let master = state.output.prepare_master_fx(rate);
    let chain = nodes(
        master.map_err(SessionError::MasterFx)?,
        FxSlotAddress::Master,
    );
    let mut added = Vec::with_capacity(crate::consts::SESSION_OUTPUT_NODES);
    let ([session_id, master_id, limiter_id, metronome_id], send_ids) =
        match build_session_output(fw_ctx, limiter, metronome, sends, chain, &mut added) {
            Ok(nodes) => nodes,
            Err(error) => {
                for node in added.into_iter().rev() {
                    if let Err(remove_error) = fw_ctx.remove_node(node) {
                        warn!(
                            ?remove_error,
                            "failed to remove a rejected session output node"
                        );
                    }
                }
                return Err(error);
            }
        };
    state.session_output_node_id = Some(session_id);
    state.session_send_node_ids = send_ids;
    state.session_limiter_node_id = Some(limiter_id);
    state.session_metronome_node_id = Some(metronome_id);
    state.output.master_node_id = Some(master_id);
    tap::install_requested(state)?;
    debug!(
        ?session_id,
        ?limiter_id,
        ?metronome_id,
        "[KITHARA-ROUTE] session output graph ready"
    );
    Ok(())
}

/// Builds the output graph: session, master, limiter, and metronome node ids, then send ids.
fn build_session_output<S>(
    ctx: &mut SessionGraph,
    limiter: LimiterNode<S, SessionLimiter>,
    metronome: MetronomeNode<S>,
    sends: Vec<SendNode>,
    chain: Vec<SendNode>,
    added: &mut Vec<NodeID>,
) -> Result<([NodeID; 4], Vec<NodeID>), SessionError>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    let master_id = add_graph_node(ctx, MasterNode)?;
    added.push(master_id);
    let mut session_id = master_id;
    for node in chain.into_iter().rev() {
        let node_id = add_graph_node(ctx, node)?;
        added.push(node_id);
        ctx.connect(node_id, session_id, &[(0, 0), (1, 1)], false)
            .map_err(|err| {
                SessionError::Graph(format!("connect master FX to its successor failed: {err}"))
            })?;
        session_id = node_id;
    }
    let send_ids = sends
        .into_iter()
        .map(|send| {
            let send_id = add_graph_node(ctx, send)?;
            added.push(send_id);
            ctx.connect(send_id, session_id, &[(0, 0), (1, 1)], false)
                .map_err(|err| {
                    SessionError::Graph(format!("connect send return to master failed: {err}"))
                })?;
            Ok(send_id)
        })
        .collect::<Result<_, SessionError>>()?;
    let limiter_id = add_graph_node(ctx, limiter)?;
    added.push(limiter_id);
    let metronome_id = add_graph_node(ctx, metronome)?;
    added.push(metronome_id);
    let inbox_return_id = add_graph_node(ctx, SessionInboxReturnNode)?;
    added.push(inbox_return_id);
    let graph_out = ctx.graph_out_node_id();
    ctx.connect(master_id, limiter_id, &[(0, 0), (1, 1)], false)
        .map_err(|err| {
            SessionError::Graph(format!("connect session output to limiter failed: {err}"))
        })?;
    ctx.connect(limiter_id, metronome_id, &[(0, 0), (1, 1)], false)
        .map_err(|err| {
            SessionError::Graph(format!("connect limiter to metronome failed: {err}"))
        })?;
    ctx.connect(metronome_id, inbox_return_id, &[(0, 0), (1, 1)], false)
        .map_err(|err| {
            SessionError::Graph(format!("connect metronome to inbox return failed: {err}"))
        })?;
    ctx.connect(inbox_return_id, graph_out, &[(0, 0), (1, 1)], false)
        .map_err(|err| {
            SessionError::Graph(format!("connect inbox return to graph_out failed: {err}"))
        })?;
    ctx.update().map_err(|err| {
        SessionError::Graph(format!("session output graph update failed: {err:?}"))
    })?;
    Ok(([session_id, master_id, limiter_id, metronome_id], send_ids))
}

#[cfg(all(
    test,
    feature = "offline",
    feature = "mock",
    not(target_arch = "wasm32")
))]
mod tests {
    use std::num::NonZeroU16;

    use firewheel::ActivateInfo;
    use kithara_config::Config;
    use kithara_effects::{LimiterConfig, LookaheadMs};
    use kithara_events::TrackId;
    use kithara_platform::tokio::runtime::Builder;
    use kithara_play::{HostedDeck, PlayWorker, PlayWorkerConfig, Player, ResourcePrep};
    use kithara_queue::{Queue, QueueCommand, QueueConfig, TrackSource, Transition};
    use kithara_render::rt::{DeckMixerConfig, MixerInputs};
    use kithara_signal::AudioSpec;
    use kithara_test_utils::{
        TestTempDir,
        bufpool::{TestPools, pools, pools_with_budget},
        kithara,
    };

    use super::*;
    use crate::{
        HostCommand, HostOwner, OutputDeviceSnapshot,
        mock::{TestState, ask, registration, render_block, test_state},
        session::graph::install_deck,
    };

    #[kithara::test]
    fn unchanged_root_and_topology_reuse_snapshots_without_hiding_changes() {
        let rate = NonZeroU32::new(48_000).expect("sample rate");
        let id = BeatGridId::allocate().expect("grid identity");
        let mut root = HostRoot::new(id, rate);
        let settings = HostSettings::default();
        let view = RootView::new(&root, settings);
        let output_rate = SessionSampleRate::new(None, rate.get());
        let output_device = OutputDeviceSnapshot::default();
        let original = view.root.load_full();
        view.publish(&root, settings, None, output_rate, &output_device, &[]);
        view.publish_decks(std::iter::empty());
        assert!(Arc::ptr_eq(&original, &view.root.load_full()));
        view.publish(
            &root,
            settings,
            None,
            SessionSampleRate::new(Some(48_000), 48_000),
            &output_device,
            &[],
        );
        assert!(Arc::ptr_eq(&original, &view.root.load_full()));
        assert_eq!(view.output.get().sample_rate.measured, Some(48_000));

        let changed_settings = HostSettings::builder().sample_rate(rate).build();
        view.publish(
            &root,
            changed_settings,
            None,
            output_rate,
            &output_device,
            &[],
        );
        let configured = view.root.load_full();
        assert!(!Arc::ptr_eq(&original, &configured));
        assert_eq!(configured.settings, changed_settings);
        assert_eq!(original.settings, settings);

        let next_revision = root
            .grid()
            .revision()
            .checked_next()
            .expect("grid revision");
        root.publish_unavailable(
            BeatGridStamp::new(id, next_revision),
            rate,
            SessionEpoch::new(1),
        );
        let publish = |unsettled: &[Seq]| {
            view.publish(
                &root,
                changed_settings,
                None,
                output_rate,
                &output_device,
                unsettled,
            );
        };
        publish(&[]);
        let rerouted = view.root.load_full();
        assert!(!Arc::ptr_eq(&configured, &rerouted));
        assert_eq!(rerouted.grid.stamp(), root.grid().stamp());
        assert_eq!(rerouted.grid.axis(), root.grid().axis());
        assert_ne!(configured.grid.stamp(), rerouted.grid.stamp());

        let (postbox, _mailbox) = kithara_command::mailbox::<(), ()>();
        let unsettled = [postbox.post(()).expect("an open mailbox").seq()];
        publish(&unsettled);
        let admitted = view.root.load_full();
        assert!(!Arc::ptr_eq(&rerouted, &admitted), "an edit alone is news");
        assert_eq!(admitted.unsettled, unsettled);
        view.publish_fx(&FxRackSnapshot::new([Vec::new()], []));

        let second = BeatGridId::allocate().expect("second grid identity");
        let mut previous = view.root.load_full();
        assert_eq!(previous.unsettled, unsettled);
        for ids in [
            vec![id],
            vec![id, second],
            vec![second, id],
            vec![second],
            vec![],
        ] {
            view.publish_decks(ids.iter().copied());
            let published = view.root.load_full();
            assert!(!Arc::ptr_eq(&previous, &published));
            assert_eq!(published.decks.as_ref(), ids);
            assert_eq!(published.grid.stamp(), root.grid().stamp());
            assert_eq!(published.settings, changed_settings);
            assert_eq!(published.unsettled, unsettled);
            view.publish_decks(ids.iter().copied());
            publish(&unsettled);
            assert!(Arc::ptr_eq(&published, &view.root.load_full()));
            previous = published;
        }
        assert!(original.decks.is_empty());
        assert_eq!(original.grid.revision(), BeatGridRevision::first());
    }

    fn canonical_decks(state: &mut TestState) -> Vec<BeatGridId> {
        let mut decks = Vec::new();
        state.owner.each_deck(&mut |id, _, _, _| decks.push(id));
        decks
    }

    #[kithara::test]
    #[case::offline(false)]
    #[case::threaded_delivery(true)]
    fn first_registration_lends_the_real_clock_and_registered_worker_budget_in_the_same_pass(
        #[case] threaded_delivery: bool,
    ) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fixture load runtime");
        let _entered = runtime.enter();
        let mut state = test_state(crate::session::offline::mock::start);
        state.delivery_delay = threaded_delivery.then_some(crate::consts::SESSION_PUMP_INTERVAL);
        let before_delay = state.delivery_delay;
        let id = BeatGridId::allocate().expect("fixture deck id");
        let command = registration(id);
        let worker_lead = match &command {
            HostCommand::Register { deck, .. } => deck
                .worker()
                .expect("registered playback worker")
                .wake_allowance(),
            _ => panic!("registration fixture submits a held deck"),
        };
        assert!(worker_lead > Duration::ZERO);
        let expected_delay = before_delay.map(|delay| {
            delay.max(crate::consts::SESSION_PUMP_INTERVAL.saturating_add(worker_lead))
        });
        if threaded_delivery {
            assert!(expected_delay > before_delay);
        }
        state.owner.begin_pass();
        assert!(state.owner.clock().is_none());
        assert!(state.ctx.is_none());
        state.owner.apply(command).expect("first registration");
        assert_eq!(state.delivery_delay, expected_delay);
        assert_eq!(threaded_delivery, state.deck_delivery() < state.delivery());
        let ctx = state.ctx.as_ref().expect("actual activated native context");
        assert!(ctx.stream_info().is_some());
        let native = SessionFrame::new(ctx.audio_clock().samples.0);
        let clock = state
            .owner
            .clock()
            .expect("started stream has a clock in this registration pass");
        assert_eq!(clock, state.clock_at(native));
        let directory = TestTempDir::new();
        let path = directory.path().join("same-pass.wav");
        kithara_play::mock::write_pcm_wav(
            &path,
            &[0.5; 2_048],
            AudioSpec::stereo(state.settings.config().sample_rate()),
        )
        .expect("clock witness WAV");
        let item = TrackId::allocate();
        state
            .owner
            .with_deck(id, &mut |deck, out, pass| {
                let actual = out
                    .pass()
                    .expect("real same-pass clock and delivery are lent");
                assert_eq!(actual.now, clock.now);
                assert_eq!(actual.delivery, clock.delivery);
                assert_eq!(actual.deck_delivery, clock.deck_delivery);
                assert_eq!(pass.now, clock.now);
                assert_eq!(pass.delivery, clock.delivery);
                assert_eq!(pass.deck_delivery, clock.deck_delivery);
                Player::apply(
                    deck,
                    QueueCommand::Append {
                        position: kithara_play::Position::ZERO,
                        id: item,
                        source: TrackSource::Uri(path.to_string_lossy().into_owned()),
                    },
                    out,
                )
                .expect("append during registration pass");
                Player::apply(
                    deck,
                    QueueCommand::Select {
                        id: item,
                        transition: Transition::None,
                    },
                    out,
                )
                .expect("selection uses the real clock without another pass");
            })
            .expect("held deck");
    }

    #[kithara::test]
    fn a_later_registration_refreshes_delivery_without_resampling_the_live_pass_clock() {
        let mut state = test_state(crate::session::offline::mock::start);
        state.delivery_delay = Some(crate::consts::SESSION_PUMP_INTERVAL);
        let first_id = BeatGridId::allocate().expect("first fixture deck id");
        let first = registration(first_id);
        let first_lead = match &first {
            HostCommand::Register { deck, .. } => deck
                .worker()
                .expect("first playback worker")
                .wake_allowance(),
            _ => panic!("registration fixture submits a held deck"),
        };
        state.owner.begin_pass();
        state.owner.apply(first).expect("first registration");
        render_block(&mut state, 0);
        state.owner.begin_pass();
        let cached = state.owner.clock().expect("actual running stream clock");
        assert!(cached.now > SessionFrame::new(0));
        assert_eq!(
            cached.now,
            SessionFrame::new(
                state
                    .ctx
                    .as_ref()
                    .expect("running context")
                    .audio_clock()
                    .samples
                    .0,
            )
        );
        let before_delay = state.delivery_delay.expect("threaded delivery budget");
        let position = cached
            .now
            .frames_since(SessionFrame::new(0))
            .expect("offline clock is nonnegative");
        render_block(&mut state, position);
        let advanced = SessionFrame::new(
            state
                .ctx
                .as_ref()
                .expect("running context")
                .audio_clock()
                .samples
                .0,
        );
        assert!(
            advanced > cached.now,
            "the real native clock moved during this pass"
        );
        assert_eq!(state.owner.clock(), Some(cached));

        let second_id = BeatGridId::allocate().expect("second fixture deck id");
        let worker = PlayWorker::new(
            PlayWorkerConfig::builder(pools())
                .idle_timeout(first_lead.saturating_add(crate::consts::SESSION_PUMP_INTERVAL))
                .build(),
        );
        let second_lead = worker.wake_allowance();
        assert!(second_lead > first_lead);
        let expected_delay =
            before_delay.max(crate::consts::SESSION_PUMP_INTERVAL.saturating_add(second_lead));
        assert!(expected_delay > before_delay);
        let prep = ResourcePrep::builder().worker(worker).build();
        state
            .owner
            .apply(HostCommand::Register {
                id: second_id,
                deck: Box::new(Queue::new(QueueConfig::builder().prep(prep).build())),
            })
            .expect("second registration in the live pass");

        assert_eq!(state.delivery_delay, Some(expected_delay));
        let expected = state.clock_at(cached.now);
        assert!(expected.delivery > cached.delivery);
        assert_eq!(state.owner.clock(), Some(expected));
        for id in [first_id, second_id] {
            state
                .owner
                .with_deck(id, &mut |_, out, pass| {
                    let actual = out.pass().expect("live registration pass");
                    assert_eq!(actual.now, expected.now);
                    assert_eq!(actual.delivery, expected.delivery);
                    assert_eq!(actual.deck_delivery, expected.deck_delivery);
                    assert_eq!(pass.now, expected.now);
                    assert_eq!(pass.delivery, expected.delivery);
                    assert_eq!(pass.deck_delivery, expected.deck_delivery);
                })
                .expect("registered deck");
        }
    }

    #[kithara::test]
    fn root_view_publishes_the_canonical_topology() {
        let mut state = test_state(crate::session::offline::mock::start);
        let id = BeatGridId::allocate().expect("fixture deck id");
        assert!(matches!(ask(&mut state, registration(id)), Ok(())));

        let canonical = canonical_decks(&mut state);
        let published = state.root_view.root.load();
        assert_eq!(published.decks.as_ref(), canonical.as_slice());
        assert_eq!(published.grid, *state.root.grid());
        assert_eq!(published.decks.len(), 1);
        assert_eq!(published.decks[0], id);
    }

    #[kithara::test]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    fn exhausted_player_identity_preserves_the_canonical_root() {
        hang_tick!();
        let mut state = test_state(crate::session::offline::mock::start);
        let channel = state.channel_config.values();
        state.channel_config = ScopedConfig::builder()
            .root(channel.root)
            .scope(channel.scope)
            .scopes(NonZeroU16::MIN)
            .build();
        let first = BeatGridId::allocate().expect("first fixture deck id");
        assert!(matches!(ask(&mut state, registration(first)), Ok(())));
        hang_reset!();
        let before = state.root_view.root.load_full();
        let id = BeatGridId::allocate().expect("refused fixture deck id");

        assert!(matches!(
            ask(&mut state, registration(id)),
            Err(PlayError::Internal(reason)) if reason == kithara_command::OpenError::Exhausted.to_string()
        ));
        assert_eq!(state.channel_config.values().scopes, NonZeroU16::MIN);
        assert_eq!(state.deck_nodes.len(), 1);
        assert!(!state.deck_nodes.iter().any(|deck| deck.id == id));
        assert_eq!(canonical_decks(&mut state), vec![first]);
        let after = state.root_view.root.load_full();
        assert_eq!(after.decks, before.decks);
        assert_eq!(after.grid, before.grid);
        assert!(state.reserved_session_grid.is_some());
    }

    #[kithara::test]
    fn owner_side_topology_commands_resolve_the_base_when_executed() {
        let mut state = test_state(crate::session::offline::mock::start);
        let channel = state.channel_config.values();
        state.channel_config = ScopedConfig::builder()
            .root(channel.root)
            .scope(channel.scope)
            .scopes(NonZeroU16::new(2).expect("two decks"))
            .build();
        let first = BeatGridId::allocate().expect("first fixture deck id");
        let second = BeatGridId::allocate().expect("second fixture deck id");
        assert!(matches!(ask(&mut state, registration(first)), Ok(())));
        assert!(matches!(ask(&mut state, registration(second)), Ok(())));
        let before = state.root_view.root.load_full();

        assert!(matches!(ask(&mut state, HostCommand::Close(first)), Ok(())));
        state
            .owner
            .render_offline(0, 512, &mut [0.0; 1024])
            .expect("retire first scope");
        state.owner.begin_pass();
        state.owner.pass();
        let after_first = state.root_view.root.load_full();
        assert_ne!(after_first.decks, before.decks);
        assert_eq!(after_first.decks.as_ref(), &[second]);

        assert!(matches!(
            ask(&mut state, HostCommand::Close(second)),
            Ok(())
        ));
        let canonical = canonical_decks(&mut state);
        let after_second = state.root_view.root.load_full();
        assert_ne!(after_second.decks, after_first.decks);
        assert!(after_second.decks.is_empty());
        assert_eq!(after_second.decks.as_ref(), canonical.as_slice());
    }

    fn lookahead() -> LimiterConfig {
        LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(5.0).expect("fixture lookahead"))
            .build()
    }

    #[kithara::test]
    fn a_rejected_output_chain_leaves_none_of_its_nodes_behind() {
        let mut state = test_state(crate::session::offline::mock::start);
        state.output = SessionOutput::new(
            lookahead(),
            Vec::new(),
            Vec::new(),
            crate::consts::DEFAULT_MAX_SAMPLE_RATE,
            state.settings.config().sample_rate(),
            pools_with_budget(0),
        )
        .expect("fixture output");
        ensure_stream_ready(&mut *state).expect("the offline stream starts");
        let nodes = |state: &TestState| -> Vec<NodeID> {
            state
                .ctx
                .as_ref()
                .expect("started context")
                .nodes()
                .map(|node| node.id)
                .collect()
        };
        let before = nodes(&state);

        let error = ensure_ctx(&mut *state)
            .expect_err("a region without room for the lookahead rejects the output chain");
        assert!(matches!(error, SessionError::Graph(_)), "{error}");
        assert_eq!(nodes(&state), before);
        assert!(state.session_output_node_id.is_none());
        assert!(state.session_limiter_node_id.is_none());
        assert!(state.session_metronome_node_id.is_none());

        let again = ensure_ctx(&mut *state).expect_err("the same region rejects the chain again");
        assert!(matches!(again, SessionError::Graph(_)), "{again}");
        assert_eq!(nodes(&state), before);

        state.output = SessionOutput::new(
            lookahead(),
            Vec::new(),
            Vec::new(),
            crate::consts::DEFAULT_MAX_SAMPLE_RATE,
            state.settings.config().sample_rate(),
            pools(),
        )
        .expect("fixture output");
        ensure_ctx(&mut *state).expect("a region with room installs the chain");
        render_block(&mut state, 0);
    }

    #[kithara::test]
    fn the_output_chain_waits_for_a_running_context() {
        let rate = NonZeroU32::new(48_000).expect("fixture rate");
        let mut state = crate::session::tests::graph::state_for(rate, |_ctx, _rate, _decks| {
            Ok(SessionStream::Realtime { _backend: () })
        });
        state.output = SessionOutput::new(
            lookahead(),
            Vec::new(),
            Vec::new(),
            crate::consts::DEFAULT_MAX_SAMPLE_RATE,
            state.settings.config().sample_rate(),
            pools_with_budget(0),
        )
        .expect("fixture output");
        ensure_ctx(&mut state).expect("a stopped context starts without the output chain");
        assert!(state.session_output_node_id.is_none());
        let deck = DeckMixerConfig::default();
        let scope = state
            .channel
            .as_mut()
            .expect("graph channel")
            .open(deck.slots().get())
            .expect("fixture scope");
        let (_ends, inputs) = MixerInputs::new(scope, deck, Vec::new());
        let id = BeatGridId::allocate().expect("fixture deck id");
        let refused = install_deck(&mut state, id, inputs, pools(), None)
            .expect_err("a deck has no output chain to join on a stopped context");
        assert!(matches!(refused, SessionError::NoContext), "{refused}");
        let node_count = |state: &SessionState<(), TestPools>| {
            state.ctx.as_ref().expect("built context").nodes().count()
        };
        let stopped = node_count(&state);

        let _processor = state
            .ctx
            .as_mut()
            .expect("built context")
            .activate(ActivateInfo {
                sample_rate: rate,
                max_block_frames: NonZeroU32::new(512).expect("fixture block"),
                num_stream_in_channels: 0,
                num_stream_out_channels: 2,
                input_to_output_latency_seconds: 0.0,
            })
            .expect("the activation builds no output chain");
        let error = ensure_ctx(&mut state)
            .expect_err("a running context builds the chain and the region rejects it");
        assert!(matches!(error, SessionError::Graph(_)), "{error}");
        assert!(state.session_output_node_id.is_none());
        assert_eq!(node_count(&state), stopped);

        state.output = SessionOutput::new(
            lookahead(),
            Vec::new(),
            Vec::new(),
            crate::consts::DEFAULT_MAX_SAMPLE_RATE,
            state.settings.config().sample_rate(),
            pools(),
        )
        .expect("fixture output");
        ensure_ctx(&mut state).expect("a region with room installs the chain");
        assert!(state.session_output_node_id.is_some());
        assert!(state.session_limiter_node_id.is_some());
        assert!(state.session_metronome_node_id.is_some());
        assert_eq!(
            node_count(&state),
            stopped + crate::consts::SESSION_OUTPUT_NODES
        );
    }
}
