use std::num::NonZeroU32;

use kithara_bufpool::HasPool;
use kithara_command::{
    Batch, ChannelConfig, Outcome, Port, Rejection, ScopedReceipt, ScopedSender, Sender, Seq, When,
    channel,
};
use kithara_config::ConfigOwner;
use kithara_effects::DeckEffect;
use kithara_platform::sync::Arc;
use kithara_play::{
    DeckControl, DeckPass, HostedDeck, Outbox, OutputSnapshot, PlayError, ResourceLoad,
    TrackReceipt,
};
use kithara_render::{
    Dispatched, DispatcherProtocol, PlayWorker,
    bridge::{DeckEvents, DeckPart, DeckProtocol, DeckRefusal},
};
use kithara_signal::SessionFrame;
use kithara_worker::TaskHandle;

#[cfg(feature = "offline")]
use crate::session::state::SessionStream;
use crate::{
    DeckId, HostCommand, HostOwner, HostRegistration, HostSettingsChange, HostSettingsExec,
    HostSettled, PassClock,
    session::{
        SessionError,
        decks::{Deck, DeckInbox, DeckMsg, DeckWake, Decks},
        dispatch::tick_session,
        graph,
        graph::tap,
        state::{DeviceBackend, OutputPhase, SessionState},
        timeline::SessionTimeline,
        transport::TransportState,
    },
};

impl<S, D> HostRegistration<S, D, dyn HostedDeck<S>> for HostCore<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
    D: HostedDeck<S> + DeckControl,
{
    fn into_deck(deck: D) -> Box<Self::Deck> {
        Box::new(deck)
    }
}

/// The base owner of a session, its deck records and its single load dispatcher.
pub struct HostCore<S: 'static, D: ?Sized + HostedDeck<S> = dyn HostedDeck<S>> {
    pub(crate) session: SessionState<DeviceBackend, S>,
    pub(super) decks: Decks<S, D>,
    dispatcher: Sender<DispatcherProtocol<ResourceLoad>>,
    dispatcher_inbox: Option<kithara_command::Inbox<DispatcherProtocol<ResourceLoad>>>,
    dispatcher_task: Option<(TaskHandle, PlayWorker<S>)>,
    retired_dispatches: Vec<Seq>,
    retired_lanes: Vec<kithara_render::LaneId>,
    pub(super) inbox: Arc<dyn DeckInbox>,
}

impl<S, D: ?Sized + HostedDeck<S>> HostCore<S, D>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    pub(crate) fn new(session: SessionState<DeviceBackend, S>, inbox: Arc<dyn DeckInbox>) -> Self {
        let (dispatcher, dispatcher_inbox) = channel(ChannelConfig::builder().build());
        Self {
            session,
            decks: Decks::default(),
            dispatcher,
            dispatcher_inbox: Some(dispatcher_inbox),
            dispatcher_task: None,
            retired_dispatches: Vec::new(),
            retired_lanes: Vec::new(),
            inbox,
        }
    }

    /// Closes a deck, letting shared sends drain before idling a running output.
    fn close(&mut self, id: DeckId) -> Result<(), PlayError> {
        if let Some(link) = self
            .session
            .deck_nodes
            .iter()
            .find(|deck| deck.id == id)
            .and_then(|deck| deck.sampler.as_ref())
        {
            if link.retired() {
                return Ok(());
            }
            if self.session.output_cannot_retire_scopes() {
                return Err(PlayError::NotReady);
            }
            self.session
                .channel
                .as_mut()
                .ok_or(PlayError::Closed)?
                .close(link.scope())
                .map_err(|error| PlayError::Internal(error.to_string()))?;
            link.retire();
        } else {
            self.close_player(id)?;
        }
        if (self.session.session_send_node_ids.is_empty()
            || self.session.output_phase != OutputPhase::Running)
            && self.decks.0.iter().all(|(_, record)| record.releasing)
            && !self.session.has_live_sampler()
        {
            graph::idle(&mut self.session)?;
        }
        Ok(())
    }

    fn close_player(&mut self, id: DeckId) -> Result<(), PlayError> {
        let index = self.decks.index(id)?;
        if self.decks.0[index].1.releasing {
            return Ok(());
        }
        let result = self.close_tempo_member(id);
        if let Err(error @ PlayError::SessionGone { .. }) = result {
            self.retire_gone_deck(id, index);
            return Err(error);
        }
        result?;
        let record = &mut self.decks.0[index].1;
        self.session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)?
            .close(record.scope)
            .map_err(|error| PlayError::Internal(error.to_string()))?;
        record.releasing = true;
        Ok(())
    }

    fn open_deck_scope(&mut self, slots: usize) -> Result<kithara_command::ScopeId, PlayError> {
        let scope = self
            .session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)?
            .open(slots);
        match scope {
            Ok(scope) => Ok(scope),
            Err(error) => {
                if self.session.deck_nodes.is_empty() {
                    graph::idle(&mut self.session)?;
                    graph::drop_idle_context(&mut self.session)?;
                }
                Err(PlayError::Internal(error.to_string()))
            }
        }
    }

    /// Prepares one processor per rack slot for a deck attaching now, at the
    /// rate the output runs at, or the configured rate before it starts. A
    /// rack wider than a deck node carries is refused before anything opens.
    fn prepare_deck_fx(&self) -> Result<Vec<Box<dyn DeckEffect>>, PlayError> {
        let slots = self.session.output.fx_slots();
        if slots > crate::rt::MAX_FX_UNITS {
            return Err(SessionError::FxRack {
                slots,
                max: crate::rt::MAX_FX_UNITS,
            }
            .into());
        }
        let rate = self
            .session
            .root_view
            .output
            .get()
            .stream_shape
            .map_or_else(
                || self.session.settings.config().sample_rate(),
                |shape| shape.sample_rate,
            );
        Ok(self.session.output.prepare_fx(rate)?)
    }

    /// Prepares the attaching deck's buffer contract, route notice, and delivery allowance.
    fn prepare_deck_registration(
        &mut self,
        prep: Option<&kithara_play::ResourcePrep<S>>,
        worker: &PlayWorker<S>,
    ) -> Result<Option<kithara_events::EventBus>, PlayError> {
        self.validate_deck_buffers(prep)?;
        let bus = prep.map(|prep| prep.bus.clone());
        if self.session.output_device.fell_back_to_default
            && let Some(bus) = &bus
        {
            bus.publish(kithara_play::SessionEvent::RouteChanged {
                reason: kithara_play::RouteChangeReason::OldDeviceUnavailable,
                previous_route: kithara_play::RouteDescription::default(),
            });
        }
        if let Some(delay) = &mut self.session.delivery_delay {
            *delay = (*delay)
                .max(crate::consts::SESSION_PUMP_INTERVAL.saturating_add(worker.wake_allowance()));
        }
        Ok(bus)
    }

    fn publish_root(&self) {
        self.session
            .root_view
            .publish_decks(self.session.deck_nodes.iter().map(|deck| deck.id));
        self.session.publish_root();
    }

    fn register_sampler(
        &mut self,
        registration: crate::SamplerRegistration,
    ) -> Result<(), PlayError> {
        crate::session::state::ensure_ctx(&mut self.session)?;
        if let Err(error) = graph::install_sampler(&mut self.session, registration) {
            if self.session.deck_nodes.is_empty() {
                graph::idle(&mut self.session)?;
            }
            return Err(error.into());
        }
        self.publish_root();
        Ok(())
    }

    fn register_deck(&mut self, id: DeckId, mut deck: Box<D>) -> Result<(), PlayError> {
        tracing::debug!(?id, "host received deck registration");
        deck.accept_tempo(self.session.timeline.trajectory());
        if self.session.deck_nodes.iter().any(|deck| deck.id == id)
            || self.decks.0.iter().any(|(held, _)| *held == id)
        {
            return Err(SessionError::DeckAttached(id).into());
        }
        let effects = self.prepare_deck_fx()?;
        let worker = deck.worker().ok_or_else(|| {
            PlayError::Internal("a hosted deck requires its resource worker".into())
        })?;
        crate::session::state::ensure_ctx(&mut self.session)?;
        let prep = deck.resource_prep();
        let bus = self.prepare_deck_registration(prep, worker)?;
        let pools = worker.pools().clone();
        if let Some(inbox) = self.dispatcher_inbox.take() {
            self.dispatcher_task = Some((
                worker
                    .start_dispatcher(inbox)
                    .map_err(|error| PlayError::Internal(error.to_string()))?,
                worker.clone(),
            ));
        }
        let scope = self.open_deck_scope(deck.mixer_config().slots().get())?;
        let (mut record, inputs) = Deck::new(
            deck,
            effects,
            scope,
            DeckWake::waker(&self.inbox, DeckMsg::Admission(id)),
        );
        if let Err(error) = graph::install_deck(&mut self.session, id, inputs, pools, bus) {
            if let Some(channel) = &mut self.session.channel {
                let _ = channel.close(scope);
            }
            record.releasing = true;
            self.decks.0.push((id, record));
            return Err(error.into());
        }
        record
            .deck
            .hold(DeckWake::waker(&self.inbox, DeckMsg::Drain(id)));
        self.dispatcher
            .hold(DeckWake::waker(&self.inbox, DeckMsg::Receipts));
        self.decks.0.push((id, record));
        if self.session.iteration_clock.is_none() {
            self.session.begin_iteration();
        }
        self.session.iteration_clock = self
            .session
            .iteration_clock
            .map(|clock| self.session.clock_at(clock.now));
        self.with_deck(id, &mut |deck, out, pass| deck.drain(pass, out))?;
        self.publish_root();
        tracing::debug!(?id, "host completed deck registration");
        Ok(())
    }

    fn release(&mut self, id: DeckId) -> Result<(), PlayError> {
        self.close(id)
    }

    /// Closes a registration whose producer dropped its handle. The scope
    /// returns after the output acknowledges the closure.
    fn retire_abandoned_samplers(&mut self) {
        if self.session.output_cannot_retire_scopes() {
            return;
        }
        let abandoned: Vec<DeckId> = self
            .session
            .deck_nodes
            .iter()
            .filter(|deck| {
                deck.sampler
                    .as_ref()
                    .is_some_and(|link| link.abandoned() && !link.retired())
            })
            .map(|deck| deck.id)
            .collect();
        for id in abandoned {
            if let Err(error) = self.close(id) {
                tracing::warn!(%error, ?id, "abandoned sampler registration could not retire");
            }
        }
    }

    fn restart(&mut self) -> Result<(), PlayError> {
        crate::session::dispatch::invalidate_audio_route(&mut self.session, "host restart")
            .map_err(Into::into)
    }

    fn retire_gone_deck(&mut self, id: DeckId, index: usize) {
        let (_, mut record) = self.decks.0.remove(index);
        if let Some(channel) = &mut self.session.channel
            && let Err(error) = channel.close(record.scope)
        {
            tracing::warn!(%error, ?id, "gone session scope could not close");
        }
        if let Err(error) = graph::remove_deck(&mut self.session, id) {
            tracing::warn!(%error, ?id, "gone session deck node could not retire");
        }
        self.retired_dispatches.append(&mut record.dispatches);
        record.deck.release();
        drop(record);
        self.session.settled.push(HostSettled::Closed { deck: id });
        if self.session.deck_nodes.is_empty()
            && let Err(error) = graph::idle(&mut self.session)
        {
            tracing::warn!(%error, "gone session could not idle");
        }
        self.publish_root();
    }

    fn validate_deck_buffers(
        &mut self,
        prep: Option<&kithara_play::ResourcePrep<S>>,
    ) -> Result<(), PlayError> {
        if let Some(prep) = prep
            && let Some(quantum) = prep.warp.render_quantum_frames()
        {
            let shape = self
                .session
                .root_view
                .output
                .get()
                .stream_shape
                .ok_or(SessionError::NoContext)?;
            if let Err(error) = shape.playback_buffers(quantum, prep.response_budget_frames) {
                if self.session.deck_nodes.is_empty() {
                    graph::idle(&mut self.session)?;
                    graph::drop_idle_context(&mut self.session)?;
                }
                return Err(error.into());
            }
        }
        Ok(())
    }
}

impl<S, D> HostSettingsExec<()> for HostCore<S, D>
where
    S: HasPool<f32> + Send + Sync + 'static,
    D: ?Sized + HostedDeck<S>,
{
    type At = When<SessionFrame>;
    type Output = Result<Option<Seq>, PlayError>;

    /// Takes any change, so a sample rate still restarts the output within
    /// the session maximum.
    fn exec_live(&mut self, change: HostSettingsChange, at: Self::At, cx: &mut ()) -> Self::Output {
        if let HostSettingsChange::Tempo(value) = change {
            self.request_tempo(value, at)
        } else {
            self.session.exec(change, at, cx)
        }
    }

    fn exec_tempo(&mut self, value: crate::api::Tempo, at: Self::At, _cx: &mut ()) -> Self::Output {
        self.request_tempo(value, at)
    }

    delegate::delegate! {
        to self.session {
            fn exec_sample_rate(&mut self, value: NonZeroU32, at: Self::At, cx: &mut ()) -> Self::Output;
        }
    }
}

impl<S, D> HostOwner<S> for HostCore<S, D>
where
    S: HasPool<f32> + Send + Sync + 'static,
    D: ?Sized + HostedDeck<S>,
{
    type Command = HostCommand<D>;
    type Deck = D;

    fn apply(&mut self, command: Self::Command) -> Result<Option<Seq>, PlayError> {
        match command {
            HostCommand::RegisterSampler(registration) => {
                self.register_sampler(*registration).map(|()| None)
            }
            HostCommand::SamplerInterruption(kind) => {
                self.session.sampler_interruption = Some(kind);
                let links = self
                    .session
                    .deck_nodes
                    .iter_mut()
                    .filter_map(|deck| deck.sampler.as_mut());
                for link in links {
                    link.interrupt(kind);
                }
                self.session.publish_root();
                Ok(None)
            }
            HostCommand::Register { id, deck } => self.register(id, deck).map(|()| None),
            HostCommand::Configure(change, at) => self.exec(change, at, &mut ()),
            HostCommand::Fx { at, changes } => self.session.exec_fx(at, &changes),
            HostCommand::Close(id) => self.close(id).map(|()| None),
            HostCommand::Release(id) => self.release(id).map(|()| None),
            HostCommand::AttachOutputs { tap, outputs } => {
                tap::attach(&mut self.session, tap, outputs)
                    .map(|()| None)
                    .map_err(Into::into)
            }
            HostCommand::DetachOutputs { tap } => {
                tap::detach(&mut self.session, tap);
                Ok(None)
            }
            HostCommand::SetOutputDevice(selection) => {
                crate::session::dispatch::select_output_device(&mut self.session, selection)
                    .map(|()| None)
                    .map_err(Into::into)
            }
            HostCommand::Restart => self.restart().map(|()| None),
        }
    }

    fn begin_pass(&mut self) {
        self.session.begin_iteration();
        let timed = self.clock();
        let output = self.session.root_view.output.get();
        loop {
            let receipt = {
                let mut receipts = self.dispatcher.receipts();
                receipts.next()
            };
            let Some(receipt) = receipt else {
                break;
            };
            let owner = self
                .decks
                .0
                .iter()
                .position(|(_, record)| record.dispatches.contains(&receipt.seq()));
            let Some(index) = owner else {
                if let Some(index) = self
                    .retired_dispatches
                    .iter()
                    .position(|seq| *seq == receipt.seq())
                {
                    self.retired_dispatches.remove(index);
                    if let Outcome::Applied {
                        data: Dispatched::Loaded(loaded),
                        ..
                    } = receipt.outcome()
                    {
                        self.retired_lanes.push(loaded.lane);
                    }
                    continue;
                }
                tracing::error!(seq = ?receipt.seq(), "dispatcher receipt has no owning deck");
                continue;
            };
            let record = &mut self.decks.0[index].1;
            record.dispatches.retain(|seq| *seq != receipt.seq());
            if let Some(mut port) = self
                .session
                .channel
                .as_mut()
                .and_then(|channel| channel.scope(record.scope))
            {
                let mut deck = DeckVisit::open(
                    record,
                    &mut port,
                    &mut self.dispatcher,
                    timed,
                    &output,
                    &self.session.timeline,
                );
                deck.deck
                    .settle(TrackReceipt::Loaded(receipt), deck.pass, &mut deck.out);
            }
        }
        while self.dispatcher.available() != 0 {
            let Some(lane) = self.retired_lanes.last().copied() else {
                break;
            };
            match self.dispatcher.send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: vec![kithara_render::DispatcherCommand::Release(lane)],
                },
            ) {
                Ok(seq) => {
                    self.retired_lanes.pop();
                    self.retired_dispatches.push(seq);
                }
                Err(error) => {
                    tracing::error!(?error, "a retired load's lane could not be released");
                    break;
                }
            }
        }
        self.retire_stopped_scopes();
        self.poll_tempo();
        self.route_receipts(timed);
        self.poll_events();
    }

    fn clock(&self) -> Option<PassClock> {
        self.session.iteration_clock
    }

    fn each_deck(&mut self, visit: &mut dyn FnMut(DeckId, &mut D, &mut Outbox<'_>, DeckPass<'_>)) {
        let timed = self.clock();
        let output = self.session.root_view.output.get();
        let Some(channel) = &mut self.session.channel else {
            return;
        };
        for (id, record) in &mut self.decks.0 {
            let Some(mut port) = channel.scope(record.scope) else {
                continue;
            };
            let mut deck = DeckVisit::open(
                record,
                &mut port,
                &mut self.dispatcher,
                timed,
                &output,
                &self.session.timeline,
            );
            visit(*id, deck.deck, &mut deck.out, deck.pass);
        }
    }

    fn host_room(&self) -> usize {
        self.session.channel.as_ref().map_or(0, Port::available)
    }

    fn pass(&mut self) -> Vec<HostSettled> {
        if let Err(error) = tick_session(&mut self.session) {
            tracing::warn!(%error, "host graph pass failed");
        }
        self.session.publish_staged();
        self.retire_abandoned_samplers();
        self.retire_stopped_scopes();
        self.poll_tempo();
        self.route_receipts(self.clock());
        self.poll_tempo();
        self.session
            .settled
            .append(&mut self.session.tempo_admission.answers);
        self.session.publish_staged();
        let root_pending =
            self.session.tempo_admission.is_pending() || self.session.timeline.has_shared_pending();
        let deck_demand = self.session.has_live_sampler()
            || root_pending
            || !self.retired_dispatches.is_empty()
            || !self.retired_lanes.is_empty()
            || self
                .decks
                .0
                .iter()
                .any(|(_, record)| !record.dispatches.is_empty() || record.deck.wants_output());
        let held = !self.session.deck_nodes.is_empty();
        if let Err(error) =
            crate::session::activity::sync_stream_activity(&mut self.session, deck_demand, held)
        {
            tracing::warn!(%error, "host stream activity sync failed");
        }
        if self.session.stream.is_none()
            && !held
            && !root_pending
            && let Err(error) = graph::drop_idle_context(&mut self.session)
        {
            tracing::warn!(%error, "empty stopped host context could not retire");
        }
        self.publish_root();
        std::mem::take(&mut self.session.settled)
    }

    fn poll_output(&mut self) -> std::task::Poll<Result<(), PlayError>> {
        if !matches!(self.session.ctx.as_ref(), Some(ctx) if ctx.output_starting()) {
            return std::task::Poll::Ready(Ok(()));
        }
        if let Err(error) = crate::session::state::ensure_ctx(&mut self.session) {
            return std::task::Poll::Ready(Err(error.into()));
        }
        match self.session.ctx.as_ref() {
            Some(ctx) if ctx.output_starting() => std::task::Poll::Pending,
            _ => std::task::Poll::Ready(Ok(())),
        }
    }

    #[cfg(feature = "offline")]
    fn prepare_offline(&mut self) -> Result<(), PlayError> {
        crate::session::state::ensure_ctx(&mut self.session)?;
        if matches!(self.session.stream, Some(SessionStream::Offline(_))) {
            Ok(())
        } else {
            Err(PlayError::Internal(
                "host is not configured for offline rendering".to_owned(),
            ))
        }
    }

    #[cfg(not(feature = "offline"))]
    fn prepare_offline(&mut self) -> Result<(), PlayError> {
        Err(PlayError::Internal(
            "offline rendering requires the offline feature".to_owned(),
        ))
    }

    fn register(&mut self, id: DeckId, deck: Box<D>) -> Result<(), PlayError> {
        self.register_deck(id, deck)
    }

    fn release_id(command: &Self::Command) -> Option<DeckId> {
        if let HostCommand::Release(id) = command {
            Some(*id)
        } else {
            None
        }
    }

    fn blocked_release(&mut self, id: DeckId) -> Option<PlayError> {
        self.session
            .deck_nodes
            .iter()
            .any(|deck| deck.id == id && deck.sampler.as_ref().is_some_and(|link| !link.retired()))
            .then_some(PlayError::NotReady)
    }

    #[cfg(feature = "offline")]
    fn render_offline(
        &mut self,
        position: u64,
        frames: usize,
        output: &mut [f32],
    ) -> Result<(), PlayError> {
        let clock = self
            .session
            .ctx
            .as_ref()
            .ok_or_else(|| PlayError::Internal("offline context is not prepared".to_owned()))?
            .audio_clock()
            .samples
            .0;
        let Some(SessionStream::Offline(stream)) = &mut self.session.stream else {
            return Err(PlayError::Internal(
                "offline stream is not prepared".to_owned(),
            ));
        };
        let result = stream
            .render(
                position,
                SessionFrame::new(clock),
                frames,
                output,
                &mut self.session.deck_nodes,
            )
            .map_err(|error| PlayError::Internal(error.to_string()));
        if let Some((task, _)) = &self.dispatcher_task {
            task.control().wake();
        }
        result
    }

    #[cfg(not(feature = "offline"))]
    fn render_offline(
        &mut self,
        _position: u64,
        _frames: usize,
        _output: &mut [f32],
    ) -> Result<(), PlayError> {
        Err(PlayError::Internal(
            "offline rendering requires the offline feature".to_owned(),
        ))
    }

    fn require_continuous_output(&mut self) {
        self.session.stream_activity.continuous = true;
    }

    fn transport(&mut self) -> Option<crate::api::SessionTransportSnapshot> {
        if self.session.output_phase == OutputPhase::Suspended {
            return None;
        }
        self.session
            .transport_observation
            .as_mut()?
            .read()
            .snapshot()
    }

    fn with_deck(
        &mut self,
        id: DeckId,
        visit: &mut dyn FnMut(&mut D, &mut Outbox<'_>, DeckPass<'_>),
    ) -> Result<(), PlayError> {
        let index = self.decks.index(id)?;
        let timed = self.clock();
        let output = self.session.root_view.output.get();
        let record = &mut self.decks.0[index].1;
        let mut port = self
            .session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)?
            .scope(record.scope)
            .ok_or(PlayError::Closed)?;
        let mut deck = DeckVisit::open(
            record,
            &mut port,
            &mut self.dispatcher,
            timed,
            &output,
            &self.session.timeline,
        );
        visit(deck.deck, &mut deck.out, deck.pass);
        Ok(())
    }
}

impl<S, D> HostCore<S, D>
where
    D: ?Sized + HostedDeck<S>,
{
    fn poll_events(&mut self) {
        let output = self.session.root_view.output.get();
        if let Some(clock) = self.session.iteration_clock
            && let Some(channel) = &mut self.session.channel
        {
            for (_, record) in &mut self.decks.0 {
                let Some(mut port) = channel.scope(record.scope) else {
                    continue;
                };
                let deck = DeckVisit::open(
                    record,
                    &mut port,
                    &mut self.dispatcher,
                    Some(clock),
                    &output,
                    &self.session.timeline,
                );
                let DeckVisit {
                    deck,
                    receipts,
                    mut out,
                    pass,
                } = deck;
                for event in receipts.drain() {
                    deck.settle(TrackReceipt::Event(event), pass, &mut out);
                }
            }
        }
    }

    fn retire_stopped_scopes(&mut self) {
        #[cfg(feature = "offline")]
        if let Some(SessionStream::Offline(stream)) = &mut self.session.stream {
            if let Err(error) = stream.retire_closing() {
                tracing::error!(%error, "parked offline transport could not retire its scopes");
            }
            return;
        }
        if self.session.stream.is_some() {
            return;
        }
        if let Some(store) = self
            .session
            .ctx
            .as_mut()
            .and_then(|ctx| ctx.proc_store_mut())
            && let Some(transport) = store.try_get_mut::<TransportState>()
            && let Err(error) = transport.retire_closing()
        {
            tracing::error!(%error, "stopped transport could not retire its scopes");
        }
    }

    fn route_receipts(&mut self, clock: Option<PassClock>) {
        let output = self.session.root_view.output.get();
        let mut moved = Vec::new();
        loop {
            let Some(receipt) = self
                .session
                .channel
                .as_mut()
                .and_then(ScopedSender::receipt)
            else {
                break;
            };
            match receipt {
                ScopedReceipt::Root(receipt) => {
                    crate::session::queue::settle_receipt(&mut self.session, &receipt, &mut moved);
                }
                ScopedReceipt::Scope(scope, receipt) => {
                    let Some(index) = self
                        .decks
                        .0
                        .iter()
                        .position(|(_, record)| record.scope == scope)
                    else {
                        tracing::error!(?scope, "scope receipt has no owning deck");
                        continue;
                    };
                    let record = &mut self.decks.0[index].1;
                    let mix = record.mix.settle(&receipt).is_some();
                    let effects = receipt.batch().commands.iter().any(|part| {
                        matches!(
                            part,
                            DeckPart::Eq(_)
                                | DeckPart::Program { .. }
                                | DeckPart::Returned(kithara_render::bridge::Returned::Program(_))
                                | DeckPart::Returned(kithara_render::bridge::Returned::Eq(_))
                        )
                    });
                    if mix || effects {
                        let outcome = match receipt.outcome() {
                            Outcome::Applied { at, .. } => Ok(*at),
                            Outcome::Rejected(reason) => Err(map_deck_rejection(*reason)),
                        };
                        self.session.settled.push(HostSettled::Batch {
                            seq: receipt.seq(),
                            outcome,
                        });
                    }
                    if let Some(mut port) = self
                        .session
                        .channel
                        .as_mut()
                        .and_then(|channel| channel.scope(scope))
                    {
                        let seq = receipt.seq();
                        let (outcome, mut batch) = receipt.into();
                        let mut deck = DeckVisit::open(
                            record,
                            &mut port,
                            &mut self.dispatcher,
                            clock,
                            &output,
                            &self.session.timeline,
                        );
                        deck.deck.settle(
                            TrackReceipt::Deck {
                                seq,
                                outcome: &outcome,
                                batch: &mut batch,
                            },
                            deck.pass,
                            &mut deck.out,
                        );
                    }
                }
                ScopedReceipt::Closed(scope) => {
                    if let Some(deck) = self.session.deck_nodes.iter().find(|deck| {
                        deck.sampler
                            .as_ref()
                            .is_some_and(|link| link.scope() == scope)
                    }) {
                        let id = deck.id;
                        if let Err(error) = graph::remove_deck(&mut self.session, id) {
                            tracing::error!(%error, ?id, "sampler node retirement failed");
                        }
                        self.session.settled.push(HostSettled::Closed { deck: id });
                        continue;
                    }
                    let Some(index) = self
                        .decks
                        .0
                        .iter()
                        .position(|(_, record)| record.scope == scope)
                    else {
                        continue;
                    };
                    let id = self.decks.0[index].0;
                    if self.session.deck_nodes.iter().any(|deck| deck.id == id)
                        && let Err(error) = graph::remove_deck(&mut self.session, id)
                    {
                        tracing::error!(%error, ?id, "closed deck node could not be reclaimed");
                        continue;
                    }
                    let (_, mut record) = self.decks.0.remove(index);
                    self.retired_dispatches.append(&mut record.dispatches);
                    record.deck.release();
                    self.session.settled.push(HostSettled::Closed { deck: id });
                }
            }
        }
        crate::session::queue::place_moved(&mut self.session, moved);
    }
}

/// A deck record split into what one pass lends.
struct DeckVisit<'a, D: ?Sized> {
    deck: &'a mut D,
    receipts: &'a mut DeckEvents,
    out: Outbox<'a>,
    pass: DeckPass<'a>,
}

impl<'a, D: ?Sized> DeckVisit<'a, D> {
    /// Splits `record` into what the pass lends. A pass on the session clock
    /// also carries its view in the outbox.
    fn open<S>(
        record: &'a mut Deck<S, D>,
        port: &'a mut dyn Port<DeckProtocol>,
        dispatcher: &'a mut Sender<DispatcherProtocol<ResourceLoad>>,
        clock: Option<PassClock>,
        output: &'a OutputSnapshot,
        timeline: &'a SessionTimeline,
    ) -> Self {
        let timed = clock.is_some();
        let clock = clock.unwrap_or_default();
        let snapshot = record.snapshot.read();
        let pass = DeckPass {
            mix: *record.mix.config(),
            suspended: record
                .suspended_at
                .is_some_and(|at| snapshot.blocks <= at.saturating_add(1)),
            now: clock.now,
            delivery: clock.delivery,
            deck_delivery: clock.deck_delivery,
            output,
            deck: snapshot,
            tempo_revision: timeline.tempo_revision(),
            planned_tempo: timeline.trajectory(),
        };
        let mut out = Outbox::new(port, dispatcher)
            .with_waker(record.admission_waker.clone())
            .lend_mix(&mut record.mix)
            .lend_session(
                &mut record.suspended_at,
                &record.session_bus,
                snapshot.blocks,
            )
            .track_dispatches(&mut record.dispatches);
        if timed {
            out = out.in_pass(pass);
        }
        Self {
            deck: &mut record.deck,
            receipts: &mut record.receipts,
            out,
            pass,
        }
    }
}

fn map_deck_rejection(reason: Rejection<DeckRefusal>) -> Rejection<PlayError> {
    match reason {
        Rejection::Late => Rejection::Late,
        Rejection::Stale => Rejection::Stale,
        Rejection::Aborted => Rejection::Aborted,
        Rejection::Unanswered => Rejection::Unanswered,
        Rejection::Refused(reason) => Rejection::Refused(PlayError::Deck(reason)),
    }
}

impl<S: 'static, D: ?Sized + HostedDeck<S>> HostCore<S, D> {
    fn close_decks_for_shutdown(&mut self) {
        let links = self
            .session
            .deck_nodes
            .iter()
            .filter_map(|deck| deck.sampler.as_ref());
        for link in links {
            link.retire();
            if let Some(channel) = &mut self.session.channel {
                let _ = channel.close(link.scope());
            }
        }
        for (_, record) in &mut self.decks.0 {
            if let Some(channel) = &mut self.session.channel {
                if let Some(mut port) = channel.scope(record.scope) {
                    let mut out =
                        Outbox::new(&mut port, &mut self.dispatcher).lend_mix(&mut record.mix);
                    if let Err(error) = record.deck.close(&mut out) {
                        tracing::warn!(%error, "host deck close failed during shutdown");
                    }
                }
                if !record.releasing {
                    let _ = channel.close(record.scope);
                }
            }
        }
        if let Some(channel) = &mut self.session.channel {
            let _ = channel.publish();
        }
    }
}

impl<S: 'static, D: ?Sized + HostedDeck<S>> Drop for HostCore<S, D> {
    #[kithara_test_utils::kithara::hang_watchdog(name = "host owner processor shutdown", timeout = kithara_test_utils::hang::default_timeout().min(kithara_platform::time::Duration::from_secs(4)))]
    fn drop(&mut self) {
        self.close_decks_for_shutdown();
        self.session.stream = None;
        if let Some(ctx) = &mut self.session.ctx {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let deactivated = ctx.deactivate_blocking(
                    kithara_platform::time::Duration::from_secs(3).min(__hang_detector.remaining()),
                );
                hang_tick!();
                if let Err(error) = deactivated {
                    tracing::error!(?error, "host processor did not return during shutdown");
                    return;
                }
                hang_reset!();
            }
            #[cfg(target_arch = "wasm32")]
            {
                ctx.request_deactivate();
                if let Some(mut context) = self.session.ctx.take() {
                    let mut channel = self.session.channel.take();
                    let mut decks: Vec<_> = self
                        .decks
                        .0
                        .drain(..)
                        .map(|(_, record)| (record.scope, record.deck))
                        .collect();
                    let dispatcher_task = self.dispatcher_task.take();
                    let root_view = self.session.root_view.clone();
                    drop(kithara_platform::tokio::task::spawn(async move {
                        let mut retired = false;
                        loop {
                            hang_tick!();
                            if let Err(error) = context.update() {
                                tracing::warn!(?error, "browser shutdown graph update failed");
                            }
                            if !retired && graph::retire_browser_transport(&mut context) {
                                retired = true;
                                hang_reset!();
                            }
                            if let Some(channel) = &mut channel {
                                while let Some(receipt) = channel.receipt() {
                                    hang_tick!();
                                    if let ScopedReceipt::Closed(scope) = receipt
                                        && let Some(index) =
                                            decks.iter().position(|(held, _)| *held == scope)
                                    {
                                        let (_, mut deck) = decks.remove(index);
                                        deck.release();
                                        hang_reset!();
                                    }
                                }
                            }
                            if retired && decks.is_empty() {
                                break;
                            }
                            let mut budget = kithara_platform::time::Duration::ZERO;
                            hang_park!(|remaining| budget = remaining);
                            let _real_io = kithara_platform::flash::real_io();
                            let _ = kithara_platform::time::timeout(
                                budget,
                                kithara_platform::time::sleep(crate::consts::SESSION_PUMP_INTERVAL),
                            )
                            .await;
                        }
                        root_view.publish_decks(std::iter::empty());
                        drop(dispatcher_task);
                        drop(context);
                        drop(channel);
                    }));
                }
                return;
            }
        }
        self.retire_stopped_scopes();
        self.route_receipts(self.session.iteration_clock.map(|_| PassClock::default()));
    }
}
