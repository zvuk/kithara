use kithara_command::{LevelInbox, Seq, Target};
use kithara_signal::{SegmentId, SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;
use kithara_warp::RenderContext;

use super::super::track::{CutPrefix, PlayerTrack};
use crate::{
    CrossfadeEnvelope,
    bridge::{DeckPart, DeckProtocol, DeckRefusal, Fade, Returned, Slot, SlotMark, SlotState},
    rt::processor::Deck,
};

#[derive(Clone, Copy)]
pub(crate) enum RenderClock<'ctx, 'spans> {
    Live(Option<&'ctx RenderContext<'spans>>),
    Prepared,
}

impl RenderClock<'_, '_> {
    pub(super) const fn is_valid(self) -> bool {
        match self {
            Self::Live(context) => context.is_some(),
            Self::Prepared => true,
        }
    }

    pub(super) fn musical_anchor(
        self,
        commands: &[DeckPart],
        at: SessionFrame,
    ) -> Result<Option<SessionAnchor>, DeckRefusal> {
        let Self::Live(context) = self else {
            return Ok(None);
        };
        let mut musical = commands
            .iter()
            .filter_map(part_envelope)
            .filter(|envelope| envelope.beats().is_some())
            .peekable();
        if musical.peek().is_none() {
            return Ok(None);
        }
        let anchor = context
            .and_then(|context| context.anchor_at(at))
            .ok_or(DeckRefusal::CrossfadeClock)?;
        for envelope in musical {
            envelope
                .rebase_at(anchor, at)
                .ok_or(DeckRefusal::CrossfadeClock)?;
        }
        Ok(Some(anchor))
    }

    pub(super) fn rebase_parts(
        anchor: Option<SessionAnchor>,
        commands: &mut [DeckPart],
        at: SessionFrame,
    ) {
        let Some(anchor) = anchor else {
            return;
        };
        for part in commands {
            let (DeckPart::Start {
                fade: Fade::Crossfade(envelope),
                ..
            }
            | DeckPart::Stop {
                fade: Fade::Crossfade(envelope),
                ..
            }
            | DeckPart::Fade { envelope, .. }) = part
            else {
                continue;
            };
            if let Some((rebased, _)) = envelope.rebase_at(anchor, at) {
                *envelope = rebased;
            }
        }
    }
}

fn part_envelope(part: &DeckPart) -> Option<CrossfadeEnvelope> {
    match part {
        DeckPart::Start {
            fade: Fade::Crossfade(envelope),
            ..
        }
        | DeckPart::Stop {
            fade: Fade::Crossfade(envelope),
            ..
        }
        | DeckPart::Fade { envelope, .. } => Some(*envelope),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(in crate::rt) enum EndAction {
    MaterialCut {
        deadline: SessionFrame,
        epoch: Option<SessionEpoch>,
    },
    Chain {
        to: Slot,
    },
    Adopt {
        segment: SegmentId,
    },
    ContinueSource {
        epoch: Option<SessionEpoch>,
        checked: SessionFrame,
        prefix: Option<CutPrefix>,
    },
}

#[derive(Clone, Copy)]
pub(in crate::rt) struct Armed {
    pub(in crate::rt) seq: Seq,
    pub(in crate::rt) action: EndAction,
}

impl Deck {
    pub(super) fn next_ended(&self) -> Option<(usize, Armed)> {
        self.tracks
            .slots()
            .filter_map(|slot| {
                let armed = self.armed[slot.index()]?;
                let on_end = matches!(
                    armed.action,
                    EndAction::Chain { .. } | EndAction::Adopt { .. }
                );
                let ended = on_end && self.tracks.at(slot)?.state() == SlotState::Ended;
                ended.then_some((slot.index(), armed))
            })
            .min_by_key(|(_, armed)| armed.seq)
    }

    pub(in crate::rt) fn release_armed(&mut self, level: &LevelInbox<'_, DeckProtocol>) {
        for (slot, entry) in self.tracks.slots().zip(&mut self.armed) {
            let Some(armed) = entry.filter(|armed| !level.is_parked(armed.seq)) else {
                continue;
            };
            if matches!(armed.action, EndAction::MaterialCut { .. })
                && let Some(track) = self.tracks.at_mut(slot)
            {
                track.recover_material();
            }
            *entry = None;
        }
    }
}

pub(in crate::rt) fn shifted_slot(part: &DeckPart) -> Option<Slot> {
    match part {
        DeckPart::Attach { slot, .. }
        | DeckPart::Detach { slot }
        | DeckPart::Start { slot, .. }
        | DeckPart::Stop { slot, .. }
        | DeckPart::Adopt { slot, .. }
        | DeckPart::Replace { slot, .. } => Some(*slot),
        DeckPart::MaterialCut { .. }
        | DeckPart::Fade { .. }
        | DeckPart::Program { .. }
        | DeckPart::GainProgram { .. }
        | DeckPart::Chain { .. }
        | DeckPart::Clock { .. }
        | DeckPart::Mix(_)
        | DeckPart::OutputMeter(_)
        | DeckPart::Eq(_)
        | DeckPart::Fx(_)
        | DeckPart::ContinueSource { .. }
        | DeckPart::SourceGuard(_)
        | DeckPart::SwapSource { .. }
        | DeckPart::Returned(_) => None,
    }
}

pub(in crate::rt) fn answer_stop(
    commands: &mut [DeckPart],
    slot: Slot,
    resume: Option<SlotMark>,
) -> bool {
    if let Some(part) = commands
        .iter_mut()
        .rev()
        .find(|part| matches!(part, DeckPart::Stop { slot: target, .. } if *target == slot))
    {
        *part = DeckPart::Returned(Returned::Stopped { slot, resume });
    }
    !commands
        .iter()
        .any(|part| matches!(part, DeckPart::Stop { .. }))
}

pub(in crate::rt) fn returned_pcm(slot: Slot, track: PlayerTrack) -> DeckPart {
    let (pcm, packet) = track.into_pcm();
    DeckPart::Returned(Returned::Pcm { slot, pcm, packet })
}
