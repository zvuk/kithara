use kithara_bufpool::HasPool;
use kithara_command::{Seq, When};
use kithara_events::TrackId;
use kithara_play::{
    Bound, CrossfadeSettings, Outbox, OutputSnapshot, PlayError, Track, TrackFactory,
};

use super::{
    super::{
        Queue,
        slots::{LoadState, Role},
        types::{MaterialEntry, Target, TargetBound},
    },
    request::{TransitionRequest, idle_preload},
};
use crate::{AdvanceReason, QueueError, TrackStatus};

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn arbitrate_exact_custody(&mut self, id: TrackId) -> bool {
        if let Some(index) = self.active.position(|active| active.role == Role::Current)
            && let Some(active) = self.active.get_mut(index)
            && active.track.arbitrate_tempo_custody()
        {
            return true;
        }
        if let Some(index) = self.active.position(|active| active.item == id)
            && let Some(active) = self.active.get_mut(index)
            && active.track.arbitrate_tempo_custody()
        {
            return true;
        }
        if let Some(index) = self.active.parked_position(|parked| parked.item == id)
            && let Some(entry) = self.active.parked_get_mut(index)
        {
            return entry.track.arbitrate_tempo_custody();
        }
        false
    }

    /// Admits an exact entry before its request replaces anything: its refusal
    /// leaves the armed transition, the idle preloads and the records as they
    /// stood. A published tempo child on either participant refuses the entry
    /// before it changes anything, and an unpublished candidate yields to it.
    /// A successor on the deck enters where it stands.
    /// One off the deck is seated for the try and keeps seat and media on refusal.
    pub(super) fn enter_exact(
        &mut self,
        target: Target,
        auto: bool,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let standing = self.target;
        self.refuse_exact_under_custody(target.to)?;
        if let Some(replaced) = standing.filter(|replaced| self.seat_in_flight(*replaced)) {
            return Err(QueueError::NotReady(replaced.to));
        }
        if self.holds_on_deck(target.to) {
            return self.enter_held_exact(target, standing, auto, out);
        }
        self.enter_seated_exact(target, standing, auto, output, out)
    }

    fn enter_held_exact(
        &mut self,
        target: Target,
        standing: Option<Target>,
        auto: bool,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let id = target.to;
        let entered = match self.enter_held(target, out) {
            Ok(Some(sent)) => sent,
            Ok(None) => return Err(PlayError::NotReady.into()),
            Err(error) => return Err(error.into()),
        };
        self.retire_replaced_by_exact(standing, id, auto, out)?;
        Ok(Some(entered))
    }

    fn enter_seated_exact(
        &mut self,
        target: Target,
        standing: Option<Target>,
        auto: bool,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let id = target.to;
        self.target = Some(target);
        let load = match self.load_track(id, Role::Incoming, output, out) {
            Ok(load) => load,
            Err(error) => {
                self.target = standing;
                if !self.holds_a_track(id) && !self.tracks.restore_source(id) {
                    self.tracks.fail(id, &error);
                }
                return Err(error);
            }
        };
        match self.enter_armed(out) {
            Ok(sent) => {
                self.retire_replaced_by_exact(standing, id, auto, out)?;
                Ok(sent.or(load))
            }
            Err(error) => {
                self.target = standing;
                self.hold_refused_seat(id, standing);
                Err(error.into())
            }
        }
    }

    fn exact_custody_stands(&self, id: TrackId) -> bool {
        let sounding = self
            .active
            .iter()
            .find(|active| active.role == Role::Current)
            .map(|active| &active.track);
        let successor = self
            .active
            .iter()
            .find(|active| active.item == id)
            .map(|active| &active.track)
            .or_else(|| {
                self.active
                    .parked_iter()
                    .find(|parked| parked.item == id)
                    .map(|parked| &parked.track)
            });
        sounding
            .into_iter()
            .chain(successor)
            .any(Track::holds_tempo_custody)
    }

    fn hold_refused_seat(&mut self, id: TrackId, standing: Option<Target>) {
        if standing.is_some_and(|target| target.to == id) {
            return;
        }
        if let Some(index) = self.incoming_index(id)
            && let Some(active) = self.active.get_mut(index)
        {
            active.role = Role::Preloaded;
        }
    }

    fn holds_a_track(&self, id: TrackId) -> bool {
        self.active.iter().any(|active| active.item == id)
            || self.active.parked_iter().any(|parked| parked.item == id)
    }

    fn holds_on_deck(&self, id: TrackId) -> bool {
        self.active
            .position(|active| {
                active.item == id && matches!(active.role, Role::Preloaded | Role::Incoming)
            })
            .is_some()
    }

    fn refuse_exact_under_custody(&mut self, id: TrackId) -> Result<(), PlayError> {
        if self.exact_custody_stands(id) || self.arbitrate_exact_custody(id) {
            return Err(PlayError::NotReady);
        }
        Ok(())
    }

    pub(super) fn release_idle_preloads(
        &mut self,
        keep: TrackId,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        for index in self.active.indices(idle_preload(keep)) {
            let item = self.active.get(index).ok_or(PlayError::NoActiveSlot)?.item;
            self.release_track(index, out)?;
            self.tracks.set_status(item, TrackStatus::Consumed);
        }
        self.reap_released();
        Ok(())
    }

    fn check_retarget(&mut self, request: TransitionRequest) -> Result<(), PlayError> {
        if matches!(request.at, When::At(_)) {
            if self.target.is_some_and(|target| target.material.is_some()) {
                return Err(PlayError::NotReady);
            }
            self.refuse_exact_under_custody(request.id)
        } else if request.playing {
            self.check_material_play(request.at)
        } else {
            Ok(())
        }
    }

    /// Rewrites the armed transition a request names again. An exact entry is
    /// admitted before the rewrite replaces anything: its refusal, or an entry
    /// that cannot proceed now, restores the transition as it stood. Replacing
    /// a pending manual handover at its own frame withdraws that handover
    /// first and leaves it pending until the stale receipt.
    pub(super) fn retarget_request(
        &mut self,
        request: TransitionRequest,
        settings: CrossfadeSettings,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let TransitionRequest { at, id, reason, .. } = request;
        let standing = self.target;
        let withdrawn = self
            .pending_handover
            .is_some_and(|pending| pending.item == id);
        self.check_retarget(request)?;
        let replace_pending_manual =
            matches!(at, When::At(frame) if self.same_frame_pending_manual(id, frame));
        let withdrew = self.target.is_some_and(|target| target.auto)
            || replace_pending_manual
            || reason == AdvanceReason::RemovedCurrent && withdrawn;
        if withdrew {
            self.withdraw_transition(out)?;
        }
        self.apply_retarget_target(request, settings)?;
        let load = self
            .incoming_index(id)
            .and_then(|index| self.active.get(index))
            .and_then(|active| active.load)
            .map(LoadState::seq);
        if matches!(at, When::At(_)) && !withdrawn {
            return self.enter_exact_retarget(standing, id, withdrew, out);
        }
        let sent = self.enter_armed(out)?;
        if withdrew {
            self.record_retarget_supersession(
                standing,
                id,
                sent.is_some() || replace_pending_manual,
            );
        }
        Ok(sent.or(load))
    }

    fn apply_retarget_target(
        &mut self,
        request: TransitionRequest,
        settings: CrossfadeSettings,
    ) -> Result<(), QueueError> {
        let TransitionRequest {
            at,
            transition,
            reason,
            playing,
            ..
        } = request;
        let target = self.target.as_mut().ok_or(PlayError::NotReady)?;
        if target.auto {
            target.auto = false;
            target.bound = self
                .clock
                .map(|(now, delivery)| TargetBound::Flexible(Bound::AtOrAfter(now + delivery)));
        }
        if let When::At(frame) = at {
            target.bound = Some(TargetBound::At(frame));
        }
        target.set_playing(playing);
        target.settings = settings;
        target.transition = transition;
        target.reason = reason;
        target.material = target
            .material
            .or_else(|| MaterialEntry::for_reason(reason));
        Ok(())
    }

    fn enter_exact_retarget(
        &mut self,
        standing: Option<Target>,
        id: TrackId,
        withdrew: bool,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let refused = match self.enter_armed(out) {
            Ok(Some(sent)) => {
                if withdrew && let Some(replaced) = standing {
                    self.deck.superseded_transition = Some((replaced.to, id));
                }
                return Ok(Some(sent));
            }
            Ok(None) => PlayError::NotReady,
            Err(error) => error,
        };
        if self.target.is_some() {
            self.target = standing;
        }
        Err(refused.into())
    }

    fn record_retarget_supersession(
        &mut self,
        standing: Option<Target>,
        id: TrackId,
        immediate: bool,
    ) {
        let Some(replaced) = standing else {
            return;
        };
        if immediate || self.pending_handover.is_none() {
            self.deck.pending_supersession = None;
            self.deck.superseded_transition = Some((replaced.to, id));
        } else if let Some(pending) = self.pending_handover {
            self.deck.pending_supersession = Some((pending.seq, replaced.to, id));
        }
    }

    fn retire_replaced_by_exact(
        &mut self,
        standing: Option<Target>,
        id: TrackId,
        auto: bool,
        out: &mut Outbox<'_>,
    ) -> Result<(), QueueError> {
        if let Some(replaced) = standing {
            self.deck.superseded_transition = Some((replaced.to, id));
            self.retire_replaced(replaced, out)?;
        }
        if auto {
            self.reap_released();
        } else {
            self.release_idle_preloads(id, out)?;
        }
        Ok(())
    }
}
