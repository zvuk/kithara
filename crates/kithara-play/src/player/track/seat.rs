use kithara_command::{Batch, Seq, When};
use kithara_render::bridge::{DeckPart, DeckProtocol, Slot};
use kithara_signal::SessionFrame;
use tracing::warn;

use super::{core::PlayerImpl, state::TrackStatus};
use crate::{Outbox, PlayError};

#[derive(Clone, Copy)]
pub(super) struct Attaching {
    pub(super) seq: Option<Seq>,
    pub(super) caller: Seq,
    pub(super) at: When<SessionFrame>,
    pub(super) replacement: bool,
    pub(super) play: Option<When<SessionFrame>>,
    /// An applied transport descendant determines its status, or preparation failed.
    pub(super) obsolete: bool,
}

/// Where the track stands on the deck.
pub(super) enum Seat {
    /// Off the deck: not loaded, or loaded in the background.
    Unseated,
    /// The slot is named and the deck holds no consumer of this track in it.
    Named(Slot),
    /// The deck batch that puts the consumer in the slot is in flight.
    Attaching {
        slot: Slot,
        attach: Attaching,
        releasing: bool,
    },
    /// The deck holds the consumer since `at`.
    Attached {
        slot: Slot,
        seq: Seq,
        at: SessionFrame,
        releasing: bool,
    },
}

impl Seat {
    pub(super) fn slot(&self) -> Option<Slot> {
        match *self {
            Self::Unseated => None,
            Self::Named(slot) | Self::Attaching { slot, .. } | Self::Attached { slot, .. } => {
                Some(slot)
            }
        }
    }

    pub(super) fn attaching(&self) -> Option<&Attaching> {
        match self {
            Self::Attaching { attach, .. } => Some(attach),
            _ => None,
        }
    }

    pub(super) fn attaching_mut(&mut self) -> Option<&mut Attaching> {
        match self {
            Self::Attaching { attach, .. } => Some(attach),
            _ => None,
        }
    }

    pub(super) fn attached_at(&self) -> Option<SessionFrame> {
        match *self {
            Self::Attached { at, .. } => Some(at),
            _ => None,
        }
    }

    pub(super) fn attachment(&self) -> Option<Seq> {
        match self {
            Self::Attached { seq, .. } => Some(*seq),
            _ => None,
        }
    }

    /// A release asked for while a replacement was in flight: the detach goes
    /// out once the replacement lands.
    pub(super) fn releasing(&self) -> bool {
        matches!(
            self,
            Self::Attaching {
                releasing: true,
                ..
            } | Self::Attached {
                releasing: true,
                ..
            }
        )
    }

    pub(super) fn release_on_landing(&mut self) {
        if let Self::Attaching { releasing, .. } = self {
            *releasing = true;
        }
    }

    /// The attach in flight was applied on `at`.
    pub(super) fn land(&mut self, seq: Seq, at: SessionFrame) {
        if let Self::Attaching {
            slot, releasing, ..
        } = *self
        {
            *self = Self::Attached {
                slot,
                seq,
                at,
                releasing,
            };
        }
    }

    /// The deck let the consumer go; an attach still in flight stays.
    pub(super) fn detached(&mut self) {
        match self {
            Self::Attached { slot, .. } => *self = Self::Named(*slot),
            Self::Attaching { releasing, .. } => *releasing = false,
            Self::Unseated | Self::Named(_) => {}
        }
    }

    /// Nothing of this track is on the deck or on its way there.
    pub(super) fn vacate(&mut self) {
        if let Some(slot) = self.slot() {
            *self = Self::Named(slot);
        }
    }
}

impl PlayerImpl {
    pub(super) fn reject_attachment(
        &mut self,
        batch: &mut Batch<DeckProtocol>,
        out: &mut Outbox<'_>,
    ) -> bool {
        let releasing = self.seat.releasing();
        let attaching = self.seat.attaching().copied();
        let replacement = attaching.is_some_and(|attach| attach.replacement);
        self.seat.vacate();
        let returned = self.restore_attachment(&mut batch.commands);
        // A refused replacement still owns its prepared PCM and pending start.
        if replacement && returned && !releasing && !self.preparation_closed() {
            self.seat = Seat::Unseated;
            if self.play.is_none() {
                self.play = attaching.and_then(|attach| attach.play);
            }
            self.fading_out = false;
            self.playback_commands.clear();
            self.adoptions.clear();
            self.mark = None;
            self.resume = None;
            self.repeat = false;
            self.status = TrackStatus::Loading;
            self.reserved_ready();
            return returned;
        }
        self.loading = None;
        if releasing
            || !matches!(self.status, TrackStatus::Failed { .. })
                && self.preparation_failure().is_none()
        {
            self.status = TrackStatus::Released;
        }
        self.leave_deck();
        if let Err(error) = self.release_lane(out) {
            warn!(%error, "refused attachment waits for lane release room");
        }
        returned
    }

    pub(super) fn seat_at(
        &mut self,
        slot: Slot,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if matches!(at, When::Deferred) {
            return Err(PlayError::Internal(
                "a seat needs a timed deck batch".into(),
            ));
        }
        if self.seat.slot().is_some() {
            return Err(PlayError::Internal("a track is seated once".into()));
        }
        if at == When::Next {
            return self.seat_next(slot, out);
        }
        if !self.segment.ready {
            return Err(PlayError::NotReady);
        }
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        let loading = self.loading.as_mut().ok_or(PlayError::NotReady)?;
        let pcm = loading.opened.take().ok_or(PlayError::NotReady)?;
        let caller = loading.seq;
        let part = DeckPart::Replace {
            slot,
            pcm,
            item_id: self.item,
            segment: self.segment.id,
        };
        let parts = self.seated_with_clock(slot, vec![part]);
        match out.deck_owned(at, parts) {
            Ok(seq) => {
                self.seat = Seat::Attaching {
                    slot,
                    attach: Attaching {
                        seq,
                        caller: seq.unwrap_or(caller),
                        at,
                        replacement: true,
                        play: self.play.take(),
                        obsolete: false,
                    },
                    releasing: false,
                };
                self.promote(out);
                Ok(seq)
            }
            Err((error, parts)) => {
                if let Some(pcm) = parts.into_iter().find_map(|part| match part {
                    DeckPart::Replace {
                        slot: named, pcm, ..
                    } if named == slot => Some(pcm),
                    _ => None,
                }) && let Some(loading) = self.loading.as_mut()
                {
                    loading.opened = Some(pcm);
                } else {
                    return Err(PlayError::Internal(
                        "seat refusal did not return its original PCM".into(),
                    ));
                }
                self.reserved_ready();
                Err(error)
            }
        }
    }

    fn seat_next(&mut self, slot: Slot, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        if self
            .loading
            .as_ref()
            .is_none_or(|loading| loading.opened.is_none())
        {
            self.seat = Seat::Named(slot);
            return Ok(None);
        }
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        self.seat = Seat::Named(slot);
        self.status = TrackStatus::Loading;
        if let Err(error) = self.attach(out) {
            self.seat = Seat::Unseated;
            self.reserved_ready();
            return Err(error);
        }
        self.promote(out);
        Ok(None)
    }
}
