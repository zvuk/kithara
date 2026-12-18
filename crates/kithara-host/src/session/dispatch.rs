use std::num::NonZeroU32;

use kithara_command::{Answer, Post, Seq};
use kithara_config::ConfigOwner;
use kithara_play::{HostedDeck, PlayError, RouteChangeReason, StreamShape};
use kithara_test_utils::kithara;
use tracing::{debug, trace, warn};

use super::{
    context::GraphError,
    protocol::{HostMailbox, SessionError, SessionSampleRate, StartStreamFn, StreamStartError},
    state::{DeckNode, OutputPhase, PendingSelectionRollback, SessionState, SessionStream},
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

#[derive(Debug, thiserror::Error)]
enum RestartError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Stream(#[from] StreamStartError),
}

impl RestartError {
    const fn is_recoverable(&self) -> bool {
        match self {
            Self::Session(_) => true,
            Self::Stream(error) => error.is_recoverable(),
        }
    }
}

impl From<RestartError> for SessionError {
    fn from(error: RestartError) -> Self {
        match error {
            RestartError::Session(error) => error,
            RestartError::Stream(error) => Self::StreamStart(error.to_string()),
        }
    }
}

/// One pump of the session on its own interval: a deferred or dead stream
/// restarts, the graph updates, and the transport's commits and receipts
/// settle.
pub(crate) fn tick_session<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    if state.output_phase == OutputPhase::Starting {
        if let Err(err) = restart_stream_inner(state) {
            warn!(?err, "[KITHARA-ROUTE] deferred stream restart failed");
            if !err.is_recoverable() {
                handle_terminal_restart_failure(state, &err, err.to_string());
            }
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
    state.record_route_change(RouteChangeReason::OldDeviceUnavailable);
    state.pending_fallback = matches!(
        state.output_device.requested,
        crate::OutputDeviceSelection::Named(_)
    );
    state.output_device.unavailable();
    state.reserved_session_grid = None;
    state.output_phase = OutputPhase::Starting;
    state.publish_root();
    warn!("session stream stopped unexpectedly; restarting audio stream");
    trace!(
        sample_rate = state.settings.config().sample_rate().get(),
        "[KITHARA-ROUTE] firewheel context went inactive under a live stream"
    );
    invalidate_audio_route(state, "output device unavailable").map_err(|restart_err| {
        SessionError::RestartFailed {
            reason: "audio stream stopped".to_owned(),
            r#source: restart_err.to_string(),
        }
    })
}

fn selection_label(selection: &crate::OutputDeviceSelection) -> &str {
    match selection {
        crate::OutputDeviceSelection::Default => "System Default",
        crate::OutputDeviceSelection::Named(id) => id.as_ref(),
    }
}

pub(crate) fn select_output_device<T, S>(
    state: &mut SessionState<T, S>,
    selection: crate::OutputDeviceSelection,
) -> Result<(), SessionError> {
    if state.ctx.is_none() {
        state.output_device = crate::OutputDeviceSnapshot {
            requested: selection,
            ..Default::default()
        };
        state.pending_fallback = false;
        state.pending_selection_rollback = None;
        state.publish_root();
        return Ok(());
    }
    let rollback = state.pending_selection_rollback.take().or_else(|| {
        let had_working_route = state.output_device.active.is_some() || state.stream.is_some();
        had_working_route.then(|| PendingSelectionRollback {
            previous_device: state.output_device.clone(),
            previous_fallback: state.pending_fallback,
        })
    });
    state.pending_selection_rollback =
        rollback.filter(|entry| entry.previous_device.requested != selection);
    state.record_route_change(RouteChangeReason::Override);
    state.output_device = crate::OutputDeviceSnapshot {
        requested: selection.clone(),
        ..Default::default()
    };
    state.pending_fallback = false;
    state.publish_root();
    match reopen_output_inner(state) {
        Ok(()) => Ok(()),
        Err(error) if !error.is_recoverable() => {
            let rejection = format!(
                "Audio output {} could not be opened: {error}",
                selection_label(&selection)
            );
            handle_terminal_restart_failure(state, &error, rejection);
            Err(SessionError::RestartFailed {
                reason: "output selection".to_owned(),
                r#source: error.to_string(),
            })
        }
        Err(error) => {
            state.publish_root();
            Err(SessionError::RestartFailed {
                reason: "output selection".to_owned(),
                r#source: error.to_string(),
            })
        }
    }
}

fn handle_terminal_restart_failure<T, S>(
    state: &mut SessionState<T, S>,
    error: &RestartError,
    fallback_reason: String,
) {
    state.pending_route_change = None;
    if let Some(rollback) = state.pending_selection_rollback.take() {
        let rejection = format!(
            "Audio output {} could not be opened: {error}",
            selection_label(&state.output_device.requested)
        );
        state.output_device = crate::OutputDeviceSnapshot {
            requested: rollback.previous_device.requested,
            active: None,
            fell_back_to_default: rollback.previous_device.fell_back_to_default,
            reroute_reason: Some(rejection.clone()),
        };
        state.pending_fallback = rollback.previous_fallback;
        if let Err(restore_err) = reopen_output_inner(state)
            && !restore_err.is_recoverable()
        {
            state.output_phase = OutputPhase::Idle;
        }
        state.output_device.reroute_reason = Some(rejection);
        state.publish_root();
    } else {
        state.output_phase = OutputPhase::Idle;
        state.output_device.reroute_reason = Some(fallback_reason);
        state.publish_root();
    }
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
    if state.pending_route_change.is_none() {
        state.record_route_change(RouteChangeReason::Unknown);
    }
    reopen_output(state, reason)?;
    Ok(())
}

pub(crate) fn resume_suspended_output<T, S>(
    state: &mut SessionState<T, S>,
) -> Result<(), SessionError> {
    reopen_output(state, "idle output resumed")
}

fn reopen_output<T, S>(state: &mut SessionState<T, S>, reason: &str) -> Result<(), SessionError> {
    reopen_output_inner(state).map_err(|err| {
        if !err.is_recoverable() {
            handle_terminal_restart_failure(state, &err, err.to_string());
        }
        SessionError::RestartFailed {
            reason: reason.to_owned(),
            r#source: err.to_string(),
        }
    })
}

fn reopen_output_inner<T, S>(state: &mut SessionState<T, S>) -> Result<(), RestartError> {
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
    restart_stream_inner(state)
}

/// Restarts the output at the rate the settings ask for.
pub(super) fn restart_stream<T, S>(state: &mut SessionState<T, S>) -> Result<(), SessionError> {
    restart_stream_inner(state).map_err(SessionError::from)
}

fn restart_stream_inner<T, S>(state: &mut SessionState<T, S>) -> Result<(), RestartError> {
    if state.ctx.is_none() {
        return Err(SessionError::NoContext.into());
    }
    let sample_rate = state.settings.config().sample_rate().get();
    #[cfg(target_arch = "wasm32")]
    if finish_starting_output(state, sample_rate)? {
        return Ok(());
    }
    debug!(sample_rate, "[KITHARA-ROUTE] restarting firewheel stream");
    if transport::prepare_route_restart(state)? == RouteRestartStatus::Pending {
        state.output_phase = OutputPhase::Starting;
        state.publish_root();
        trace!("[KITHARA-ROUTE] waiting for the previous stream processor to stop");
        return Ok(());
    }
    restart_prepared_output(state, sample_rate)
}

/// Finishes a web output that is already starting at the requested rate.
///
/// Returns whether it handled the restart.
#[cfg(target_arch = "wasm32")]
fn finish_starting_output<T, S>(
    state: &mut SessionState<T, S>,
    sample_rate: u32,
) -> Result<bool, RestartError> {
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
            &mut state.deck_nodes,
            previous,
            &mut state.output_device,
        )?;
        state.stream = Some(stream);
        if !ctx
            .output_ready()
            .map_err(|error| SessionError::StreamStart(error.to_string()))?
        {
            state.output_phase = OutputPhase::Starting;
            return Ok(true);
        }
        ctx.acknowledge_output();
        if state.pending_fallback {
            state.output_device.commit_fallback();
            state.pending_fallback = false;
        }
        state.pending_selection_rollback = None;
        state.output_phase = OutputPhase::Running;
        state.sync_activated_fx();
        state.publish_route_change();
        state.publish_root();
        return Ok(true);
    }
    Ok(false)
}

/// Starts the output on the route whose previous stream has stopped.
fn restart_prepared_output<T, S>(
    state: &mut SessionState<T, S>,
    sample_rate: u32,
) -> Result<(), RestartError> {
    let was_fell_back = state.output_device.fell_back_to_default;
    if state.pending_fallback {
        state.output_device.fell_back_to_default = true;
    }
    let stream = {
        let fw_ctx = state.ctx.as_mut().ok_or(SessionError::NoContext)?;
        start_stream(
            &mut state.start_stream_fn,
            fw_ctx,
            sample_rate,
            &mut state.deck_nodes,
            None,
            &mut state.output_device,
        )
    };
    let stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
            if state.pending_fallback {
                state.output_device.unavailable();
                state.publish_root();
            }
            return Err(error.into());
        }
    };
    state.stream = Some(stream);
    #[cfg(target_arch = "wasm32")]
    let starting = state
        .ctx
        .as_ref()
        .is_some_and(SessionGraph::output_starting);
    #[cfg(not(target_arch = "wasm32"))]
    let starting = false;
    settle_restarted_fallback(state, starting, was_fell_back);
    publish_restarted_output(state, starting);
    trace_stream_info(state, "restart-stream");
    debug!(
        sample_rate,
        "[KITHARA-ROUTE] firewheel stream restart complete"
    );
    Ok(())
}

/// Commits or withdraws a pending fallback once the restarted route started.
fn settle_restarted_fallback<T, S>(
    state: &mut SessionState<T, S>,
    starting: bool,
    was_fell_back: bool,
) {
    if starting {
        if state.pending_fallback {
            state.output_device.fell_back_to_default = was_fell_back;
        }
    } else if state.pending_fallback {
        state.output_device.commit_fallback();
        state.pending_fallback = false;
    } else if !was_fell_back
        && state.output_device.fell_back_to_default
        && let Some(change) = &mut state.pending_route_change
    {
        change.reason = RouteChangeReason::OldDeviceUnavailable;
    }
}

/// Publishes the restarted route only after its output has become ready.
fn publish_restarted_output<T, S>(state: &mut SessionState<T, S>, starting: bool) {
    if !starting {
        state.reserved_session_grid = None;
        state.pending_selection_rollback = None;
    }
    state.output_phase = if starting {
        OutputPhase::Starting
    } else {
        OutputPhase::Running
    };
    state.sync_activated_fx();
    if !starting {
        state.publish_route_change();
    }
    state.publish_root();
}

/// Starts the output on the graph with the requested sample rate.
#[kithara::probe(sample_rate = sample_rate)]
pub(super) fn start_stream<T>(
    start: &mut StartStreamFn<T>,
    ctx: &mut SessionGraph,
    sample_rate: u32,
    decks: &mut [DeckNode],
    previous: Option<SessionStream<T>>,
    output_device: &mut crate::OutputDeviceSnapshot,
) -> Result<SessionStream<T>, StreamStartError> {
    start(ctx, sample_rate, decks, previous, output_device)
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
