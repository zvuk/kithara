use kithara_beat::{BeatGridModel, BeatGridState};
use kithara_command::{Seq, When};
use kithara_play::{
    Bound, Outbox, PlayError, Player, Position, SeekBatch, Settled, Track, TrackCommand,
    TrackReceipt, TrackSettings, TrackSettingsChange, TrackStatus,
};
use kithara_render::{
    LaneFrame,
    bridge::{DeckPart, Returned},
};
use kithara_signal::{FrameCount, SessionFrame};
use tracing::warn;

use super::{
    Linked, LinkedPlayer, LinkedSnapshot, SyncMode, SyncStatus, Waiting,
    geometry::{PastEnd, Placement, cue_position, is_final, place},
    state::{Cause, ContinuationAdmission, Cue, Reissued, Relocation},
};
use crate::{GridAnswer, GridRefusal, TempoTrajectory, covers, entry};

/// Whether `grid` answers a parked command: a Play or Seek is placed or
/// refused by it, and a Load or Sync needs its position covered.
fn resolves(waiting: Waiting, grid: &BeatGridModel, required: Position) -> bool {
    match waiting {
        Waiting::Play { .. } => !matches!(
            place(grid, Cue::Covered(required), PastEnd::LastBeat),
            Placement::Wait
        ),
        Waiting::Seek { .. } => covers(grid.geometry(), required),
        Waiting::Load { .. } | Waiting::Sync { .. } | Waiting::Align { .. } => {
            covers(grid.geometry(), required)
        }
    }
}

/// What a refused synchronization step does next.
pub(super) enum Refusal {
    /// Room or a timed pass can come.
    Retry,
    /// The step is given up.
    Drop,
    /// An Internal refusal: the track left SYNC.
    Unsyncable,
}

impl<P: Track> Linked<P> {
    fn apply_waiting(
        &mut self,
        waiting: Waiting,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        match waiting {
            Waiting::Play { at, .. } => self.apply(TrackCommand::Play { at }, out),
            Waiting::Seek { required } => self.reissue_seek(required, out),
            Waiting::Sync { .. } if self.synced() => {
                if matches!(
                    self.inner.snapshot().as_ref().status,
                    TrackStatus::Playing { .. }
                ) {
                    let at = self.earliest(out)?;
                    self.correct(Self::plan(out)?, at, Cause::Drift, out)
                } else {
                    self.enter_sync(out)
                }
            }
            Waiting::Align { .. } if self.synced() => self.align(out),
            Waiting::Load { .. } | Waiting::Sync { .. } | Waiting::Align { .. } => Ok(None),
        }
    }

    /// Drops the grid; a refusal it carried becomes a wait for the next one.
    pub(super) fn clear_grid(&mut self) {
        self.grid = None;
        self.plan_end = None;
        if self.mode == SyncMode::Unsyncable {
            self.mode = SyncMode::NoGrid;
        }
    }

    pub(super) fn cue_on_beat(&mut self, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let Some(cue) = self.cue else {
            return Ok(None);
        };
        let Some(grid) = self.grid.as_ref() else {
            return Ok(None);
        };
        let position = match place(grid, cue, PastEnd::LastBeat) {
            Placement::At(position) => position,
            Placement::Wait => return Ok(None),
            Placement::Refused => {
                return Err(PlayError::Internal(
                    "the final grid holds no beat for this cue".into(),
                ));
            }
        };
        let Some(pass) = out.pass() else {
            return Ok(None);
        };
        let host = pass.planned_tempo;
        let source = self.source(host, grid)?;
        let Some(at) = entry(
            host,
            &source,
            position,
            Bound::AtOrAfter(pass.deck_earliest()),
        ) else {
            return Ok(None);
        };
        let (value, coverage) = self.curve(host, &source, position, at, None)?;
        tracing::debug!(
            item = u64::from(self.inner.snapshot().as_ref().item),
            ?position,
            entry = i64::from(at),
            speed = ?value,
            "preparing synchronized load cue"
        );
        let sent = self.send_cue(position, value, Some((at, coverage)), out)?;
        self.cue = None;
        self.withdraw_start(position);
        self.waiting = self.waiting.and_then(|waiting| waiting.cued(position));
        Ok(sent)
    }

    fn dispatch_seek(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<SeekBatch>, PlayError> {
        if self.synced() {
            self.seek_synced(to, out)
        } else {
            self.inner.seek(to, out)
        }
    }

    /// Puts the track on the host; a refused alignment restores the mode,
    /// cue and wait the track had.
    fn enter_sync(&mut self, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let previous = (self.mode, self.cue, self.waiting);
        self.mode = SyncMode::On;
        let result = self.align(out);
        if result.is_err() {
            (self.mode, self.cue, self.waiting) = previous;
        }
        result
    }

    /// A cue stays owed until placed, so a refusal that would drop it refuses SYNC.
    pub(super) fn prepare_cue(&mut self, out: &mut Outbox<'_>) {
        if let Err(error) = self.cue_on_beat(out)
            && let Refusal::Drop = self.triage(&error, out)
        {
            self.refuse_sync(out);
        }
    }

    pub(super) fn refuse_sync(&mut self, out: &mut Outbox<'_>) {
        self.mode = if self
            .grid
            .as_ref()
            .is_some_and(|grid| matches!(grid.as_raw().state, BeatGridState::Provisional))
        {
            SyncMode::NoGrid
        } else {
            SyncMode::Unsyncable
        };
        self.cue = None;
        self.alignment = None;
        self.plan_end = None;
        self.resume_wait(out);
    }

    fn reissue_seek(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let sent = self.dispatch_seek(to, out)?;
        if let Some(batch) = sent {
            let relocation = self.relocation.get_or_insert_with(|| Relocation {
                caller: batch.seq(),
                required: to,
                sent: None,
            });
            relocation.sent = Some(batch.into());
        }
        Ok(sent.map(SeekBatch::seq))
    }

    /// Whether a loaded track with its start settled can enter on this pass.
    fn resumable(&self, out: &Outbox<'_>) -> bool {
        let status = self.inner.snapshot().as_ref().status;
        !matches!(
            status,
            TrackStatus::Idle | TrackStatus::Loading | TrackStatus::Released
        ) && self.start.is_none()
            && out.pass().is_some_and(|pass| {
                self.inner
                    .entry(Bound::AtOrAfter(pass.earliest()), out)
                    .is_some()
            })
    }

    /// A late waiting command drops: its frame passed while it waited.
    fn resume_wait(&mut self, out: &mut Outbox<'_>) {
        let Some(waiting) = self.waiting else {
            return;
        };
        if !self.resumable(out) {
            return;
        }

        let required = match waiting {
            Waiting::Play { .. } | Waiting::Sync { .. } | Waiting::Align { .. } => {
                cue_position(self.inner.snapshot().as_ref())
            }
            Waiting::Load { .. } | Waiting::Seek { .. } => waiting.required(),
        };
        if self.synced()
            && self
                .grid
                .as_ref()
                .is_none_or(|grid| !resolves(waiting, grid, required))
        {
            if let Waiting::Seek { .. } = waiting
                && self
                    .grid
                    .as_ref()
                    .is_some_and(|grid| is_final(grid) && !covers(grid.geometry(), required))
            {
                self.waiting = None;
                if let Some(relocation) = &mut self.relocation {
                    relocation.sent = None;
                }
                return;
            }
            if let Waiting::Sync { .. } = waiting {
                self.waiting = Some(Waiting::Sync { required });
            } else if let Waiting::Align { .. } = waiting {
                self.waiting = Some(Waiting::Align { required });
            }
            return;
        }

        self.waiting = None;
        let Err(error) = self.apply_waiting(waiting, out) else {
            return;
        };
        if let Refusal::Retry = self.triage(&error, out)
            && !matches!(error, PlayError::Late)
        {
            self.waiting = Some(waiting);
        }
    }

    /// A new grid turns a track waiting for one to SYNC and aligns a synchronized one.
    fn take_grid(&mut self, model: BeatGridModel, out: &mut Outbox<'_>) {
        self.tempo = None;
        self.grid = Some(model);
        if self.continuation.is_some() {
            return;
        }

        let track = self.inner.snapshot();
        let playing = matches!(track.as_ref().status, TrackStatus::Playing { .. });
        match self.mode {
            SyncMode::NoGrid => {
                self.mode = SyncMode::On;
                let required = cue_position(track.as_ref());
                self.waiting.get_or_insert(Waiting::Sync { required });
                self.resume_wait(out);
            }
            SyncMode::On if playing && self.waiting.is_none() => {
                self.alignment = Some(Cause::Drift);
                self.realign(out);
            }
            SyncMode::On => {
                if self.start.is_some() {
                    self.cue = Some(Cue::Beat(track.as_ref().position));
                } else if !playing {
                    self.alignment = Some(Cause::Drift);
                }
                self.prepare_cue(out);
                if self.cue.is_none() {
                    self.resume_wait(out);
                }
            }
            SyncMode::Off | SyncMode::Unsyncable => {}
        }
    }

    /// Sorts a refused step; an Internal refusal refuses SYNC here.
    pub(super) fn triage(&mut self, error: &PlayError, out: &mut Outbox<'_>) -> Refusal {
        match error {
            PlayError::Full(_) | PlayError::Late | PlayError::NotReady | PlayError::Untimed => {
                Refusal::Retry
            }
            PlayError::Internal(_) if self.synced() => {
                warn!(%error, "track cannot follow the host");
                self.refuse_sync(out);
                Refusal::Unsyncable
            }
            _ => {
                warn!(%error, "synchronized step dropped");
                Refusal::Drop
            }
        }
    }

    pub(super) fn withdraw_start(&mut self, required: Position) {
        if self.start.take().is_some() {
            self.waiting = Some(Waiting::Play {
                required,
                at: When::Next,
            });
        }
    }
}

impl<P: Track> Player for Linked<P> {
    type Command = TrackCommand;
    type Snapshot = LinkedSnapshot<P::Snapshot>;

    fn apply(
        &mut self,
        command: TrackCommand,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        match command {
            TrackCommand::Load { item, position } => self.load_item(item, position, out),
            TrackCommand::Seek { to } => {
                Track::seek(self, to, out).map(|sent| sent.map(SeekBatch::seq))
            }
            TrackCommand::Jump { to, at } if self.synced() => self.jump_synced(to, at, out),
            TrackCommand::Pause { at } => {
                self.paused_in_place |= matches!(
                    self.inner.snapshot().as_ref().status,
                    TrackStatus::Playing { .. } | TrackStatus::Faded { .. }
                );
                if self.synced() {
                    self.waiting = None;
                }
                self.inner.apply(TrackCommand::Pause { at }, out)
            }
            TrackCommand::Configure(change, at) => self
                .synced_speed(change)
                .and_then(|()| self.inner.apply(TrackCommand::Configure(change, at), out)),
            TrackCommand::Play { at } if self.synced() => self.play_synced(at, out),
            TrackCommand::Fade { at, envelope, dir } if self.synced() => {
                self.fade_synced(at, envelope, dir, out)
            }
            TrackCommand::Clock(_) => Err(PlayError::InvalidConfiguration {
                reason: "SYNC owns the clock of a linked track".to_owned(),
            }),
            other => self.inner.apply(other, out),
        }
    }

    fn entry(&self, bound: Bound, out: &Outbox<'_>) -> Option<SessionFrame> {
        if !self.synced() {
            return self.inner.entry(bound, out);
        }
        let host = out.pass()?.planned_tempo;
        self.inner.entry(bound, out)?;
        let track = self.inner.snapshot();
        if matches!(
            track.as_ref().status,
            TrackStatus::Idle | TrackStatus::Loading | TrackStatus::Released
        ) {
            return None;
        }
        self.grid.as_ref().and_then(|grid| {
            let position = cue_position(track.as_ref());
            entry(host, &self.source(host, grid).ok()?, position, bound)
        })
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, out: &mut Outbox<'_>) -> Settled {
        let continuation = self.continuation.as_ref().and_then(|entry| {
            let ContinuationAdmission::Submitted { to, seq: submitted } = entry.admission else {
                return None;
            };
            let TrackReceipt::Deck { seq, batch, .. } = &receipt else {
                return None;
            };
            if *seq != submitted {
                return None;
            }
            Some(batch.commands.iter().find_map(|part| match part {
                DeckPart::Returned(Returned::SourceContinued {
                    to: slot,
                    mark,
                    media_origin,
                }) if *slot == to => Some((*mark, *media_origin)),
                _ => None,
            }))
        });
        let settled = self.inner.settle(receipt, out);
        if let Some(cut) = continuation
            && let Some(entry) = self.continuation.take()
        {
            self.settle_continuation(&entry, &settled, cut);
        }
        self.answer_reissued(&settled);
        if matches!(&settled,
            Settled::Applied { seq, .. } | Settled::Rejected { seq, .. }
                if self.start == Some(*seq)
        ) {
            self.start = None;
        }
        if self.cue.is_none() && matches!(self.waiting, Some(Waiting::Load { .. })) {
            self.resume_wait(out);
        }
        settled
    }

    fn snapshot(&self) -> Self::Snapshot {
        let track = self.inner.snapshot();
        let remaining = self.correction.as_ref().and_then(|(_, correction)| {
            let mark = track
                .as_ref()
                .mark
                .filter(|mark| mark.lane.segment == correction.segment)?;
            let elapsed = usize::try_from(mark.session.frames_since(correction.at)?).ok()?;
            let frames = correction.frames.get().checked_sub(elapsed)?;
            (frames > 0).then_some(FrameCount::new(frames))
        });
        let sync = match self.mode {
            SyncMode::Off => SyncStatus::Off,
            SyncMode::Unsyncable | SyncMode::NoGrid => SyncStatus::Unsyncable,
            SyncMode::On => self.waiting.map_or_else(
                || {
                    remaining.map_or(SyncStatus::On, |remaining| SyncStatus::Correcting {
                        remaining,
                    })
                },
                |waiting| SyncStatus::WaitingForGrid {
                    required: waiting.required(),
                },
            ),
        };
        LinkedSnapshot { track, sync }
    }

    fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>) {
        self.adopt_tempo();
        self.keep_clock(out);
        self.inner.tick(now, out);
        self.drain_lane_receipts();
        self.update_correction();
        if self.synced() && self.tempo.is_none() {
            self.renew_plan(out);
            self.realign(out);
        }
        if self.synced() {
            self.prepare_cue(out);
        }
        if self.cue.is_none() {
            self.resume_wait(out);
        }
    }
}

impl<P: Track> Track for Linked<P> {
    fn accept_tempo(&mut self, trajectory: &TempoTrajectory) {
        self.inner.accept_tempo(trajectory);
    }

    fn admit(
        &mut self,
        change: TrackSettingsChange,
        at: When<SessionFrame>,
        out: &Outbox<'_>,
    ) -> Result<Option<usize>, PlayError> {
        self.synced_speed(change)?;
        self.inner.admit(change, at, out)
    }

    fn cue(
        &mut self,
        position: Position,
        speed: kithara_sync::SpeedCurve,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        self.paused_in_place = false;
        self.send_cue(position, speed, None, out)
    }

    fn finish_group(&mut self, result: Result<Seq, &mut Vec<DeckPart>>) {
        self.bind_continuation(result.as_ref().ok().copied());
        self.inner.finish_group(result);
    }

    fn follows_host(&self) -> bool {
        LinkedPlayer::synced(self)
    }

    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>> {
        self.adopt_tempo();
        let receipt = self.inner.lane_receipt()?;
        match &receipt {
            Settled::Applied { seq, at } => self.correction_applied(*seq, *at),
            Settled::Rejected { seq, reason } => self.speed_rejected(*seq, reason),
            Settled::Pending => {}
        }
        Some(receipt)
    }

    fn prepare_entry(&mut self, at: SessionFrame, out: &mut Outbox<'_>) -> Result<bool, PlayError> {
        if !self.inner.prepare_entry(at, out)? {
            return Ok(false);
        }
        if !self.synced() {
            return Ok(true);
        }
        let snapshot = self.inner.snapshot();
        let track = snapshot.as_ref();
        if matches!(track.status, TrackStatus::Playing { .. }) {
            return Ok(true);
        }
        if matches!(
            track.status,
            TrackStatus::Idle | TrackStatus::Loading | TrackStatus::Released
        ) || self.cue.is_some()
        {
            return Ok(false);
        }
        let ended = matches!(track.status, TrackStatus::Ended { .. });
        let position = cue_position(track);
        let Some(grid) = self
            .grid
            .as_ref()
            .filter(|grid| covers(grid.geometry(), position))
        else {
            return Ok(false);
        };
        let host = Self::plan(out)?;
        let source = self.source(host, grid)?;
        let (curve, coverage) = self.curve(host, &source, position, at, None)?;
        if !ended && self.inner.prepared_speed() == Some(&curve) {
            return Ok(true);
        }
        tracing::debug!(
            item = u64::from(track.item),
            ?position,
            entry = i64::from(at),
            prepared = ?self.inner.prepared_speed(),
            speed = ?curve,
            "repreparing silent linked entry"
        );
        self.send_cue(position, curve, Some((at, coverage)), out)?;
        Ok(false)
    }

    fn prepare_source_continuation(
        &mut self,
        at: SessionFrame,
        position: Position,
        speed: kithara_sync::SpeedCurve,
        out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        if self.synced() {
            self.prepare_synced_continuation(at, position, speed, out)
        } else {
            self.inner
                .prepare_source_continuation(at, position, speed, out)
        }
    }

    fn seek(&mut self, to: Position, out: &mut Outbox<'_>) -> Result<Option<SeekBatch>, PlayError> {
        let sent = self.dispatch_seek(to, out)?;
        self.paused_in_place = false;
        self.relocation = sent.map(|batch| Relocation {
            caller: batch.seq(),
            required: to,
            sent: Some(batch.into()),
        });
        Ok(sent)
    }

    fn seek_applied(&mut self, seq: Seq) -> Option<bool> {
        self.drain_lane_receipts();
        match self.relocation {
            Some(Relocation {
                caller,
                sent: Some(Reissued::Lane(sent)),
                ..
            }) if caller == seq => self.inner.seek_applied(sent),
            Some(Relocation {
                caller,
                sent: Some(Reissued::Deck { applied, .. }),
                ..
            }) if caller == seq => applied,
            Some(Relocation {
                caller, sent: None, ..
            }) if caller == seq => {
                if matches!(self.waiting, Some(Waiting::Seek { .. })) {
                    None
                } else {
                    Some(false)
                }
            }
            _ => self.inner.seek_applied(seq),
        }
    }

    delegate::delegate! {
        to self.inner {
            fn wants_output(&self) -> bool;
            fn projected(&self) -> TrackSettings;
            fn source_request(&self) -> Option<Seq>;
            fn source_closed(&self) -> bool;
            fn prepared_speed(&self) -> Option<&kithara_sync::SpeedCurve>;
            fn planned(
                &self,
                at: SessionFrame,
                sample_rate: std::num::NonZeroU32,
            ) -> Result<(Position, f64), PlayError>;
            fn planned_law(&self, at: SessionFrame) -> Result<kithara_sync::SpeedCurve, PlayError>;
            fn planned_end(
                &self,
                sample_rate: std::num::NonZeroU32,
            ) -> Result<Option<SessionFrame>, PlayError>;
        }
        to self {
            #[call(tempo_inputs)]
            fn tempo_bounds(&self, pass: kithara_play::DeckPass<'_>) -> kithara_play::TempoBounds;
            #[call(submit_tempo)]
            fn prepare_tempo(
                &mut self,
                proposal: &mut kithara_play::TempoProposal<'_>,
                out: &mut Outbox<'_>,
            ) -> Result<(), PlayError>;
        }
    }
}

impl<P: Track> LinkedPlayer for Linked<P> {
    fn grid(&mut self, answer: GridAnswer, out: &mut Outbox<'_>) {
        if self.inner.snapshot().as_ref().item != answer.item {
            return;
        }
        if let (Some(current), Ok(model)) = (&self.grid, &answer.model)
            && current.as_raw().model_id == model.as_raw().model_id
            && model.as_raw().revision < current.as_raw().revision
        {
            return;
        }
        let validated = answer.model.and_then(|model| {
            let host = Self::plan(out).map_err(|error| GridRefusal {
                reason: error.to_string(),
            })?;
            self.source(host, &model).map_err(|error| GridRefusal {
                reason: error.to_string(),
            })?;
            Ok(model)
        });
        match validated {
            Ok(model)
                if self.grid.as_ref().is_some_and(|current| {
                    current.geometry() == model.geometry()
                        && current.as_raw().state == model.as_raw().state
                }) =>
            {
                self.grid = Some(model);
            }
            Ok(model) => self.take_grid(model, out),
            Err(refusal) => {
                warn!(item = ?answer.item, %refusal, "track grid unavailable");
                if self.synced() {
                    self.refuse_sync(out);
                }
                self.clear_grid();
            }
        }
    }

    fn lane_room(&self) -> usize {
        if !self.synced() || self.grid.is_none() {
            usize::MAX
        } else {
            self.inner.snapshot().as_ref().lane_room
        }
    }

    fn lead(&self, delivery: FrameCount) -> Option<FrameCount> {
        if !self.synced()
            || !matches!(
                self.inner.snapshot().as_ref().status,
                TrackStatus::Playing { .. }
            )
        {
            return None;
        }
        let snapshot = self.inner.snapshot();
        let track = snapshot.as_ref();
        Some(FrameCount::new(
            delivery
                .get()
                .saturating_add(track.ring_depth.get())
                .saturating_add(track.engine_latency.get()),
        ))
    }

    fn realign(&mut self, trajectory: &TempoTrajectory, at: SessionFrame, out: &mut Outbox<'_>) {
        if !matches!(
            self.inner.snapshot().as_ref().status,
            TrackStatus::Playing { .. }
        ) {
            self.retime(trajectory, &[at], out);
            return;
        }
        if self.synced()
            && let Err(error) = self.correct(trajectory, at, Cause::Drift, out)
        {
            self.alignment = Some(Cause::Drift);
            warn!(?at, %error, "tempo phase correction awaits a lane");
        }
    }

    fn retime(
        &mut self,
        trajectory: &TempoTrajectory,
        frames: &[SessionFrame],
        out: &mut Outbox<'_>,
    ) {
        if !self.synced() || self.grid.is_none() {
            return;
        }
        if matches!(
            self.inner.snapshot().as_ref().status,
            TrackStatus::Playing { .. }
        ) {
            self.retime_sounding(trajectory, frames, out);
            return;
        }
        for &at in frames {
            if self.synced() {
                self.retime_silent(trajectory, at, out);
            }
        }
    }

    fn scope_parts(&self) -> usize {
        let snapshot = self.inner.snapshot();
        usize::from(
            self.synced()
                && self.grid.is_some()
                && snapshot.as_ref().attached
                && !matches!(snapshot.as_ref().status, TrackStatus::Playing { .. }),
        )
    }

    fn sync(&mut self, on: bool, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        if !on {
            self.tempo = None;
            self.mode = SyncMode::Off;
            self.waiting = None;
            self.cue = None;
            self.alignment = None;
            self.plan_end = None;
            return Ok(None);
        }
        if self.mode == SyncMode::On {
            return Ok(None);
        }
        self.enter_sync(out)
    }

    fn synced(&self) -> bool {
        self.mode == SyncMode::On
    }
}
