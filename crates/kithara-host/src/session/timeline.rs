use std::mem;

use kithara_command::{Rejection, Seq, When};
use kithara_platform::sync::Arc;
use kithara_play::{PlayError, SessionTransportSnapshot};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::{TempoTrajectory, TrajectoryError};
use kithara_warp::SessionAxis;
use tracing::warn;

use crate::{HostSettingsChange, HostSettled, api::Tempo};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placed {
    Next,
    At {
        frame: SessionFrame,
        epoch: Option<SessionEpoch>,
    },
}

#[derive(Clone, Copy, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Accepted {
    #[field(get, copy, vis = "pub(crate)")]
    caller: Seq,
    batch: Seq,
    change: HostSettingsChange,
    #[field(get, copy, vis = "pub(crate)")]
    asap: bool,
    placed: Placed,
    #[field(get, copy, vis = "pub(crate)")]
    superseded: bool,
    pub(crate) shared: bool,
}

impl Accepted {
    fn decides(
        &self,
        caller: Seq,
        change: HostSettingsChange,
        when: When<SessionFrame>,
        epoch: Option<SessionEpoch>,
    ) -> bool {
        !self.superseded
            && self.caller > caller
            && same_setting(self.change, change)
            && (self.asap
                || match (self.placed, when) {
                    (Placed::Next, _) => true,
                    (
                        Placed::At {
                            frame,
                            epoch: placed,
                        },
                        When::At(at),
                    ) => placed == epoch && frame <= at,
                    (Placed::At { .. }, When::Next | When::Deferred) => false,
                })
    }

    fn live_tempo(&self) -> bool {
        matches!(self.change, HostSettingsChange::Tempo(_)) && !self.superseded
    }

    pub(crate) fn settled(
        &self,
        outcome: Result<SessionFrame, Rejection<PlayError>>,
    ) -> HostSettled {
        HostSettled::Settings {
            seq: self.caller,
            change: self.change,
            outcome: if self.superseded {
                Err(Rejection::Refused(PlayError::Superseded))
            } else {
                outcome
            },
        }
    }

    fn step(&self, axis: Option<SessionEpoch>) -> Option<(SessionFrame, Tempo)> {
        match (self.change, self.placed) {
            (HostSettingsChange::Tempo(tempo), Placed::At { frame, epoch })
                if on_axis(epoch, axis) =>
            {
                Some((frame, tempo))
            }
            _ => None,
        }
    }

    pub(crate) fn yield_to(&mut self, newer: &Self) {
        if newer.caller > self.caller && same_setting(newer.change, self.change) {
            self.superseded = true;
        }
    }
}

fn on_axis(epoch: Option<SessionEpoch>, axis: Option<SessionEpoch>) -> bool {
    axis.is_none() || epoch == axis
}

fn same_setting(a: HostSettingsChange, b: HostSettingsChange) -> bool {
    match (a, b) {
        (HostSettingsChange::Metronome(a), HostSettingsChange::Metronome(b)) => {
            mem::discriminant(&a) == mem::discriminant(&b)
        }
        (a, b) => mem::discriminant(&a) == mem::discriminant(&b),
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Placement {
    #[field(get, copy, vis = "pub(crate)")]
    when: When<SessionFrame>,
    replaced: Option<Seq>,
    pub(crate) shared: bool,
}

#[derive(Clone, Copy)]
struct TempoRevision {
    caller: Option<Seq>,
    key: (SessionEpoch, Seq),
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct SessionTimeline {
    applied: TempoTrajectory,
    trajectory: Arc<TempoTrajectory>,
    #[field(get, copy, vis = "pub(crate)")]
    projection_revision: u64,
    axis: Option<SessionEpoch>,
    entries: Vec<Accepted>,
    latest_tempo: Option<TempoRevision>,
}

impl SessionTimeline {
    pub(crate) fn new(trajectory: TempoTrajectory) -> Self {
        Self {
            applied: trajectory.clone(),
            trajectory: Arc::new(trajectory),
            projection_revision: 0,
            axis: None,
            entries: Vec::new(),
            latest_tempo: None,
        }
    }

    pub(crate) fn trajectory(&self) -> &TempoTrajectory {
        &self.trajectory
    }

    pub(crate) fn trajectory_on(&self, axis: SessionAxis) -> Option<&Arc<TempoTrajectory>> {
        (self.axis == Some(axis.epoch()) && self.trajectory.sample_rate() == axis.sample_rate())
            .then_some(&self.trajectory)
    }

    pub(crate) fn tempo_revision(&self) -> Option<(SessionEpoch, Seq)> {
        self.latest_tempo.map(|tempo| tempo.key)
    }

    pub(crate) fn proposed_revision(
        &self,
        caller: Seq,
        epoch: SessionEpoch,
        root: Seq,
    ) -> (SessionEpoch, Seq) {
        self.newer_tempo(caller)
            .map_or((epoch, root), |held| held.key)
    }

    fn newer_tempo(&self, caller: Seq) -> Option<TempoRevision> {
        self.latest_tempo
            .filter(|held| held.caller.is_some_and(|last| last > caller))
    }

    pub(crate) fn abandon(&mut self) -> impl Iterator<Item = HostSettled> + use<> {
        self.trajectory = Arc::new(self.applied.clone());
        if let Some(tempo) = &mut self.latest_tempo {
            tempo.caller = None;
        }
        mem::take(&mut self.entries)
            .into_iter()
            .map(|entry| entry.settled(Err(Rejection::Unanswered)))
    }

    pub(crate) fn accept(
        &mut self,
        caller: Option<Seq>,
        batch: Seq,
        change: HostSettingsChange,
        asap: bool,
        epoch: Option<SessionEpoch>,
        placement: &Placement,
    ) {
        if let Some(replaced) = placement.replaced
            && let Some(entry) = self
                .entries
                .iter_mut()
                .find(|entry| entry.caller == replaced)
        {
            entry.superseded = true;
        }
        let placed = match placement.when {
            When::At(frame) => Placed::At { frame, epoch },
            When::Next | When::Deferred => Placed::Next,
        };
        if let (Placed::Next, HostSettingsChange::Tempo(tempo)) = (placed, change) {
            self.applied.initial_tempo(tempo);
        }
        let named = caller.unwrap_or(batch);
        self.entries.push(Accepted {
            caller: named,
            batch,
            change,
            asap,
            placed,
            superseded: false,
            shared: placement.shared,
        });
        if matches!(change, HostSettingsChange::Tempo(_)) {
            self.projection_revision = self.projection_revision.wrapping_add(1);
            if self.newer_tempo(named).is_none()
                && let Some(epoch) = epoch.or(self.axis)
            {
                self.latest_tempo = Some(TempoRevision {
                    caller: Some(named),
                    key: (epoch, batch),
                });
            }
        }
        self.replan();
    }

    fn check_step(&self, frame: SessionFrame, tempo: Tempo) -> Result<(), PlayError> {
        if self.applied.anchor_at(frame).frame() == frame
            || self.applied.changes_after(frame).next().is_some()
        {
            return Err(PlayError::Late);
        }
        let mut map = self.trajectory().clone();
        map.withdraw(frame);
        map.push(frame, tempo)
            .map_err(|error| PlayError::Internal(error.to_string()))
    }

    pub(crate) fn confirms(&self, epoch: Option<SessionEpoch>) -> bool {
        on_axis(epoch, self.axis)
    }

    pub(crate) fn has_shared_after(&self, at: SessionFrame) -> bool {
        self.entries.iter().any(|entry| {
            entry.shared
                && !entry.superseded
                && matches!(entry.placed, Placed::At { frame, .. } if frame > at)
        })
    }

    pub(crate) fn has_shared_pending(&self) -> bool {
        self.entries.iter().any(|entry| entry.shared)
    }

    pub(crate) fn has_tempo(&self, value: Tempo, at: SessionFrame) -> bool {
        self.trajectory.anchor_at(at).target_beats_per_second() == value.beats_per_second()
    }

    pub(crate) fn initial_tempo(&mut self, tempo: Tempo) {
        self.applied.initial_tempo(tempo);
        self.replan();
    }

    /// Follows the transport onto a new axis from its confirmed anchor,
    /// placing accepted steps on it. A tempo for the next block holds the
    /// old axis until answered. Its target block is unknown, so the
    /// confirmed anchor cannot be assumed to carry it yet.
    /// On the same axis, retires confirmed history after the previous pass's
    /// readers finish, retaining the basis of every unanswered tempo.
    /// An unanswered frame remains replaceable until its receipt is settled.
    pub(crate) fn observe(&mut self, snapshot: Option<SessionTransportSnapshot>) {
        let Some(snapshot) = snapshot else {
            return;
        };
        let axis = Some(snapshot.session_epoch());
        if self
            .entries
            .iter()
            .any(|entry| entry.live_tempo() && entry.placed == Placed::Next)
        {
            return;
        }
        if self.axis == axis {
            let from = self
                .entries
                .iter()
                .filter_map(|entry| entry.step(axis))
                .fold(snapshot.anchor().frame(), |from, (at, _)| {
                    from.min(SessionFrame::new(i64::from(at).saturating_sub(1)))
                });
            if self.applied.fold_before(from) {
                self.replan();
            }
            return;
        }
        self.applied.reaxis_observed(snapshot.anchor());
        self.axis = axis;
        self.replan();
    }

    /// Plans an accepted change at `when` on `epoch`'s axis. Returns `None`
    /// when a newer accepted change of that setting replaces re-placed
    /// `caller`.
    ///
    /// A newer tempo replaces an unreached accepted tempo on its frame,
    /// and the earliest one when it is earliest.
    ///
    /// # Errors
    ///
    /// [`PlayError::Late`] for a tempo at or before a step the map already
    /// runs, and [`PlayError::Internal`] for a step the map cannot represent.
    pub(crate) fn plan(
        &self,
        caller: Option<Seq>,
        change: HostSettingsChange,
        when: When<SessionFrame>,
        asap: bool,
        epoch: Option<SessionEpoch>,
        bound: Option<SessionFrame>,
    ) -> Result<Option<Placement>, PlayError> {
        if caller.is_some_and(|caller| {
            self.entries
                .iter()
                .any(|entry| entry.decides(caller, change, when, epoch))
        }) {
            return Ok(None);
        }
        let HostSettingsChange::Tempo(tempo) = change else {
            return Ok(Some(Placement {
                when,
                replaced: None,
                shared: false,
            }));
        };
        let replaced = self.entries.iter().rev().find(|entry| {
            entry.live_tempo()
                && match (when, entry.placed) {
                    (When::Next, Placed::Next) => asap && entry.asap,
                    (
                        When::At(at),
                        Placed::At {
                            frame,
                            epoch: placed,
                        },
                    ) if placed == epoch => {
                        frame == at
                            || (asap && entry.asap && bound.is_some_and(|bound| frame >= bound))
                    }
                    _ => false,
                }
        });
        let when = match (when, replaced.map(|entry| entry.placed)) {
            (When::At(_), Some(Placed::At { frame, .. })) => When::At(frame),
            (when, _) => when,
        };
        match when {
            When::At(frame) if on_axis(epoch, self.axis) => self.check_step(frame, tempo)?,
            When::Next | When::At(_) => {}
            When::Deferred => {
                return Err(PlayError::Internal(
                    "a tempo has no deferred executor moment".to_owned(),
                ));
            }
        }
        Ok(Some(Placement {
            when,
            replaced: replaced.map(Accepted::caller),
            shared: false,
        }))
    }

    pub(crate) fn preview(
        &self,
        placement: &Placement,
        value: Tempo,
    ) -> Result<TempoTrajectory, PlayError> {
        let mut trajectory = self.trajectory().clone();
        if let When::At(at) = placement.when {
            trajectory.withdraw(at);
            trajectory
                .push(at, value)
                .map_err(|e| PlayError::Internal(e.to_string()))?;
        }
        Ok(trajectory)
    }

    fn replan(&mut self) {
        let mut map = self.applied.clone();
        let mut steps: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| !entry.superseded)
            .filter_map(|entry| entry.step(self.axis))
            .collect();
        steps.sort_by_key(|(frame, _)| *frame);
        for (frame, tempo) in steps {
            put_step(&mut map, frame, tempo);
        }
        self.trajectory = Arc::new(map);
    }

    pub(crate) fn settle(&mut self, batch: Seq, applied: bool) -> Option<Accepted> {
        let index = self.entries.iter().position(|entry| entry.batch == batch)?;
        let entry = self.entries.remove(index);
        if !applied && entry.live_tempo() {
            self.projection_revision = self.projection_revision.wrapping_add(1);
        }
        if applied && let Some((frame, tempo)) = entry.step(self.axis) {
            put_step(&mut self.applied, frame, tempo);
        }
        self.replan();
        Some(entry)
    }
}

fn put_step(map: &mut TempoTrajectory, frame: SessionFrame, tempo: Tempo) {
    if map.anchor_at(frame).target_beats_per_second() == tempo.beats_per_second() {
        return;
    }
    map.withdraw(frame);
    match map.push(frame, tempo) {
        Ok(()) | Err(TrajectoryError::BeforeAnchor { .. }) => {}
        Err(error) => {
            warn!(%error, ?frame, "a tempo step does not fit the accepted map");
        }
    }
}
