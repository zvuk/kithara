use kithara_bufpool::HasPool;
use kithara_command::{Mailbox, Postbox, Seq, When};
use kithara_config::LiveConfig;
use kithara_events::TrackId;
use kithara_play::{
    DeckEqChange, DeckFxChange, DeckMixSettingsChange, DeckParameter, EqBandConfig, FxTarget,
    GainDb, InterruptionKind, LayoutRevision, Outbox, OutputSnapshot, PitchStep, PlayError, Player,
    Position, SeekBatch, SourceFailure, Track, TrackCommand, TrackFactory, TrackSettings,
    TrackSettingsChange, TrackStatus as PlayingStatus, WarpControlsChange,
};
use kithara_signal::{SegmentId, SessionFrame};

use super::{
    Queue, Transition,
    slots::{LoadState, Role},
    transition::TransitionRequest,
    types::{MaterialEntry, Placement, SeekPosition, TargetBound},
};
#[cfg(feature = "sources")]
use crate::loading::LoadReport;
use crate::{
    ActionAtItemEnd, AdvanceReason, PlaybackOrder, QueueError, QueueEvent, QueueRepeatMode,
    QueueSettingsChange, RepeatMode, TrackSource, TrackStatus,
};

/// The owner answers with the executor sequence, if the command has one.
pub type QueueTicket = kithara_command::Ticket<QueueError, Option<Seq>>;

pub(crate) type QueuePostbox<S> = Postbox<QueueCommand<S>, QueueError, Option<Seq>>;
pub(crate) type QueueMailbox<S> = Mailbox<QueueCommand<S>, QueueError, Option<Seq>>;

/// Queue commands resolved on the owner, using identities or an explicit ordinal.
pub enum QueueCommand<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    Append {
        id: TrackId,
        source: TrackSource<S>,
        position: Position,
    },
    Insert {
        id: TrackId,
        source: TrackSource<S>,
        after: Option<TrackId>,
    },
    ReplaceAt {
        index: usize,
        id: TrackId,
        source: TrackSource<S>,
    },
    Remove(TrackId),
    RemoveAll,
    SetTracks(Vec<TrackSource<S>>),
    Select {
        id: TrackId,
        transition: Transition,
    },
    ReplaceSource {
        id: TrackId,
        source: TrackSource<S>,
    },
    Next {
        transition: Transition,
        at: When<SessionFrame>,
    },
    Previous(Transition),
    Play {
        at: When<SessionFrame>,
    },
    Pause {
        at: When<SessionFrame>,
    },
    /// Sets one entry position for the last replacement, or seeks the shown track.
    Seek {
        to: Position,
    },
    /// Holds a seek only if the rows are unchanged and no receiver is shown.
    SeekEmpty {
        revision: u64,
        to: Position,
    },
    /// Rejects the seek if the shown track, receiver or segment changed.
    SeekTrack {
        item: TrackId,
        signal_origin: u64,
        segment: SegmentId,
        to: Position,
    },
    ConfigureTrack(TrackSettingsChange, When<SessionFrame>),
    StepPitch(PitchStep),
    GainProgram {
        item: TrackId,
        program: kithara_play::SlotGainProgram,
    },
    DeckPrograms(Vec<kithara_play::DeckProgram>),
    ConfigureQueue(QueueSettingsChange, When<SessionFrame>),
    SetActionAtItemEnd(ActionAtItemEnd),
    SetPlaybackOrder(PlaybackOrder),
    SetRepeat(RepeatMode),
    Mix(DeckMixSettingsChange, When<SessionFrame>),
    #[doc(hidden)]
    OutputMeter(super::meter::Registration),
    SetEqGain {
        band: usize,
        gain_db: f32,
    },
    SetEqKill {
        at: When<SessionFrame>,
        band: usize,
        layout: LayoutRevision,
        on: bool,
    },
    SetEqLayout(Vec<EqBandConfig>),
    ResetEq,
    Fx {
        at: When<SessionFrame>,
        changes: Vec<DeckFxChange>,
    },
    NotifyInterruption(InterruptionKind),
    Tick,
    Close,
    #[cfg(feature = "sources")]
    #[doc(hidden)]
    Load(LoadReport),
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(super) fn apply_command(
        &mut self,
        command: QueueCommand<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        self.validate_command(&command)?;
        let supersedes = matches!(
            command,
            QueueCommand::Select { .. }
                | QueueCommand::Next { .. }
                | QueueCommand::Previous(_)
                | QueueCommand::Pause { .. }
        );
        let standing = self.target.map(|target| target.to);
        let result = self.dispatch_command(command, output, out);
        if supersedes && (result.is_ok() || self.target.map(|target| target.to) != standing) {
            self.material.clear();
        }
        result
    }

    fn dispatch_command(
        &mut self,
        command: QueueCommand<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        match command {
            #[cfg(feature = "sources")]
            QueueCommand::Load(report) => {
                self.tracks.apply_report(report);
                Ok(None)
            }
            command @ (QueueCommand::Append { .. }
            | QueueCommand::Insert { .. }
            | QueueCommand::ReplaceAt { .. }
            | QueueCommand::Remove(_)
            | QueueCommand::RemoveAll
            | QueueCommand::SetTracks(_)
            | QueueCommand::Tick
            | QueueCommand::Close) => self.apply_items(command, output, out),
            command @ (QueueCommand::ConfigureQueue(..)
            | QueueCommand::SetActionAtItemEnd(_)
            | QueueCommand::SetPlaybackOrder(_)
            | QueueCommand::SetRepeat(_)
            | QueueCommand::Mix(..)
            | QueueCommand::OutputMeter(_)
            | QueueCommand::SetEqGain { .. }
            | QueueCommand::SetEqKill { .. }
            | QueueCommand::SetEqLayout(_)
            | QueueCommand::ResetEq) => self.apply_queue_settings(command, out),
            command @ (QueueCommand::Seek { .. }
            | QueueCommand::SeekEmpty { .. }
            | QueueCommand::SeekTrack { .. }) => self.apply_seek(&command, out),
            QueueCommand::Select { id, transition } => self.request_transition(
                TransitionRequest {
                    id,
                    transition,
                    at: When::Next,
                    reason: AdvanceReason::UserSelect,
                    auto: false,
                    playing: true,
                },
                output,
                out,
            ),
            QueueCommand::ReplaceSource { id, source } => {
                self.replace_source(id, source, output, out)
            }
            QueueCommand::Next { transition, at } => {
                self.next_target(transition, AdvanceReason::UserNext, at, true, output, out)
            }
            QueueCommand::Previous(transition) => {
                let ids = self.track_ids();
                self.navigation.prev(&ids).map_or(Ok(None), |id| {
                    self.request_transition(
                        TransitionRequest {
                            id,
                            transition,
                            at: When::Next,
                            reason: AdvanceReason::UserPrev,
                            auto: false,
                            playing: true,
                        },
                        output,
                        out,
                    )
                })
            }
            QueueCommand::Play { at } => self.play_at(at, output, out),
            QueueCommand::Pause { at } => self.pause_at(at, out),
            QueueCommand::ConfigureTrack(change, at) => self.configure_tracks(change, at, out),
            QueueCommand::StepPitch(step) => self.step_pitch(step, out),
            QueueCommand::Fx { at, changes } => self.apply_fx(at, &changes, out),
            QueueCommand::GainProgram { item, program } => {
                self.apply_gain_program(item, program, out)
            }
            QueueCommand::DeckPrograms(programs) => out.deck_programs(programs).map_err(Into::into),
            QueueCommand::NotifyInterruption(kind) => {
                self.deck.suspended = out.notify_interruption(kind)?;
                Ok(None)
            }
        }
    }

    fn id_in_use(&self, id: TrackId, replacing: bool) -> bool {
        self.tracks.records().iter().any(|entry| entry.id == id)
            || self.has_queued_material(id)
            || self.current == Some(id)
                && (replacing
                    || self.target.is_some()
                    || self.pending_handover.is_some()
                    || !self.material.is_empty())
    }

    pub(super) fn validate_command(&self, command: &QueueCommand<S>) -> Result<(), QueueError> {
        self.ensure_open()?;
        if let QueueCommand::Select { transition, .. } = command {
            transition
                .settings(self.config.settings.crossfade())
                .validate()
                .map_err(PlayError::from)?;
        }
        if let QueueCommand::Append { id, .. }
        | QueueCommand::Insert { id, .. }
        | QueueCommand::ReplaceAt { id, .. } = command
            && self.id_in_use(*id, matches!(command, QueueCommand::ReplaceAt { .. }))
        {
            return Err(QueueError::DuplicateTrackId(*id));
        }
        let id = match command {
            QueueCommand::ReplaceSource { id, .. } if self.has_queued_material(*id) => None,
            QueueCommand::Select { id, .. }
            | QueueCommand::ReplaceSource { id, .. }
            | QueueCommand::Remove(id) => Some(*id),
            QueueCommand::Insert { after, .. } => *after,
            _ => None,
        };
        if let Some(id) = id {
            self.tracks
                .records()
                .iter()
                .find(|record| record.id == id)
                .ok_or(QueueError::UnknownTrackId(id))?;
        }
        Ok(())
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn apply_fx(
        &mut self,
        at: When<SessionFrame>,
        changes: &[DeckFxChange],
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let sent = out.fx(at, changes)?;
        if let Some(seq) = sent {
            self.deck
                .pending
                .extend(changes.iter().copied().filter_map(|change| {
                    let DeckFxChange::Route { unit, .. } = change else {
                        return None;
                    };
                    Some((
                        seq,
                        DeckParameter::Fx {
                            unit,
                            target: FxTarget::Route,
                        },
                    ))
                }));
        }
        Ok(sent)
    }

    fn apply_gain_program(
        &mut self,
        item: TrackId,
        program: kithara_play::SlotGainProgram,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let index = self
            .active
            .position(|active| {
                active.role != Role::Leaving && active.track.snapshot().as_ref().item == item
            })
            .ok_or(PlayError::NotReady)?;
        self.active
            .get_mut(index)
            .ok_or(PlayError::NotReady)?
            .track
            .apply(TrackCommand::GainProgram(program), out)
            .map_err(Into::into)
    }

    fn apply_items(
        &mut self,
        command: QueueCommand<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        match command {
            QueueCommand::Append {
                id,
                source,
                position,
            } => {
                self.insert_entry(id, source, position, Placement::Append);
                self.arm_initial_load(output, out);
                Ok(None)
            }
            QueueCommand::Insert { id, source, after } => {
                self.insert_after(id, source, after, output, out)
            }
            QueueCommand::ReplaceAt { index, id, source } => {
                self.replace_entry(index, id, source, output, out)
            }
            QueueCommand::Remove(id) => self.remove_entry(id, output, out),
            QueueCommand::RemoveAll => self.clear_entries(out),
            QueueCommand::SetTracks(sources) => {
                self.clear_entries(out)?;
                for source in sources {
                    let id = TrackId::allocate();
                    self.insert_entry(id, source, Position::ZERO, Placement::Append);
                }
                self.arm_initial_load(output, out);
                Ok(None)
            }
            QueueCommand::Tick => {
                if let Some((now, _)) = self.clock {
                    Player::tick(self, now, out);
                }
                Ok(None)
            }
            QueueCommand::Close => self.close_tracks(out).map_err(Into::into),
            _ => unreachable!("item dispatch accepts only item lifecycle commands"),
        }
    }

    fn apply_queue_settings(
        &mut self,
        command: QueueCommand<S>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        match command {
            QueueCommand::SetActionAtItemEnd(action) => {
                self.config.action_at_item_end = action;
                self.announce(QueueEvent::ActionAtItemEndChanged { action });
                self.cancel_auto(out)?;
                Ok(None)
            }
            QueueCommand::SetPlaybackOrder(order) => {
                let ids = self.track_ids();
                self.navigation
                    .set_playback_order(order, &ids, self.current);
                self.config.playback_order = order;
                self.announce(QueueEvent::PlaybackOrderChanged { order });
                self.cancel_auto(out)?;
                Ok(None)
            }
            QueueCommand::SetRepeat(mode) => self.set_repeat_mode(mode, out),
            QueueCommand::Mix(change, at) => {
                let seq = out.mix(at, change)?;
                if matches!(change, DeckMixSettingsChange::Filter(_)) {
                    self.deck.pending.push((seq, DeckParameter::Filter));
                }
                Ok(Some(seq))
            }
            QueueCommand::OutputMeter(registration) => {
                self.register_output_meter(&registration, out);
                Ok(None)
            }
            QueueCommand::SetEqGain { band, gain_db } => {
                self.set_eq_gain(band, gain_db, out).map_err(Into::into)
            }
            QueueCommand::SetEqKill {
                at,
                band,
                layout,
                on,
            } => out
                .eq_at(at, vec![DeckEqChange::Kill { band, layout, on }])
                .map_err(Into::into),
            QueueCommand::SetEqLayout(bands) => self.set_eq_layout(&bands, out).map_err(Into::into),
            QueueCommand::ResetEq => out.eq(vec![DeckEqChange::Reset]).map_err(Into::into),
            QueueCommand::ConfigureQueue(change, at) => self.configure_queue(change, at, out),
            _ => unreachable!("settings dispatch accepts only queue settings commands"),
        }
    }

    fn insert_after(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        after: Option<TrackId>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let index = match after {
            Some(after) => {
                self.tracks
                    .records()
                    .iter()
                    .position(|record| record.id == after)
                    .ok_or(QueueError::UnknownTrackId(after))?
                    + 1
            }
            None => 0,
        };
        self.insert_entry(id, source, Position::ZERO, Placement::At(index));
        if after == self.current && self.current.is_some() {
            self.cancel_auto(out)?;
        }
        self.arm_initial_load(output, out);
        Ok(None)
    }

    fn replace_source(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        if self.material_owner() == Some(id) {
            self.validate_queued_source(id, &source)?;
            return self.queue_material(id, source, None);
        }
        self.start_material((id, MaterialEntry::Unbound), |queue| {
            queue.replace_current_source(id, source, output, out)
        })
    }

    #[cfg(feature = "sources")]
    fn validate_queued_source(
        &self,
        id: TrackId,
        source: &TrackSource<S>,
    ) -> Result<(), QueueError> {
        if matches!(source, TrackSource::Opener { .. }) {
            return Ok(());
        }
        if let Some(loader) = &self.loader {
            loader.source_config(id, source.clone())?;
        }
        Ok(())
    }

    #[cfg(not(feature = "sources"))]
    fn validate_queued_source(
        &self,
        _id: TrackId,
        _source: &TrackSource<S>,
    ) -> Result<(), QueueError> {
        Ok(())
    }

    fn set_repeat_mode(
        &mut self,
        mode: RepeatMode,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        self.navigation.set_repeat(mode);
        let mode = match mode {
            RepeatMode::Off => QueueRepeatMode::Off,
            RepeatMode::One => QueueRepeatMode::One,
            RepeatMode::All => QueueRepeatMode::All,
        };
        self.announce(QueueEvent::RepeatModeChanged { mode });
        self.cancel_auto(out)?;
        Ok(None)
    }
}

/// A track admits or applies a settings change only while it is neither
/// failed nor released, re-reading the live status on every call.
fn track_settings_eligible<T>(track: &T) -> bool
where
    T: Track,
{
    !matches!(
        track.snapshot().as_ref().status,
        PlayingStatus::Failed { .. } | PlayingStatus::Released
    )
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn admit_track_settings(
        &mut self,
        change: TrackSettingsChange,
        receivers: &[(usize, When<SessionFrame>)],
        current: Option<usize>,
        out: &Outbox<'_>,
    ) -> Result<(usize, bool), PlayError> {
        let mut deck_cost = 0;
        let mut moves_current = false;
        for &(index, when) in receivers {
            let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
            if !track_settings_eligible(&active.track) {
                continue;
            }
            let cost = match active.track.admit(change, when, out) {
                Ok(cost) => cost,
                Err(PlayError::Lane(_)) if active.role != Role::Current => continue,
                Err(error) => return Err(error),
            };
            deck_cost += cost.unwrap_or(0);
            moves_current |= Some(index) == current && cost.is_some();
        }
        for parked in self.active.parked_iter_mut() {
            if !track_settings_eligible(&parked.track) {
                continue;
            }
            match parked.track.admit(change, When::Next, out) {
                Ok(cost) => deck_cost += cost.unwrap_or(0),
                Err(PlayError::Lane(_)) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok((deck_cost, moves_current))
    }

    fn apply_track_settings(
        &mut self,
        change: TrackSettingsChange,
        receivers: Vec<(usize, When<SessionFrame>)>,
        current: Option<usize>,
        out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        let mut moved = false;
        for (index, when) in receivers {
            let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
            if !track_settings_eligible(&active.track) {
                continue;
            }
            let sent = match active
                .track
                .apply(TrackCommand::Configure(change, when), out)
            {
                Ok(sent) => sent,
                Err(PlayError::Lane(_)) if active.role != Role::Current => continue,
                Err(error) => return Err(error),
            };
            moved |= Some(index) == current && sent.is_some();
        }
        for parked in self.active.parked_iter_mut() {
            if !track_settings_eligible(&parked.track) {
                continue;
            }
            match parked
                .track
                .apply(TrackCommand::Configure(change, When::Next), out)
            {
                Ok(_) | Err(PlayError::Lane(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(moved)
    }

    fn configure_queue(
        &mut self,
        change: QueueSettingsChange,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        if matches!(at, When::At(_)) {
            return Err(PlayError::Untimed.into());
        }
        let change = match change {
            QueueSettingsChange::Crossfade(settings) => {
                QueueSettingsChange::Crossfade(settings.validate().map_err(PlayError::from)?)
            }
            change @ QueueSettingsChange::Gapless(_) => change,
        };
        self.config.settings.apply_change(change);
        if let QueueSettingsChange::Crossfade(settings) = change {
            self.announce(QueueEvent::CrossfadeSettingsChanged { settings });
        }
        self.withdraw_transition(out)?;
        Ok(None)
    }

    fn configure_tracks(
        &mut self,
        change: TrackSettingsChange,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let change = TrackSettings::check(change)?;
        let mut receivers: Vec<(usize, When<SessionFrame>)> = Vec::with_capacity(self.active.len());
        for (index, active) in self.active.iter().enumerate() {
            if active.role == Role::Leaving {
                continue;
            }
            let when = match active.track.snapshot().as_ref().status {
                PlayingStatus::Playing { .. } => at,
                _ => When::Next,
            };
            receivers.push((index, when));
        }
        if matches!(at, When::At(_)) && !receivers.iter().any(|(_, when)| *when == at) {
            return Err(PlayError::Untimed.into());
        }
        let current = self.active_current_index();
        let (deck_cost, moves_current) =
            self.admit_track_settings(change, &receivers, current, out)?;
        let withdraw = matches!(change, TrackSettingsChange::Speed(_))
            && moves_current
            && self.target.is_some_and(|target| {
                target.auto
                    && target.stale.is_none()
                    && target.repeat.is_none()
                    && self
                        .pending_handover
                        .is_some_and(|pending| pending.item == target.to)
                    && self
                        .incoming_index(target.to)
                        .and_then(|index| self.active.get(index))
                        .is_some_and(|active| matches!(active.role, Role::Incoming))
            });
        if deck_cost + usize::from(withdraw) > out.deck_available() {
            return Err(PlayError::Full("deck").into());
        }
        let moved = self.apply_track_settings(change, receivers, current, out)?;
        self.config.track.apply_change(change);
        if withdraw && moved {
            self.withdraw_auto(out)?;
        }
        Ok(None)
    }

    fn pause_at(
        &mut self,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        if let Some(target) = self.target.as_mut().filter(|target| target.awaits_seat()) {
            target.set_playing(false);
            return Ok(None);
        }
        let changing = self.target.is_some_and(|target| {
            target.playing
                && self.current == Some(target.to)
                && self.tracks.is_changing_source(target.to)
        });
        if !changing && self.active_current_index().is_none() && self.target.is_some() {
            self.withdraw_transition(out)?;
            self.target
                .as_mut()
                .ok_or(PlayError::NotReady)?
                .set_playing(false);
            return self.enter_armed(out).map_err(Into::into);
        }
        let sent = self.transport(TrackCommand::Pause { at }, out)?;
        if changing {
            self.cancel_target(out)?;
        }
        if let Some(target) = self.target.as_mut().filter(|target| !target.auto) {
            target.set_playing(false);
        }
        self.cancel_auto(out)?;
        Ok(sent)
    }

    fn play_at(
        &mut self,
        at: When<SessionFrame>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        self.check_material_play(at)?;
        if self.target.is_some_and(|target| {
            target.awaits_seat() || target.material.is_some() && self.current == Some(target.to)
        }) {
            self.play_seated_at(at)?;
            return self.enter_armed(out).map_err(Into::into);
        }
        let requested = self
            .target
            .filter(|target| !target.auto)
            .map(|target| (target.to, target.transition))
            .or_else(|| self.current.map(|id| (id, Transition::None)));
        if let Some((id, transition)) = requested
            && self
                .tracks
                .records()
                .iter()
                .any(|record| record.id == id && matches!(record.status, TrackStatus::Failed(_)))
        {
            return self.request_transition(
                TransitionRequest {
                    id,
                    transition,
                    at: When::Next,
                    reason: AdvanceReason::UserSelect,
                    auto: false,
                    playing: true,
                },
                output,
                out,
            );
        }
        if self.active_current_index().is_some() {
            let sent = self.transport(TrackCommand::Play { at }, out)?;
            if let Some(target) = self.target.as_mut().filter(|target| !target.auto) {
                target.set_playing(true);
            }
            if let Some(id) = self.current {
                self.tracks.set_status(id, TrackStatus::Consumed);
            }
            Ok(sent)
        } else if self.target.is_some() {
            self.target
                .as_mut()
                .ok_or(PlayError::NotReady)?
                .set_playing(true);
            self.enter_armed(out).map_err(Into::into)
        } else {
            self.next_target(
                Transition::None,
                AdvanceReason::InitialLoad,
                When::Next,
                true,
                output,
                out,
            )
        }
    }

    /// Keeps the replacement start on its target until the seat receipt;
    /// `Next` clears an earlier exact start without sending before that receipt.
    fn play_seated_at(&mut self, at: When<SessionFrame>) -> Result<Option<Seq>, QueueError> {
        match at {
            When::At(frame) => {
                if frame < self.earliest()? {
                    return Err(PlayError::Late.into());
                }
                self.target.as_mut().ok_or(PlayError::NotReady)?.bound =
                    Some(TargetBound::At(frame));
            }
            When::Next => {
                let target = self.target.as_mut().ok_or(PlayError::NotReady)?;
                target.bound = target
                    .bound
                    .filter(|bound| !matches!(bound, TargetBound::At(_)));
            }
            When::Deferred => return Err(PlayError::Untimed.into()),
        }
        self.target
            .as_mut()
            .ok_or(PlayError::NotReady)?
            .set_playing(true);
        Ok(None)
    }

    fn set_eq_gain(
        &self,
        band: usize,
        gain_db: f32,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let eq = &self.deck.mixer.eq;
        let observed = eq.layout().ok_or(PlayError::NotReady)?;
        let (layout, bands) = self
            .deck
            .pending_eq_layout
            .filter(|(layout, _)| layout.scope() == observed.scope())
            .unwrap_or_else(|| (observed, eq.bands()));
        if band >= bands {
            return Err(PlayError::EqBandOutOfRange { band, bands });
        }
        out.eq(vec![DeckEqChange::Gain {
            band,
            layout,
            gain: GainDb::from(gain_db),
        }])
    }

    fn set_eq_layout(
        &mut self,
        bands: &[EqBandConfig],
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if bands.len() > self.config.mixer.eq_bands() {
            return Err(PlayError::InvalidConfiguration {
                reason: "EQ layout exceeds the deck's configured band capacity".into(),
            });
        }
        let prep = self.config.prep.as_ref().ok_or(PlayError::NotReady)?;
        let layout = self.deck.mixer.eq.layout().ok_or(PlayError::NotReady)?;
        let sent = out.eq_layout(prep.worker.pools(), bands, self.config.mixer.sample_rate())?;
        self.deck.pending_eq_layout = sent.map(|seq| (layout.after(seq), bands.len()));
        Ok(sent)
    }

    fn step_pitch(
        &mut self,
        step: PitchStep,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let Some(controls) = self.config.warp_controls() else {
            return if matches!(step, PitchStep::Keylock(_)) {
                Err(PlayError::NotReady.into())
            } else {
                Ok(None)
            };
        };
        let pitch = controls.pitch();
        let stepped = pitch.step(step);
        if stepped == pitch {
            return Ok(None);
        }
        self.configure_tracks(WarpControlsChange::Pitch(stepped).into(), When::Next, out)
    }

    pub(super) fn transport(
        &mut self,
        command: TrackCommand,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let index = self.active_current_index().ok_or(PlayError::NoActiveSlot)?;
        self.active
            .get_mut(index)
            .ok_or(PlayError::NoActiveSlot)?
            .track
            .apply(command, out)
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn apply_seek(
        &mut self,
        command: &QueueCommand<S>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        match *command {
            QueueCommand::Seek { to } => {
                if self.bind_material_seek(to, out)? {
                    Ok(None)
                } else {
                    self.seek_to(to, out)
                }
            }
            QueueCommand::SeekEmpty { revision, to } => {
                if revision != self.tracks.revision()
                    || self.shown_index().is_some()
                    || self.material_owner().is_some()
                {
                    return Err(PlayError::NotReady.into());
                }
                self.seek_to(to, out)
            }
            QueueCommand::SeekTrack {
                item,
                signal_origin,
                segment,
                to,
            } => {
                let shown = self.shown_index().and_then(|index| self.active.get(index));
                if self.material_owner().is_some()
                    || shown.is_none_or(|active| {
                        active.item != item
                            || active.signal_origin != signal_origin
                            || active.track.snapshot().as_ref().segment != segment
                    })
                {
                    return Err(QueueError::NotReady(item));
                }
                self.seek_to(to, out)
            }
            _ => unreachable!("seek dispatch accepts only seek commands"),
        }
    }

    pub(super) fn holds_position(track: &F::Track, to: Position) -> bool {
        let snapshot = track.snapshot();
        let snapshot = snapshot.as_ref();
        !snapshot.pending_lane
            && snapshot.position == to
            && matches!(
                snapshot.status,
                PlayingStatus::Loading | PlayingStatus::Loaded | PlayingStatus::Paused { .. }
            )
    }

    pub(super) fn seek_to(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let Some(index) = self.shown_index() else {
            self.held_position = Some(SeekPosition::Held(to));
            return Ok(None);
        };
        let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
        if !matches!(self.held_position, Some(SeekPosition::Pending { .. }))
            && Self::holds_position(&active.track, to)
        {
            self.held_position = None;
            return Ok(None);
        }
        let item = active.item;
        let signal_origin = active.signal_origin;
        if matches!(active.load, Some(LoadState::Opening(_))) {
            self.held_position = Some(SeekPosition::Opening {
                item,
                signal_origin,
                to,
            });
            return Ok(None);
        }
        let sent = active.track.seek(to, out)?;
        self.withdraw_auto(out)?;
        self.held_position = Some(SeekPosition::Pending {
            item,
            signal_origin,
            sent,
            to,
            segment: None,
        });
        Ok(sent.map(SeekBatch::seq))
    }
}

pub(super) fn play_error(error: QueueError) -> PlayError {
    match error {
        QueueError::Play(error) => error,
        QueueError::UnknownTrackId(item) => PlayError::ItemConsumed { item },
        QueueError::NotReady(_) => PlayError::NotReady,
        error => PlayError::ItemFailed(SourceFailure::classify(&error)),
    }
}
