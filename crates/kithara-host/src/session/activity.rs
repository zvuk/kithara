use kithara_config::ConfigOwner;
use kithara_signal::{SessionEpoch, SessionFrame};

use super::{
    dispatch::{invalidate_audio_route, resume_suspended_output},
    graph::idle,
    state::{OutputPhase, SessionState, SessionStream},
};

mod consts {
    pub(super) const IDLE_QUIESCENT_BLOCKS: u8 = 2;
}

/// Returns whether the backend stopped its hardware output for idle suspension.
pub(crate) trait StreamControl {
    /// Consumes a route-change notification on the session owner: a lost device
    /// displaces a pinned selection, a configuration change only reopens the route.
    fn take_route_change(&mut self) -> Option<kithara_play::RouteChangeReason> {
        None
    }

    fn suspend(&mut self) -> Result<bool, String> {
        Ok(false)
    }
}

impl<T: StreamControl> StreamControl for Box<T> {
    fn take_route_change(&mut self) -> Option<kithara_play::RouteChangeReason> {
        (**self).take_route_change()
    }

    fn suspend(&mut self) -> Result<bool, String> {
        (**self).suspend()
    }
}

#[derive(Default)]
pub(crate) struct StreamActivity {
    pub(crate) continuous: bool,
    pending_work: bool,
    quiescent_blocks: u8,
    last_completed: Option<(SessionEpoch, SessionFrame)>,
}

impl StreamActivity {
    pub(crate) fn mark_pending(&mut self) {
        self.pending_work = true;
        self.quiescent_blocks = 0;
    }

    fn update(
        &mut self,
        busy: bool,
        observed: Option<(SessionEpoch, OutputActivity)>,
        suspended: bool,
    ) -> Option<bool> {
        let busy = busy || self.pending_work;
        self.pending_work = false;
        let fresh = observed.filter(|(epoch, activity)| {
            let next = (*epoch, activity.completed_frame());
            if self.last_completed.is_some_and(|last| last >= next) {
                return false;
            }
            if self.last_completed.is_none_or(|(last, _)| last != *epoch) {
                self.quiescent_blocks = 0;
            }
            self.last_completed = Some(next);
            true
        });
        let desired = if busy {
            self.quiescent_blocks = 0;
            false
        } else if suspended {
            true
        } else if let Some((_, activity)) = fresh {
            if activity.quiescent() {
                self.quiescent_blocks = self.quiescent_blocks.saturating_add(1);
            } else {
                self.quiescent_blocks = 0;
            }
            self.quiescent_blocks >= consts::IDLE_QUIESCENT_BLOCKS
        } else {
            false
        };
        (desired != suspended).then_some(desired)
    }
}

/// Suspends or resumes output as session work demands. A running session
/// with shared sends and no `held` deck idles only after output falls
/// quiet, so sends ring out first.
pub(crate) fn sync_stream_activity<T: StreamControl, S>(
    state: &mut SessionState<T, S>,
    deck_demand: bool,
    held: bool,
) -> Result<(), super::SessionError> {
    if let Some(SessionStream::Realtime { _backend: backend }) = &mut state.stream
        && let Some(reason) = backend.take_route_change()
    {
        state.record_route_change(reason);
        if reason == kithara_play::RouteChangeReason::OldDeviceUnavailable {
            state.pending_fallback = matches!(
                state.output_device.requested,
                crate::OutputDeviceSelection::Named(_)
            );
            state.output_device.unavailable();
        }
        return invalidate_audio_route(state, "output route changed");
    }
    if !matches!(
        state.output_phase,
        OutputPhase::Running | OutputPhase::Suspended
    ) {
        return Ok(());
    }
    #[cfg(feature = "offline")]
    if matches!(state.stream, Some(SessionStream::Offline(_))) {
        return Ok(());
    }
    if !held
        && !state.session_send_node_ids.is_empty()
        && state.output_phase == OutputPhase::Running
    {
        let observed = observed_activity(state);
        if state
            .stream_activity
            .update(deck_demand || state.cycles.demand() > 0, observed, false)
            == Some(true)
        {
            idle(state)?;
        }
        return Ok(());
    }
    let busy = deck_demand || output_required(state);
    let observed = observed_activity(state);
    let Some(suspended) =
        state
            .stream_activity
            .update(busy, observed, state.output_phase == OutputPhase::Suspended)
    else {
        return Ok(());
    };
    if !suspended {
        return resume_suspended_output(state);
    }
    suspend_output(state)
}

fn suspend_output<T: StreamControl, S>(
    state: &mut SessionState<T, S>,
) -> Result<(), super::SessionError> {
    if let Some(SessionStream::Realtime { _backend: backend }) = &mut state.stream {
        match backend.suspend() {
            Ok(true) => {
                idle(state)?;
                state.output_phase = OutputPhase::Suspended;
                state.publish_root();
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "native stream suspension failed; invalidating route");
                invalidate_audio_route(state, &error)?;
            }
        }
    }
    Ok(())
}

/// The output activity the transport last published, on its session epoch.
fn observed_activity<T, S>(
    state: &mut SessionState<T, S>,
) -> Option<(SessionEpoch, OutputActivity)> {
    state
        .transport_observation
        .as_mut()
        .and_then(|observation| {
            let observation = observation.read();
            Some((observation.session_grid().epoch(), observation.activity()?))
        })
}

fn output_required<T, S>(state: &mut SessionState<T, S>) -> bool {
    state.retains_output
        || state.stream_activity.continuous
        || state.cycles.demand() > 0
        || state.deck_nodes.len() > 1
        || state.session_output_node_id.is_none()
        || (state.output_phase != OutputPhase::Suspended && state.reserved_session_grid.is_some())
        || !state.retired_decks.is_empty()
        || state.taps.has_any()
        || state.settings.config().metronome().enabled()
        || state.ctx.as_mut().is_some_and(|ctx| !ctx.quiescent())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, vis = "pub(crate)")]
pub(crate) struct OutputActivity {
    #[field(get, copy)]
    completed_frame: SessionFrame,
    #[field(get, copy)]
    quiescent: bool,
}

impl OutputActivity {
    pub(crate) const fn new(completed_frame: SessionFrame, quiescent: bool) -> Self {
        Self {
            completed_frame,
            quiescent,
        }
    }
}

#[cfg(test)]
#[path = "tests/idle_output.rs"]
mod tests;

#[cfg(all(
    test,
    feature = "offline",
    feature = "mock",
    not(target_arch = "wasm32")
))]
#[path = "tests/idle_wake.rs"]
mod wake_tests;
