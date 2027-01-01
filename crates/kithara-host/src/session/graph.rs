use firewheel::{channel_config::ChannelCount, node::NodeID};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_command::ScopeId;
use kithara_events::EventBus;
use kithara_output::OutputGroup;
use kithara_render::rt::MixerInputs;
use kithara_warp::MapAxis;
use ringbuf::traits::Producer;
use smallvec::SmallVec;
use tracing::{debug, warn};

use super::{
    SessionError,
    state::{
        DeckNode, OutputPhase, RetiredDeck, SessionState, TapSlot, add_graph_node, ensure_ctx,
    },
    transport::TransportState,
};
use crate::{
    DeckId, SamplerRegistration,
    consts::{STEREO_CHANNELS, STEREO_PORTS},
    rt::{PlayerNode, TapNode},
    sampler::{SamplerNode, SamplerWiring},
    session::context::{GraphError, SessionGraph},
};

pub(crate) fn install_deck<T, S>(
    state: &mut SessionState<T, S>,
    id: DeckId,
    inputs: MixerInputs,
    pools: PoolRegion<S>,
    bus: Option<EventBus>,
) -> Result<(), SessionError>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    if state.deck_nodes.iter().any(|deck| deck.id == id) {
        return Err(SessionError::DeckAttached(id));
    }
    ensure_ctx(state)?;
    let ctx = state.ctx.as_mut().ok_or(SessionError::NoContext)?;
    let bypass = inputs.source_layout().bypass;
    #[cfg(feature = "offline")]
    let (player, offline) = if matches!(state.stream, Some(super::state::SessionStream::Offline(_)))
    {
        {
            let (player, offline) = PlayerNode::<S, TransportState>::offline(inputs, pools);
            (player, Some(offline))
        }
    } else {
        (PlayerNode::<S, TransportState>::new(inputs, pools), None)
    };
    #[cfg(not(feature = "offline"))]
    let player = PlayerNode::<S, TransportState>::new(inputs, pools);
    let shape = ctx.negotiated_shape().ok_or(SessionError::NoContext)?;
    let node = add_graph_node(ctx, player)?;
    let prepared = PlayerNode::<S, TransportState>::prepare_at(ctx, node, shape)
        .map_err(|error| SessionError::Graph(error.to_string()));
    let deck = DeckNode {
        sampler: None,
        id,
        node,
        bus,
        bus_taps: Vec::new(),
        #[cfg(feature = "offline")]
        offline,
    };
    connect_deck_outputs(state, deck, prepared, None, bypass)
}

pub(crate) fn install_sampler<T, S>(
    state: &mut SessionState<T, S>,
    registration: SamplerRegistration,
) -> Result<(), SessionError>
where
    S: HasPool<f32>,
{
    let id = registration.id;
    let buses = registration.bus_count;
    let install_node = registration.install_node;
    let master = state
        .session_output_node_id
        .ok_or(SessionError::NoContext)?;
    let (shape, prior_reserved) = {
        let ctx = state.ctx.as_mut().ok_or(SessionError::NoContext)?;
        let shape = ctx.negotiated_shape().ok_or(SessionError::NoContext)?;
        validate_sampler_graph(ctx, master, buses)?;
        let prior_reserved = ctx
            .reserve()
            .map_err(|error| SessionError::Graph(error.to_string()))?;
        (shape, prior_reserved)
    };
    let attached = match registration.attach(shape, &state.output.pools) {
        Ok(attached) => attached,
        Err(error) => {
            if let Some(ctx) = state.ctx.as_mut() {
                ctx.restore_reservation(prior_reserved);
            }
            return Err(error);
        }
    };
    let scope = match state
        .channel
        .as_mut()
        .ok_or(SessionError::NoContext)
        .and_then(|channel| {
            channel
                .open(0)
                .map_err(|error| SessionError::Graph(error.to_string()))
        }) {
        Ok(scope) => scope,
        Err(error) => {
            if let Some(ctx) = state.ctx.as_mut() {
                ctx.restore_reservation(prior_reserved);
            }
            return Err(error);
        }
    };
    let (sampler, link, wiring) = attached.into_parts(scope, state.sampler_interruption);
    let node = match state
        .ctx
        .as_mut()
        .ok_or(SessionError::NoContext)
        .and_then(|ctx| install_node(ctx, sampler))
    {
        Ok(node) => node,
        Err(error) => {
            link.retire();
            abandon_scope(state, scope);
            if let Some(ctx) = state.ctx.as_mut() {
                ctx.restore_reservation(prior_reserved);
            }
            return Err(error);
        }
    };
    let deck = DeckNode {
        sampler: Some(link),
        id,
        node,
        bus: None,
        bus_taps: Vec::new(),
        #[cfg(feature = "offline")]
        offline: None,
    };
    connect_deck(state, deck, Ok(()), Some(wiring))
}

fn validate_sampler_graph(
    ctx: &mut SessionGraph,
    master: NodeID,
    buses: usize,
) -> Result<(), SessionError> {
    let _ = u32::try_from(buses.saturating_mul(STEREO_CHANNELS))
        .ok()
        .and_then(ChannelCount::new)
        .ok_or_else(|| SessionError::Graph("sampler output channels exceed graph limit".into()))?;
    let Some(master_channels) = ctx.node_channel_config(master) else {
        return Err(SessionError::Graph(
            "session output master node is missing".into(),
        ));
    };
    if master == ctx.graph_in_node_id() || master_channels.num_inputs.get() < STEREO_PORTS {
        return Err(SessionError::Graph(
            "session output master node lacks stereo inputs".into(),
        ));
    }
    ctx.cycle_detected()
        .map_err(|error| SessionError::Graph(error.to_string()))?;
    if let Some(error) = ctx.output_error() {
        return Err(SessionError::Graph(format!("{error:?}")));
    }
    Ok(())
}

pub(crate) fn abandon_scope<T, S>(state: &mut SessionState<T, S>, scope: ScopeId) {
    if let Some(channel) = state.channel.as_mut() {
        let _ = channel.close(scope);
        let _ = channel.publish();
    }
    if let Some(abandoned) = state.abandoned_scopes.as_mut() {
        let _ = abandoned.try_push(scope);
    }
}

fn connect_deck<T, S>(
    state: &mut SessionState<T, S>,
    deck: DeckNode,
    prepared: Result<(), SessionError>,
    sampler: Option<SamplerWiring>,
) -> Result<(), SessionError> {
    connect_deck_outputs(state, deck, prepared, sampler, false)
}

fn connect_deck_outputs<T, S>(
    state: &mut SessionState<T, S>,
    mut deck: DeckNode,
    prepared: Result<(), SessionError>,
    mut sampler: Option<SamplerWiring>,
    bypass: bool,
) -> Result<(), SessionError> {
    let ctx = state.ctx.as_mut().ok_or(SessionError::NoContext)?;
    let node = deck.node;
    let installed = prepared.and_then(|()| {
        let master = state
            .session_output_node_id
            .ok_or(SessionError::NoContext)?;
        if let Some(wiring) = sampler.take() {
            connect_sampler_buses(ctx, node, master, wiring, &mut deck.bus_taps)?;
        } else {
            connect_stereo(ctx, node, master, "connect deck mixer to master")?;
            connect_sends(ctx, node, &state.session_send_node_ids)?;
            if bypass {
                let master_node = state.output.master_node_id.ok_or(SessionError::NoContext)?;
                connect_bypass(ctx, node, master_node)?;
            }
        }
        ctx.cycle_detected()
            .map_err(|error| SessionError::Graph(error.to_string()))?;
        ctx.update()
            .map_err(|error| SessionError::Graph(format!("{error:?}")))?;
        Ok(())
    });
    if let Err(error) = installed {
        if let Some(link) = deck.sampler.take() {
            let scope = link.scope();
            link.retire();
            let staged = retire_deck_nodes(ctx, &mut deck);
            if !staged {
                state.retired_decks.push(RetiredDeck { deck, staged });
            }
            abandon_scope(state, scope);
            return Err(error);
        }
        let staged = retire_deck_nodes(ctx, &mut deck);
        state.retired_decks.push(RetiredDeck { deck, staged });
        return Err(error);
    }
    state.deck_nodes.push(deck);
    Ok(())
}

fn connect_sampler_buses(
    ctx: &mut SessionGraph,
    node: NodeID,
    master: NodeID,
    wiring: SamplerWiring,
    taps: &mut Vec<NodeID>,
) -> Result<(), SessionError> {
    for route in wiring.bus_outputs {
        let tap_id = add_graph_node(ctx, TapNode::new(route.outputs))?;
        taps.push(tap_id);
        let index = u32::try_from(route.bus_index).unwrap_or(u32::MAX);
        let base = index.saturating_mul(STEREO_PORTS);
        ctx.connect(
            node,
            tap_id,
            &[(base, 0), (base.saturating_add(1), 1)],
            false,
        )
        .map_err(|err| SessionError::Graph(format!("connect sampler bus tap failed: {err}")))?;
    }
    let ports: SmallVec<[(u32, u32); 64]> = (0..wiring.buses)
        .flat_map(|bus| {
            let index = u32::try_from(bus).unwrap_or(u32::MAX);
            let base = index.saturating_mul(STEREO_PORTS);
            [(base, 0), (base.saturating_add(1), 1)]
        })
        .collect();
    ctx.connect(node, master, &ports, false).map_err(|err| {
        SessionError::Graph(format!("connect sampler buses to master failed: {err}"))
    })?;
    Ok(())
}

fn retire_deck_nodes(ctx: &mut SessionGraph, deck: &mut DeckNode) -> bool {
    for tap in &deck.bus_taps {
        TapNode::evict(ctx, *tap);
    }
    SamplerNode::evict(ctx, deck.node);
    let mut staged = true;
    deck.bus_taps.retain(|tap| {
        if ctx.remove_node(*tap).is_ok() {
            false
        } else {
            staged = false;
            true
        }
    });
    if ctx.remove_node(deck.node).is_err() {
        staged = false;
    }
    staged
}

/// Removes a deck node after its command scope reports Closed.
pub(crate) fn remove_deck<T, S>(
    state: &mut SessionState<T, S>,
    id: DeckId,
) -> Result<(), SessionError> {
    let index = state
        .deck_nodes
        .iter()
        .position(|deck| deck.id == id)
        .ok_or(SessionError::DeckNotFound(id))?;
    let removed = state.deck_nodes.remove(index);
    #[cfg(feature = "offline")]
    let removed = {
        let mut removed = removed;
        removed.offline.take();
        removed
    };
    state.retired_decks.push(RetiredDeck {
        deck: removed,
        staged: false,
    });
    flush_retired(state)?;
    Ok(())
}

pub(crate) fn flush_retired<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    let Some(ctx) = &mut state.ctx else {
        return Ok(());
    };
    for retired in &mut state.retired_decks {
        if retired.staged {
            continue;
        }
        let mut full = false;
        while let Some(&tap) = retired.deck.bus_taps.last() {
            TapNode::evict(ctx, tap);
            match ctx.remove_node(tap) {
                Ok(_) => {
                    retired.deck.bus_taps.pop();
                }
                Err(GraphError::Full) => {
                    full = true;
                    break;
                }
                Err(error) => return Err(SessionError::Graph(error.to_string())),
            }
        }
        if full {
            break;
        }
        SamplerNode::evict(ctx, retired.deck.node);
        match ctx.remove_node(retired.deck.node) {
            Ok(_) => retired.staged = true,
            Err(GraphError::Full) => break,
            Err(error) => return Err(SessionError::Graph(error.to_string())),
        }
        ctx.update()
            .map_err(|error| SessionError::Graph(error.to_string()))?;
    }
    if ctx.quiescent() {
        ctx.update()
            .map_err(|error| SessionError::Graph(error.to_string()))?;
        state.retired_decks.retain(|retired| !retired.staged);
    }
    tap::flush(state)
}

/// Stops the stream while retaining its context, scopes and applied settings.
/// A session that retains its output keeps its live stream while idle.
pub(crate) fn idle<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    if state.retains_output
        || state.ctx.is_none()
        || (state.stream.is_some() && state.cycles.demand() > 0)
    {
        return Ok(());
    }
    let observed = state
        .transport_observation
        .as_mut()
        .ok_or_else(|| SessionError::Graph("session transport observation is missing".to_owned()))?
        .read()
        .session_grid();
    let mut generation = state
        .reserved_session_grid
        .map_or(Ok(observed), |reserved| reserved.promote(observed))
        .map_err(|error| SessionError::Graph(error.message().to_owned()))?;
    generation
        .advance_restart()
        .map_err(|error| SessionError::Graph(error.message().to_owned()))?;
    let stamp = generation
        .stamp()
        .map_err(|error| SessionError::Graph(error.message().to_owned()))?;
    let MapAxis::Session(axis) = state.root.grid().axis() else {
        return Err(SessionError::Graph(
            "session host published a non-session grid axis".to_owned(),
        ));
    };
    state
        .root
        .publish_unavailable(stamp, axis.sample_rate(), generation.epoch());
    state.reserved_session_grid = Some(generation);
    state.iteration_clock = None;
    state.publish_staged();
    state.stream = None;
    #[cfg(target_arch = "wasm32")]
    state
        .ctx
        .as_mut()
        .ok_or(SessionError::NoContext)?
        .request_deactivate();
    state.output_phase = OutputPhase::Idle;
    if state.cycles.retained() {
        state.retire_runtime();
    }
    state.publish_root();
    Ok(())
}

/// Detaches an empty, stopped context after every scope is Closed and its owner
/// has settled the root receipts. Processor return gates physical reclamation.
pub(crate) fn drop_idle_context<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    if state.retains_output || (state.stream.is_some() && state.cycles.demand() > 0) {
        return Ok(());
    }
    if !state.deck_nodes.is_empty() || state.stream.is_some() {
        return Err(SessionError::Graph(
            "cannot drop a context with deck nodes or a running stream".to_owned(),
        ));
    }
    if state.ctx.is_none() {
        return Ok(());
    }
    state.retire_runtime();
    state.settings.abandon();
    let abandoned = state.timeline.abandon();
    state.settled.extend(abandoned);
    state.unsettled.clear();
    state.fx_due_removal.clear();
    state.edit_base = state.last_edit;
    state.retired_decks.clear();
    state
        .retired_contexts
        .extend(state.ctx.take().filter(|ctx| ctx.is_active()));
    state.abandoned_scopes = None;
    state.channel = None;
    state.transport_observation = None;
    state.cycle_observation = None;
    state.session_output_node_id = None;
    state.session_send_node_ids.clear();
    state.session_limiter_node_id = None;
    state.session_metronome_node_id = None;
    for tap in [crate::api::Tap::Master, crate::api::Tap::Output] {
        let slot = state.taps.slot(tap);
        if matches!(slot, Some(TapSlot::Installed(_) | TapSlot::Retiring(_))) {
            *slot = None;
        }
    }
    state.publish_root();
    Ok(())
}

fn connect_stereo(
    fw_ctx: &mut SessionGraph,
    from: NodeID,
    to: NodeID,
    label: &'static str,
) -> Result<(), SessionError> {
    fw_ctx
        .connect(from, to, &[(0, 0), (1, 1)], false)
        .map(|_| ())
        .map_err(|err| SessionError::Graph(format!("{label} failed: {err}")))
}

/// Feed each send pair of `deck`, after its main pair, into the send of its slot.
fn connect_sends(
    fw_ctx: &mut SessionGraph,
    deck: NodeID,
    sends: &[NodeID],
) -> Result<(), SessionError> {
    for (pair, send) in (1_u32..).zip(sends) {
        fw_ctx
            .connect(deck, *send, &[(2 * pair, 0), (2 * pair + 1, 1)], false)
            .map_err(|err| SessionError::Graph(format!("connect deck send failed: {err}")))?;
    }
    Ok(())
}

/// Connects the deck's last output pair, its bypass, straight to the session master.
fn connect_bypass(
    ctx: &mut SessionGraph,
    deck: NodeID,
    master: NodeID,
) -> Result<(), SessionError> {
    let outputs = ctx
        .node_channel_config(deck)
        .and_then(|config| config.num_outputs.get().checked_sub(2))
        .ok_or_else(|| SessionError::Graph("bypass pair missing on the deck node".into()))?;
    ctx.connect(deck, master, &[(outputs, 0), (outputs + 1, 1)], false)
        .map(|_| ())
        .map_err(|err| SessionError::Graph(format!("connect deck bypass to master failed: {err}")))
}

pub(crate) mod tap {
    use super::*;
    use crate::api::Tap;

    pub(crate) fn attach<T, S>(
        state: &mut SessionState<T, S>,
        tap: Tap,
        outputs: OutputGroup,
    ) -> Result<(), SessionError> {
        if state.taps.slot(tap).is_some() {
            return Err(SessionError::TapActive);
        }
        let Some(from) = source(state, tap) else {
            *state.taps.slot(tap) = Some(TapSlot::Requested(outputs));
            return Ok(());
        };
        install(state, tap, from, outputs)
    }

    pub(crate) fn detach<T, S>(state: &mut SessionState<T, S>, tap: Tap) {
        let slot = state.taps.slot(tap);
        if let Some(TapSlot::Installed(id)) = slot {
            *slot = Some(TapSlot::Retiring(*id));
        }
        if let Err(error) = flush(state) {
            warn!(%error, ?tap, "session tap retirement failed");
        }
    }

    pub(crate) fn flush<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
        let Some(ctx) = &mut state.ctx else {
            return Ok(());
        };
        for tap in [Tap::Master, Tap::Output] {
            let slot = state.taps.slot(tap);
            let Some(TapSlot::Retiring(id)) = slot else {
                continue;
            };
            match ctx.remove_node(*id) {
                Ok(_) => {}
                Err(GraphError::Full) => continue,
                Err(error) => return Err(SessionError::Graph(error.to_string())),
            }
            ctx.update()
                .map_err(|error| SessionError::Graph(error.to_string()))?;
            *slot = None;
        }
        Ok(())
    }

    pub(crate) fn install_requested<T, S>(
        state: &mut SessionState<T, S>,
    ) -> Result<(), SessionError> {
        for tap in [Tap::Master, Tap::Output] {
            let Some(from) = source(state, tap) else {
                continue;
            };
            let slot = state.taps.slot(tap);
            if !matches!(slot, Some(TapSlot::Requested(_))) {
                continue;
            }
            let Some(TapSlot::Requested(outputs)) = slot.take() else {
                continue;
            };
            install(state, tap, from, outputs)?;
        }
        Ok(())
    }

    fn source<T, S>(state: &SessionState<T, S>, tap: Tap) -> Option<NodeID> {
        match tap {
            Tap::Master => state.session_limiter_node_id,
            Tap::Output => state.session_metronome_node_id,
        }
    }

    fn install<T, S>(
        state: &mut SessionState<T, S>,
        tap: Tap,
        from: NodeID,
        outputs: OutputGroup,
    ) -> Result<(), SessionError> {
        let fw_ctx = state.ctx.as_mut().ok_or(SessionError::NoContext)?;
        if fw_ctx.node_channel_config(from).is_none_or(|cfg| {
            from == fw_ctx.graph_out_node_id() || cfg.num_outputs.get() < STEREO_PORTS
        }) {
            return Err(SessionError::Graph(
                "connect session output->tap failed: source node lacks stereo outputs".into(),
            ));
        }
        let tap_id = add_graph_node(fw_ctx, TapNode::new(outputs))?;
        if let Err(err) = connect_stereo(fw_ctx, from, tap_id, "connect session output->tap") {
            TapNode::evict(fw_ctx, tap_id);
            if let Err(remove_err) = fw_ctx.remove_node(tap_id) {
                warn!(?remove_err, "failed to remove the unconnected tap node");
            }
            return Err(err);
        }
        if let Err(err) = fw_ctx.update() {
            warn!("graph update after tap install failed: {err:?}");
        }
        *state.taps.slot(tap) = Some(TapSlot::Installed(tap_id));
        debug!(?tap, ?tap_id, "[KITHARA-ROUTE] session tap installed");
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn retire_browser_transport(context: &mut SessionGraph) -> bool {
    let Some(store) = context.proc_store_mut() else {
        return false;
    };
    if let Some(transport) = store.try_get_mut::<TransportState>() {
        if let Err(error) = transport.retire_closing() {
            tracing::error!(%error, "stopped transport could not retire its scopes");
        }
    }
    if let std::collections::hash_map::Entry::Occupied(entry) =
        store.entry::<TransportState>().boxed_entry
    {
        drop(entry.remove());
    }
    true
}
