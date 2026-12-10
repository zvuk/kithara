use kithara_bufpool::HasPool;
use kithara_command::{Seq, When};
use kithara_events::TrackId;
use kithara_play::{
    Bound, CrossfadeSettings, Outbox, OutputSnapshot, PlayError, Player, TrackCommand, TrackFactory,
};

use super::{
    super::{
        Queue,
        slots::{LoadState, Parked, Role},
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
    /// Rewrites the armed transition a request names again. An exact entry is
    /// admitted before the rewrite replaces anything: its refusal, or an entry
    /// that cannot proceed now, restores the transition as it stood.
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
        let withdrawn = self.pending_handover.is_some();
        if self.target.is_some_and(|target| target.auto) {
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

    /// Admits an exact entry before its request replaces anything: its refusal
    /// leaves the armed transition, the idle preloads and the records as they
    /// stood. A successor that already holds the deck enters where it stands;
    /// one off the deck is seated for the attempt and returns to it refused.
    pub(super) fn enter_exact(
        &mut self,
        target: Target,
        auto: bool,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let standing = self.target;
        if self.holds_on_deck(target.to) {
            return self.enter_held_exact(target, standing, auto, out);
        }
        self.enter_seated_exact(target, standing, auto, output, out)
    }

    /// Whether `id` already holds the deck as a transition target.
    fn holds_on_deck(&self, id: TrackId) -> bool {
        self.active
            .position(|active| {
                active.item == id && matches!(active.role, Role::Preloaded | Role::Incoming)
            })
            .is_some()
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
    /// seated; a refusal returns it to the parked entries.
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
                if !self.tracks.restore_source(id) {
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
                // The refused successor returns off the deck, as a refused seat
                // does; the armed transition and the records stand as they did.
                self.target = standing;
                if let Some(index) = self.incoming_index(id) {
                    self.return_seated_refusal(index, out);
                }
                Err(error.into())
            }
        }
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
        if !auto {
            self.release_idle_preloads(id, out)?;
        }
        Ok(())
    }

    /// Returns the successor a refused exact entry seated to the parked
    /// entries, as a refused seat does.
    fn return_seated_refusal(&mut self, index: usize, out: &mut Outbox<'_>) {
        let mut active = self.active.remove(index);
        if let Err(release) = active.track.apply(TrackCommand::Release, out) {
            tracing::warn!(%release, "a refused exact entry waits to release its seat");
        }
        self.active.park(Parked {
            item: active.item,
            track: active.track,
            load: active.load,
        });
    }
}
