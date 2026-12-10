use std::num::NonZeroU32;

use kithara_command::{Answer, Post, Seq};
use kithara_config::ConfigOwner;
use kithara_play::{
    HostedDeck, PlayError, RouteChangeReason, RouteDescription, SessionEvent, StreamShape,
};
use kithara_test_utils::kithara;
use tracing::{debug, trace, warn};

use super::{
    context::GraphError,
    protocol::{HostMailbox, SessionError, SessionSampleRate, StartStreamFn},
    state::{DeckNode, OutputPhase, SessionState, SessionStream},
    transport::{self, RouteRestartStatus},
};
use crate::{DeckId, HostOwner, HostSettled, session::context::SessionGraph};

pub(crate) fn run_host_cmd<S, O: HostOwner<S>>(
    owner: &mut O,
    command: O::Command,
) -> Result<Option<Seq>, PlayError> {
    owner.apply(command)
}

/// Only membership release waits for an executor receipt.
#[derive(Default)]
pub(crate) struct OwnerPosts {
    closing: Vec<(DeckId, Answer<PlayError>)>,
}

impl OwnerPosts {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn drain<S, O: HostOwner<S>>(
        &mut self,
        owner: &mut O,
        mailbox: &mut HostMailbox<O::Command>,
    ) {
        if mailbox.is_empty() {
            return;
        }
        let std::task::Poll::Ready(preparation) = owner.poll_output() else {
            return;
        };
        for Post { command, answer } in Self::take_posts(mailbox) {
            let releasing = O::release_id(&command);
            let outcome = match &preparation {
                Ok(()) => run_host_cmd(owner, command),
                Err(error) => Err(error.clone()),
            };
            match outcome {
                Ok(_) if releasing.is_some() => {
                    if let Some(id) = releasing {
                        self.closing.push((id, answer));
                    }
                }
                outcome => answer.answer(outcome.map(|_| ())),
            }
        }
    }

    pub(crate) fn pass<S, O: HostOwner<S>>(&mut self, owner: &mut O, tick: bool) {
        if tick && owner.clock().is_some() {
            owner.each_deck(&mut |_, deck, out, pass| deck.tick(pass, out));
        }
        let settled = owner.pass();
        self.settle(settled);
    }

    fn settle(&mut self, settled: Vec<HostSettled>) {
        for settled in settled {
            match settled {
                HostSettled::Closed { deck } => {
                    let mut index = 0;
                    while index < self.closing.len() {
                        if self.closing[index].0 == deck {
                            let (_, answer) = self.closing.remove(index);
                            answer.answer(Ok(()));
                        } else {
                            index += 1;
                        }
                    }
                }
                HostSettled::Batch {
                    seq,
                    outcome: Err(rejection),
                } => {
                    warn!(?seq, ?rejection, "deck batch was not applied");
                }
                HostSettled::Settings { .. } | HostSettled::Batch { .. } => {}
            }
        }
    }

    fn take_posts<C>(mailbox: &mut HostMailbox<C>) -> Vec<Post<C, PlayError>> {
        mailbox.drain().collect()
    }
}

fn measured_stream_shape<T, S>(state: &SessionState<T, S>) -> Option<StreamShape> {
    if state.output_phase == OutputPhase::Starting {
        return None;
    }
    state
        .ctx
        .as_ref()
        .and_then(|ctx| ctx.stream_info())
        .map(|info| StreamShape::new(info.max_block_frames, info.sample_rate))
}

pub(super) fn sample_rate<T, S>(state: &SessionState<T, S>) -> SessionSampleRate {
    let measured = measured_stream_shape(state).map(|shape| shape.sample_rate.get());
    SessionSampleRate::new(measured, state.settings.config().sample_rate().get())
}

pub(super) fn stream_shape<T, S>(state: &SessionState<T, S>) -> Option<StreamShape> {
    measured_stream_shape(state).or_else(|| {
        Some(StreamShape::new(
            state.requested_max_block_frames?,
            state.settings.config().sample_rate(),
        ))
    })
}

/// One pump of the session on its own interval: a deferred or dead stream
/// restarts, the graph updates, and the transport's commits and receipts
/// settle.
pub(crate) fn tick_session<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    if state.output_phase == OutputPhase::Starting {
        if let Err(err) = restart_stream(state) {
            warn!(?err, "[KITHARA-ROUTE] deferred stream restart failed");
            return Err(SessionError::RestartFailed {
                reason: "deferred stream restart".into(),
                r#source: err.to_string(),
            });
        }
        if state.output_phase == OutputPhase::Starting {
            return Ok(());
        }
    }

    let update = state.ctx.as_mut().map(SessionGraph::update);
    if let Some(Err(err)) = update {
        return Err(update_failed(&err));
    }
    super::graph::flush_retired(state)?;
    if stream_died(state) {
        return restart_dead_stream(state);
    }
    transport::observe_commits(state);
    Ok(())
}

fn update_failed(err: &GraphError) -> SessionError {
    warn!(?err, "[KITHARA-ROUTE] firewheel update failed");
    SessionError::Graph(format!("{err:?}"))
}

/// Only an output the owner expects to be running can be lost.
/// A planned pending restart is handled before this observation.
pub(super) fn stream_died<T, S>(state: &SessionState<T, S>) -> bool {
    state.reserved_session_grid.is_none_or(|reserved| {
        state
            .transport_observation
            .as_ref()
            .is_some_and(|observation| {
                let observed = observation.output_buffer().session_grid();
                observed == reserved || observed.epoch() > reserved.epoch()
            })
    }) && state.output_phase == OutputPhase::Running
        && state.ctx.as_ref().is_some_and(|ctx| !ctx.is_active())
}

fn restart_dead_stream<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    state.reserved_session_grid = None;
    state.output_phase = OutputPhase::Starting;
    state.publish_root();
    warn!("session stream stopped unexpectedly; restarting audio stream");
    trace!(
        sample_rate = state.settings.config().sample_rate().get(),
        "[KITHARA-ROUTE] firewheel context went inactive under a live stream"
    );
    restart_stream(state).map_err(|restart_err| SessionError::RestartFailed {
        reason: "audio stream stopped".to_owned(),
        r#source: restart_err.to_string(),
    })
}

pub(crate) fn invalidate_audio_route<T, S>(
    state: &mut SessionState<T, S>,
    reason: &str,
) -> Result<(), SessionError> {
    debug!(
        reason,
        ctx_ready = state.ctx.is_some(),
        output_phase = ?state.output_phase,
        "[KITHARA-ROUTE] audio route invalidated"
    );
    if state.ctx.is_none() {
        return Ok(());
    }
    reopen_output(state, reason)?;
    for deck in &state.deck_nodes {
        if let Some(bus) = &deck.bus {
            bus.publish(SessionEvent::RouteChanged {
                reason: RouteChangeReason::Unknown,
                previous_route: RouteDescription::default(),
            });
        }
    }
    Ok(())
}

pub(crate) fn resume_suspended_output<T, S>(
    state: &mut SessionState<T, S>,
) -> Result<(), SessionError> {
    reopen_output(state, "idle output resumed")
}

fn reopen_output<T, S>(state: &mut SessionState<T, S>, reason: &str) -> Result<(), SessionError> {
    state.output_phase = OutputPhase::Starting;
    #[cfg(target_arch = "wasm32")]
    if state
        .ctx
        .as_ref()
        .is_some_and(|ctx| ctx.output_starting() && ctx.output_ready().is_err())
    {
        state.stream = None;
        if let Some(ctx) = &mut state.ctx {
            ctx.acknowledge_output();
        }
    }
    restart_stream(state).map_err(|err| SessionError::RestartFailed {
        reason: reason.to_owned(),
        r#source: err.to_string(),
    })?;
    Ok(())
}

/// Restarts the output at the rate the settings ask for.
pub(super) fn restart_stream<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    if state.ctx.is_none() {
        return Err(SessionError::NoContext);
    }
    let sample_rate = state.settings.config().sample_rate().get();
    #[cfg(target_arch = "wasm32")]
    if let Some(ctx) = &mut state.ctx
        && ctx.output_starting()
        && ctx.requested_output_rate() == Some(sample_rate)
    {
        ctx.output_ready()
            .map_err(|error| SessionError::StreamStart(error.to_string()))?;
        let previous = state.stream.take();
        let stream = start_stream(
            &mut state.start_stream_fn,
            ctx,
            sample_rate,
            state.output.max_sample_rate(),
            &mut state.deck_nodes,
            previous,
        )?;
        state.stream = Some(stream);
        if !ctx
            .output_ready()
            .map_err(|error| SessionError::StreamStart(error.to_string()))?
        {
            state.output_phase = OutputPhase::Starting;
            return Ok(());
        }
        ctx.acknowledge_output();
        state.output_phase = OutputPhase::Running;
        state.publish_root();
        return Ok(());
    }
    debug!(sample_rate, "[KITHARA-ROUTE] restarting firewheel stream");
    if transport::prepare_route_restart(state)? == RouteRestartStatus::Pending {
        state.output_phase = OutputPhase::Starting;
        state.publish_root();
        trace!("[KITHARA-ROUTE] waiting for the previous stream processor to stop");
        return Ok(());
    }
    let fw_ctx = state.ctx.as_mut().ok_or(SessionError::NoContext)?;
    let stream = start_stream(
        &mut state.start_stream_fn,
        fw_ctx,
        sample_rate,
        state.output.max_sample_rate(),
        &mut state.deck_nodes,
        None,
    )?;
    state.stream = Some(stream);
    #[cfg(target_arch = "wasm32")]
    let starting = fw_ctx.output_starting();
    #[cfg(not(target_arch = "wasm32"))]
    let starting = false;
    if !starting {
        state.reserved_session_grid = None;
    }
    state.output_phase = if starting {
        OutputPhase::Starting
    } else {
        OutputPhase::Running
    };
    state.publish_root();
    trace_stream_info(state, "restart-stream");
    debug!(
        sample_rate,
        "[KITHARA-ROUTE] firewheel stream restart complete"
    );
    Ok(())
}

/// Starts the output on `ctx` at `sample_rate` and refuses a stream the device
/// runs faster than `max_sample_rate`, the rate the output chain holds its
/// lookahead storage for.
#[kithara::probe(sample_rate = sample_rate)]
pub(super) fn start_stream<T>(
    start: &mut StartStreamFn<T>,
    ctx: &mut SessionGraph,
    sample_rate: u32,
    max_sample_rate: NonZeroU32,
    decks: &mut [DeckNode],
    previous: Option<SessionStream<T>>,
) -> Result<SessionStream<T>, SessionError> {
    let stream = start(ctx, sample_rate, decks, previous).map_err(SessionError::StreamStart)?;
    if let Some(shape) = ctx.negotiated_shape()
        && shape.sample_rate > max_sample_rate
    {
        return Err(SessionError::StreamStart(format!(
            "the output runs at {} Hz, above the {} Hz a session serves",
            shape.sample_rate, max_sample_rate
        )));
    }
    Ok(stream)
}

pub(super) fn trace_stream_info<T, S>(state: &SessionState<T, S>, context: &'static str) {
    if let Some(info) = state.ctx.as_ref().and_then(|ctx| ctx.stream_info()) {
        trace!(
            context,
            sample_rate = info.sample_rate.get(),
            prev_sample_rate = info.prev_sample_rate.get(),
            max_block_frames = info.max_block_frames.get(),
            out_channels = info.num_stream_out_channels,
            output_phase = ?state.output_phase,
            "[KITHARA-ROUTE] session stream-info"
        );
    } else {
        trace!(
            context,
            sample_rate = state.settings.config().sample_rate().get(),
            requested_max_block_frames = state.requested_max_block_frames.map(NonZeroU32::get),
            output_phase = ?state.output_phase,
            "[KITHARA-ROUTE] session stream-info unavailable"
        );
    }
}
