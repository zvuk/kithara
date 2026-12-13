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
        types::{Target, TargetBound},
    },
    request::{TransitionRequest, idle_preload},
};
use crate::{QueueError, TrackStatus};

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    /// Arbitrates the same participants against the entry: an unpublished
    /// candidate yields to it and can no longer publish behind it, and a
    /// publication that won in between stands.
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
    /// before it changes anything, and an unpublished candidate yields to it. A
    /// successor that already holds the deck enters where it stands; one off
    /// the deck is seated for the attempt and keeps its seat and its media when
    /// the entry is refused.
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

    /// Admits an exact entry a successor already on the deck can take, then
    /// retires what the admitted entry replaced.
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

    /// Admits an exact entry a successor off the deck can take only once it is
    /// seated; a refusal keeps its seat and its media.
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

    /// Whether the sounding track or the successor already holds a published
    /// tempo child its lane has not answered.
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

    /// The successor a refused exact entry seated keeps its seat and its media:
    /// it waits as an idle preload unless the armed transition still names it.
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

    /// Whether the queue still holds a track for `id`, on the deck or off it.
    fn holds_a_track(&self, id: TrackId) -> bool {
        self.active.iter().any(|active| active.item == id)
            || self.active.parked_iter().any(|parked| parked.item == id)
    }

    /// Whether `id` already holds the deck as a transition target.
    fn holds_on_deck(&self, id: TrackId) -> bool {
        self.active
            .position(|active| {
                active.item == id && matches!(active.role, Role::Preloaded | Role::Incoming)
            })
            .is_some()
    }

    /// Refuses an exact entry against the sounding track's and the successor's
    /// tempo custody before the entry changes anything: a custody that already
    /// stands refuses it and leaves everything as it is, and a candidate that
    /// could still publish behind that reading is arbitrated — it yields to the
    /// entry, or its publication won in between and refuses it.
    fn refuse_exact_under_custody(&mut self, id: TrackId) -> Result<(), PlayError> {
        if self.exact_custody_stands(id) || self.arbitrate_exact_custody(id) {
            return Err(PlayError::NotReady);
        }
        Ok(())
    }

    /// Releases the tracks loaded ahead of `keep` and waiting outside a
    /// transition to it.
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
        let TransitionRequest {
            at,
            id,
            transition,
            reason,
            playing,
            ..
        } = request;
        let standing = self.target;
        let withdrawn = self
            .pending_handover
            .is_some_and(|pending| pending.item == id);
        if matches!(at, When::At(_)) {
            self.refuse_exact_under_custody(id)?;
        }
        let replace_pending_manual =
            matches!(at, When::At(frame) if self.same_frame_pending_manual(id, frame));
        if self.target.is_some_and(|target| target.auto) || replace_pending_manual {
            self.withdraw_transition(out)?;
        }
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
        let load = self
            .incoming_index(id)
            .and_then(|index| self.active.get(index))
            .and_then(|active| active.load)
            .map(LoadState::seq);
        if matches!(at, When::At(_)) && !withdrawn {
            let refused = match self.enter_armed(out) {
                Ok(Some(sent)) => return Ok(Some(sent)),
                Ok(None) => PlayError::NotReady,
                Err(error) => error,
            };
            if self.target.is_some() {
                self.target = standing;
            }
            return Err(refused.into());
        }
        self.enter_armed(out)
            .map(|sent| sent.or(load))
            .map_err(Into::into)
    }

    /// Retires what an admitted exact entry replaced: the transition armed
    /// before it and the preloads it does not use.
    fn retire_replaced_by_exact(
        &mut self,
        standing: Option<Target>,
        id: TrackId,
        auto: bool,
        out: &mut Outbox<'_>,
    ) -> Result<(), QueueError> {
        if let Some(replaced) = standing {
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
