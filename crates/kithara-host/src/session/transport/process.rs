use std::{num::NonZeroU32, ops::Range};

use firewheel::node::{ProcInfo, ProcStore};
use kithara_command::{Due, LevelInbox, Protocol, ScopeId, ScopedInbox};
use kithara_config::LiveConfig;
use kithara_render::{
    bridge::{DeckProtocol, DeckRefusal, SessionInbox},
    rt::{FxSlotStore, put_fx_slots, take_fx_slots},
};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};
use ringbuf::{
    HeapCons,
    traits::{Consumer, Producer},
};
use triple_buffer::Input;

#[cfg(feature = "offline")]
use super::OfflineInbox;
use super::{
    commit::{SessionGridGeneration, TransportObservation, TransportProcessError},
    inbox::InboxExchange,
};
use crate::{
    api::{SessionTransportSnapshot, Tempo, TransportRevision},
    rt::{AppliedSpans, Span, put_applied_spans, take_applied_spans},
    session::{
        activity::OutputActivity,
        queue::{HostPart, HostProtocol},
    },
    settings::{HostSettings, HostSettingsChange},
};

#[derive(Debug)]
pub(super) struct TransportFrame {
    pub(super) transport_revision: TransportRevision,
    pub(super) session_epoch: SessionEpoch,
}

/// The transport's half of the Host queue. Holds applied settings and the
/// beat anchor on the render clock, split at the frames where changes
/// applied. Also holds the inbox that the session owner sends changes
/// through.
pub(crate) struct TransportState {
    abandoned: Option<HeapCons<ScopeId>>,
    inbox: Option<ScopedInbox<HostProtocol, DeckProtocol>>,
    inbox_exchange: Option<InboxExchange>,
    boundary: Option<SessionFrame>,
    reanchor_beat: Option<SessionBeat>,
    revision: TransportRevision,
    snapshot: Option<SessionTransportSnapshot>,
    session_grid: SessionGridGeneration,
    activity: Option<OutputActivity>,
}

/// What one due batch leaves behind once every command of it applied.
#[derive(Clone, Copy)]
struct Staged {
    settings: HostSettings,
    anchor: Option<SessionAnchor>,
    retargeted: bool,
}

#[derive(Debug)]
pub(crate) struct TransportObservationInput(Input<TransportObservation>);

impl TransportObservationInput {
    pub(crate) const fn new(input: Input<TransportObservation>) -> Self {
        Self(input)
    }

    delegate::delegate! {
        to self.0 {
            fn write(&mut self, observation: TransportObservation);
        }
    }
}

pub(super) fn process_transport(
    info: &ProcInfo,
    store: &mut ProcStore,
) -> Result<TransportFrame, TransportProcessError> {
    let mut fx = take_fx_slots(store);
    let mut spans = take_applied_spans(store);
    let result = match (store.try_get_mut::<TransportState>(), spans.as_mut()) {
        (Some(transport), Some(spans)) => transport.process(info, spans, fx.as_mut()),
        _ => Err(TransportProcessError::MissingState),
    };
    put_applied_spans(store, spans);
    if let Some(fx) = fx {
        put_fx_slots(store, fx);
    }
    publish_observation(store)?;
    result
}

pub(crate) fn restart_transport(store: &mut ProcStore) -> Result<(), TransportProcessError> {
    let mut spans = take_applied_spans(store);
    let result = match (store.try_get_mut::<TransportState>(), spans.as_mut()) {
        (Some(transport), Some(spans)) => transport.restart(spans),
        _ => Err(TransportProcessError::MissingState),
    };
    put_applied_spans(store, spans);
    publish_observation(store)?;
    result
}

pub(crate) fn converge_transport_restart(
    store: &mut ProcStore,
    settings: HostSettings,
    target: SessionGridGeneration,
) -> Result<SessionGridGeneration, TransportProcessError> {
    let mut spans = take_applied_spans(store);
    let result = match (store.try_get_mut::<TransportState>(), spans.as_mut()) {
        (Some(transport), Some(spans)) => transport.converge_restart(spans, settings, target),
        _ => Err(TransportProcessError::MissingState),
    };
    put_applied_spans(store, spans);
    publish_observation(store)?;
    result
}

fn publish_observation(store: &mut ProcStore) -> Result<(), TransportProcessError> {
    let observation = {
        let state = store
            .try_get::<TransportState>()
            .ok_or(TransportProcessError::MissingState)?;
        let mut observation = TransportObservation::new(state.snapshot, state.session_grid);
        observation.activity = state.activity;
        observation
    };
    store
        .try_get_mut::<TransportObservationInput>()
        .ok_or(TransportProcessError::MissingObservation)?
        .write(observation);
    Ok(())
}

impl TransportState {
    /// A transport whose inbox holds up to `capacity` batches in flight.
    pub(crate) fn new(
        inbox: ScopedInbox<HostProtocol, DeckProtocol>,
        session_grid: SessionGridGeneration,
    ) -> Self {
        Self {
            abandoned: None,
            inbox: Some(inbox),
            inbox_exchange: None,
            session_grid,
            boundary: None,
            reanchor_beat: None,
            revision: TransportRevision::first(),
            snapshot: None,
            activity: None,
        }
    }

    fn acquire_inbox(&mut self) -> Result<(), TransportProcessError> {
        if self.inbox.is_none()
            && let Some(exchange) = &mut self.inbox_exchange
            && let Some((inbox, frames)) = exchange.from_owner.try_pop()
        {
            self.inbox = Some(inbox);
            exchange.remaining_frames = frames;
        }
        self.inbox
            .as_ref()
            .map(|_| ())
            .ok_or(TransportProcessError::MissingState)
    }

    /// Puts the beat anchor on the first block of a stream: session beat 0 on
    /// a fresh transport, the beat a restart stopped on otherwise.
    fn anchor_block(
        &mut self,
        info: &ProcInfo,
        spans: &mut AppliedSpans,
    ) -> Result<(), TransportProcessError> {
        if spans.current.anchor.is_some() {
            return Ok(());
        }
        let beat = match self.reanchor_beat {
            Some(beat) => beat,
            None => SessionBeat::new(0.0).map_err(|_| TransportProcessError::InvalidBeatRange)?,
        };
        let anchor = Self::build_anchor(
            SessionFrame::new(info.clock_samples.0),
            beat,
            spans.current.settings.tempo(),
            info.sample_rate,
        )?;
        let revision = self.session_grid.next_revision()?;
        spans.current.anchor = Some(anchor);
        self.reanchor_beat = None;
        self.boundary = None;
        self.session_grid.commit_revision(revision);
        Ok(())
    }

    /// Applies batches due inside the block in time order from each batch's
    /// frame on. A batch is atomic: commands stage on copies, and a span
    /// opens only if every command staged. Only a batch that re-anchors
    /// beats takes a new transport revision. A non-contiguous block refuses
    /// due tempo changes with `continuity`'s error because no beat anchor
    /// is known. Metronome and ducking changes apply in any block.
    fn apply_due(
        &mut self,
        info: &ProcInfo,
        spans: &mut AppliedSpans,
        continuity: Result<(), TransportProcessError>,
        mut fx: Option<&mut FxSlotStore>,
    ) -> Result<(), TransportProcessError> {
        let Self {
            inbox,
            revision,
            session_grid,
            ..
        } = self;
        let AppliedSpans { closed, current } = spans;
        let mut root = inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?
            .root();
        let start = SessionFrame::new(info.clock_samples.0);
        while let Some(due) = root.next_due(start, info.frames) {
            let valid = due
                .commands()
                .iter()
                .try_for_each(|command| command.validate_epoch(session_grid.epoch()));
            let staged = valid
                .and_then(|()| Self::stage(&due, current.settings, current.anchor, continuity))
                .and_then(|staged| {
                    if !staged.retargeted {
                        return Ok((staged, *revision, None));
                    }
                    let next = revision
                        .checked_next()
                        .ok_or(TransportProcessError::RevisionExhausted)?;
                    Ok((staged, next, Some(session_grid.next_revision()?)))
                });
            match staged {
                Ok((staged, next, grid)) => {
                    commit_due(&due, &staged, (closed, current), fx.as_deref_mut());
                    *revision = next;
                    if let Some(grid) = grid {
                        session_grid.commit_revision(grid);
                    }
                    due.apply(next);
                }
                Err(error) => due.refuse(error),
            }
        }
        Ok(())
    }

    /// The block's frame range and the session beats it covers.
    fn block_span(
        anchor: SessionAnchor,
        info: &ProcInfo,
    ) -> Result<(Range<SessionFrame>, Range<SessionBeat>), TransportProcessError> {
        let frames =
            i64::try_from(info.frames).map_err(|_| TransportProcessError::InvalidBeatRange)?;
        let start = SessionFrame::new(info.clock_samples.0);
        let end = SessionFrame::new(
            info.clock_samples
                .0
                .checked_add(frames)
                .ok_or(TransportProcessError::InvalidBeatRange)?,
        );
        let at = |frame| {
            anchor
                .beat_at(frame)
                .map_err(|_| TransportProcessError::InvalidBeatRange)
        };
        Ok((start..end, at(start)?..at(end)?))
    }

    fn build_anchor(
        frame: SessionFrame,
        beat: SessionBeat,
        tempo: Tempo,
        sample_rate: NonZeroU32,
    ) -> Result<SessionAnchor, TransportProcessError> {
        let anchor = SessionAnchor::new(frame, beat, tempo.beats_per_second(), sample_rate)
            .map_err(|_| TransportProcessError::InvalidBeatRange)?;
        if anchor
            .frame_at(beat)
            .map_err(|_| TransportProcessError::InvalidBeatRange)?
            != frame
        {
            return Err(TransportProcessError::InvalidBeatRange);
        }
        Ok(anchor)
    }

    pub(super) fn with_abandoned(mut self, abandoned: HeapCons<ScopeId>) -> Self {
        self.abandoned = Some(abandoned);
        self
    }

    fn retire_abandoned(&mut self) {
        let (Some(inbox), Some(abandoned)) = (&mut self.inbox, &mut self.abandoned) else {
            return;
        };
        while let Some(id) = abandoned.try_pop() {
            inbox.drain();
            if let Some(scope) = inbox.scope(id)
                && scope.is_closing()
            {
                scope.retire();
            }
        }
    }

    /// Moves the session grid to the restart `target` with the owner's settled settings.
    fn converge_restart(
        &mut self,
        spans: &mut AppliedSpans,
        settings: HostSettings,
        target: SessionGridGeneration,
    ) -> Result<SessionGridGeneration, TransportProcessError> {
        let target_stamp = target.stamp()?;
        let current_stamp = self.session_grid.stamp()?;
        if current_stamp.grid_id() != target_stamp.grid_id() {
            return Err(TransportProcessError::SessionGridGenerationMismatch);
        }
        spans.current.settings = settings;
        if self.session_grid.epoch() < target.epoch() {
            let mut successor = self.session_grid;
            successor.advance_restart()?;
            if successor.epoch() != target.epoch() {
                return Err(TransportProcessError::SessionGridGenerationMismatch);
            }
            self.restart(spans)?;
        } else if self.session_grid.epoch() > target.epoch() {
            return Err(TransportProcessError::SessionGridGenerationMismatch);
        } else {
            self.refuse_ended_axis()?;
        }
        let actual_stamp = self.session_grid.stamp()?;
        if self.session_grid.epoch() == target.epoch()
            && actual_stamp.revision() >= target_stamp.revision()
        {
            Ok(self.session_grid)
        } else {
            Err(TransportProcessError::SessionGridGenerationMismatch)
        }
    }

    fn inbox_quiescent(&mut self, start: SessionFrame) -> bool {
        let Some(inbox) = &mut self.inbox else {
            return false;
        };
        let mut quiet = level_quiescent(&inbox.root(), start);
        inbox.visit_scopes(|level| quiet &= level_quiescent(&level, start));
        quiet
    }

    #[cfg(feature = "offline")]
    pub(crate) fn park_offline_inbox(&mut self) -> Result<OfflineInbox, TransportProcessError> {
        self.acquire_inbox()?;
        let inbox = self
            .inbox
            .take()
            .ok_or(TransportProcessError::MissingState)?;
        let (owner, exchange) = OfflineInbox::new(inbox);
        self.inbox_exchange = Some(exchange);
        Ok(owner)
    }

    fn process(
        &mut self,
        info: &ProcInfo,
        spans: &mut AppliedSpans,
        mut fx: Option<&mut FxSlotStore>,
    ) -> Result<TransportFrame, TransportProcessError> {
        self.acquire_inbox()?;
        self.inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?
            .drain();
        self.retire_abandoned();
        if let Some(fx) = fx.as_deref_mut() {
            fx.begin_block();
        }
        spans.begin_block();
        let anchor = self.anchor_block(info, spans);
        let continuity = anchor.and_then(|_| self.validate_frame(info, spans));
        super::inbox::prepare_root(
            self.inbox.as_mut(),
            SessionFrame::new(info.clock_samples.0),
            self.session_grid.epoch(),
            continuity,
        );
        self.apply_due(info, spans, continuity, fx)?;
        continuity?;
        let anchor = spans
            .current
            .anchor
            .ok_or(TransportProcessError::InvalidBeatRange)?;
        let (frames, beats) = Self::block_span(anchor, info)?;
        self.boundary = Some(frames.end);
        self.snapshot = Some(SessionTransportSnapshot::new(
            beats.end,
            spans.current.settings.tempo(),
            self.revision,
            anchor,
            self.session_grid.stamp()?,
            self.session_grid.epoch(),
        ));
        Ok(TransportFrame {
            session_epoch: self.session_grid.epoch(),
            transport_revision: self.revision,
        })
    }

    pub(super) fn record_output_activity(&mut self, info: &ProcInfo, output_silent: bool) {
        let Ok(frames) = i64::try_from(info.frames) else {
            return;
        };
        if frames <= 0 {
            return;
        }
        let completed_frame = SessionFrame::new(info.clock_samples.0.saturating_add(frames));
        self.activity = Some(OutputActivity::new(
            completed_frame,
            output_silent && self.inbox_quiescent(completed_frame),
        ));
    }

    /// Refuses every change waiting for a frame on the axis that ended, and
    /// keeps the ones for the next block.
    fn refuse_ended_axis(&mut self) -> Result<(), TransportProcessError> {
        self.acquire_inbox()?;
        self.inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?
            .refuse_timed(
                TransportProcessError::SessionAxisRestarted,
                DeckRefusal::AxisRestarted,
            );
        Ok(())
    }

    /// Ends the stream's frame axis. Refuses every change waiting for a
    /// frame on it and keeps changes for the next block. Leaves the stop
    /// beat for the next stream to anchor.
    fn restart(&mut self, spans: &mut AppliedSpans) -> Result<(), TransportProcessError> {
        self.refuse_ended_axis()?;
        if let Some(snapshot) = self.snapshot.take() {
            self.reanchor_beat = Some(snapshot.position());
        }
        let generation = self.session_grid.advance_restart();
        if generation.is_err() {
            self.reanchor_beat = None;
        }
        spans.current.anchor = None;
        self.boundary = None;
        self.activity = None;
        generation
    }

    pub(crate) fn retire_closing(&mut self) -> Result<(), TransportProcessError> {
        self.acquire_inbox()?;
        self.retire_abandoned();
        self.inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?
            .retire_closing();
        Ok(())
    }

    pub(crate) fn return_inbox(&mut self, frames: usize) -> Result<(), TransportProcessError> {
        let Some(exchange) = &mut self.inbox_exchange else {
            return Ok(());
        };
        exchange.remaining_frames = exchange
            .remaining_frames
            .checked_sub(frames)
            .ok_or(TransportProcessError::MissingState)?;
        if exchange.remaining_frames != 0 {
            return Ok(());
        }
        let inbox = self
            .inbox
            .take()
            .ok_or(TransportProcessError::MissingState)?;
        if let Err(inbox) = exchange.to_owner.try_push(inbox) {
            self.inbox = Some(inbox);
            return Err(TransportProcessError::MissingState);
        }
        Ok(())
    }

    fn stage(
        due: &Due<'_, HostProtocol>,
        settings: HostSettings,
        anchor: Option<SessionAnchor>,
        continuity: Result<(), TransportProcessError>,
    ) -> Result<Staged, TransportProcessError> {
        let mut staged = Staged {
            settings,
            anchor,
            retargeted: false,
        };
        for command in due.commands() {
            let Some(change) = command.settings_change() else {
                continue;
            };
            match change {
                HostSettingsChange::Tempo(tempo) => {
                    continuity?;
                    if tempo.beats_per_second() == staged.settings.tempo().beats_per_second() {
                        continue;
                    }
                    staged.settings.apply_change(change);
                    staged.anchor = Some(
                        staged
                            .anchor
                            .ok_or(TransportProcessError::InvalidBeatRange)?
                            .retarget_tempo(due.at(), tempo.beats_per_second())
                            .map_err(|_| TransportProcessError::InvalidBeatRange)?,
                    );
                    staged.retargeted = true;
                }
                HostSettingsChange::SampleRate(_)
                | HostSettingsChange::Metronome(_)
                | HostSettingsChange::Ducking(_)
                | HostSettingsChange::LimiterCeiling(_)
                | HostSettingsChange::LimiterEnabled(_) => {
                    staged.settings.apply_change(change);
                }
            }
        }
        Ok(staged)
    }

    fn validate_frame(
        &self,
        info: &ProcInfo,
        spans: &AppliedSpans,
    ) -> Result<(), TransportProcessError> {
        if let Some(anchor) = spans.current.anchor
            && anchor.sample_rate() != info.sample_rate
        {
            return Err(TransportProcessError::FrameDiscontinuity);
        }
        if let Some(boundary) = self.boundary
            && i64::from(boundary) != info.clock_samples.0
        {
            return Err(TransportProcessError::FrameDiscontinuity);
        }
        Ok(())
    }
}

impl SessionInbox for TransportState {
    fn scope(&mut self, id: ScopeId) -> Option<LevelInbox<'_, DeckProtocol>> {
        self.inbox.as_mut()?.scope(id)
    }
}

fn commit_due(
    due: &Due<'_, HostProtocol>,
    staged: &Staged,
    (closed, current): (&mut Vec<Span>, &mut Span),
    mut fx: Option<&mut FxSlotStore>,
) {
    let offset = due.offset();
    if due.commands().iter().any(|c| c.settings_change().is_some()) {
        if offset > current.offset {
            debug_assert!(closed.len() < closed.capacity());
            closed.push(*current);
        }
        let Staged {
            settings, anchor, ..
        } = *staged;
        *current = Span {
            offset,
            settings,
            anchor,
        };
    }
    for &command in due.commands() {
        if let HostPart::Fx(change) = command
            && let Some(fx) = fx.as_deref_mut()
        {
            fx.record_change(offset, due.seq(), change);
        }
    }
}

fn level_quiescent<P: Protocol<Clock = SessionFrame>>(
    level: &LevelInbox<'_, P>,
    start: SessionFrame,
) -> bool {
    !level.is_closing()
        && level.frames_until_due(start).is_none()
        && !level.has_deferred()
        && !level.has_committed()
}

#[cfg(test)]
mod activity_tests {
    use kithara_command::{Batch, Port, ScopedConfig, When, scoped_channel};
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    #[case::deferred(true)]
    #[case::committed(false)]
    fn an_empty_unfinished_batch_keeps_output_required(#[case] deferred: bool) {
        let (mut sender, mut inbox) =
            scoped_channel::<HostProtocol, DeckProtocol>(ScopedConfig::builder().build());
        sender
            .send(
                if deferred { When::Deferred } else { When::Next },
                Batch {
                    basis: Vec::new(),
                    commands: Vec::new(),
                },
            )
            .expect("empty fence");
        sender.publish().expect("publication");
        inbox.drain();
        if !deferred {
            inbox
                .root()
                .next_due(SessionFrame::new(0), 1)
                .expect("due fence")
                .commit();
        }
        assert!(!level_quiescent(&inbox.root(), SessionFrame::new(0)));
    }
}
