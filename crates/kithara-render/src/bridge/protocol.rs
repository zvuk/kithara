use std::fmt;

use kithara_audio::TrackFailureKind;
use kithara_command::{Batch, Protocol, Seq, Target, When};
use kithara_derive::Ranged;
use kithara_effects::{FxParamChange, GainDb, eq::EqLayout};
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_signal::{FrameCount, SegmentId, SessionFrame};

use super::{
    DeckMixSettingsChange, DeckParameter, DeckProgram, SlotBinding, SlotGainProgram, SlotMark,
};
use crate::{CrossfadeEnvelope, PcmPacket, PcmReceiver, rt::SourceSwap};

/// Seconds of the linear material-cut fade.
pub const MATERIAL_CUT_SECONDS: f32 = 0.004;

/// Linear envelope used for material cuts.
pub const MATERIAL_CUT: crate::CrossfadeSettings = crate::CrossfadeSettings {
    duration: crate::CrossfadeLength::Seconds(MATERIAL_CUT_SECONDS),
    curve: crate::CrossfadeCurve::Linear,
    depth: 0.0,
    position: 0.5,
};

/// One scoped deck's commands, clock and verdicts.
#[derive(Debug)]
pub enum DeckProtocol {}

/// The incarnation of a deck's active source; it advances at each swap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceGeneration(u64);

impl SourceGeneration {
    /// The generation of a deck that never replaced its source.
    pub const INITIAL: Self = Self(0);

    /// The generation number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The next generation, or `None` at the counter's end.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }

    /// Admits a batch by the generation of the active source. A swap stands
    /// alone and names the active generation. Any other source command MUST
    /// carry the active guard, except before the deck's first swap.
    pub(crate) fn validate(self, commands: &[DeckPart]) -> Result<(), DeckRefusal> {
        if swaps_source(commands) {
            let [DeckPart::SwapSource { expected, next, .. }] = commands else {
                return Err(DeckRefusal::InvalidSource);
            };
            if *expected != self {
                return Err(DeckRefusal::StaleGeneration);
            }
            if next.get() != self.get().saturating_add(1) {
                return Err(DeckRefusal::InvalidSource);
            }
            return Ok(());
        }
        match source_guard(commands) {
            Some(guard) if guard != self => Err(DeckRefusal::StaleGeneration),
            None if self != Self::INITIAL && commands.iter().any(DeckPart::source_bound) => {
                Err(DeckRefusal::StaleGeneration)
            }
            _ => Ok(()),
        }
    }
}

impl Protocol for DeckProtocol {
    type Applied = ();
    type Clock = SessionFrame;
    type Command = DeckPart;
    type Refusal = DeckRefusal;
    type Target = Slot;

    fn projection_when(dispatch: When<SessionFrame>, commands: &[DeckPart]) -> When<SessionFrame> {
        match commands.first() {
            Some(DeckPart::MaterialCut { entry, .. }) => When::At(*entry).max(dispatch),
            _ => dispatch,
        }
    }

    fn frames_since(at: SessionFrame, start: SessionFrame) -> Option<u64> {
        at.frames_since(start)
    }

    /// A later batch replaces an earlier one when it starts all the same slots
    /// and its basis omits the earlier batch on them.
    /// A partial overlap leaves the earlier batch in place.
    /// Batches apply or retire whole, so partial replacement would drop uncovered starts.
    /// Gain, fade, clock, and effects do not replace a batch.
    fn replaces(
        (later_seq, _, later): (Seq, When<SessionFrame>, &Batch<Self>),
        (earlier_seq, _, earlier): (Seq, When<SessionFrame>, &Batch<Self>),
    ) -> bool {
        if later_seq <= earlier_seq
            || source_guard(&later.commands) != source_guard(&earlier.commands)
            || swaps_source(&later.commands)
            || swaps_source(&earlier.commands)
        {
            return false;
        }
        let mut saw_start = false;
        for slot in start_slots(&earlier.commands) {
            saw_start = true;
            let covered = start_slots(&later.commands).any(|later_slot| later_slot == slot)
                && !later
                    .basis
                    .iter()
                    .any(|&(target, expected)| target == slot && expected == Some(earlier_seq));
            if !covered {
                return false;
            }
        }
        saw_start
    }
}

fn source_guard(commands: &[DeckPart]) -> Option<SourceGeneration> {
    commands.iter().find_map(|part| match part {
        DeckPart::SourceGuard(generation) => Some(*generation),
        _ => None,
    })
}

fn swaps_source(commands: &[DeckPart]) -> bool {
    commands
        .iter()
        .any(|part| matches!(part, DeckPart::SwapSource { .. }))
}

fn start_slots(commands: &[DeckPart]) -> impl Iterator<Item = Slot> + '_ {
    commands.iter().filter_map(|part| match part {
        DeckPart::Start { slot, .. } => Some(*slot),
        _ => None,
    })
}

/// A slot assigned by the deck owner.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Slot(u16);

impl Slot {
    #[must_use]
    pub const fn new(index: u16) -> Self {
        Self(index)
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl Target for Slot {
    fn index(self) -> usize {
        usize::from(self.0)
    }
}

/// A whole-batch refusal, before any part changes the deck.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeckRefusal {
    /// A musical envelope has no accepted beat law on its start frame.
    CrossfadeClock,
    Occupied {
        slot: Slot,
    },
    Empty {
        slot: Slot,
    },
    Outdated {
        slot: Slot,
    },
    Deferral,
    /// The timed batch cannot continue this source.
    SourceContinuation {
        slot: Slot,
    },
    /// The staged source does not cover the sounding media coordinate.
    SourceRange {
        slot: Slot,
    },
    /// Retained PCM does not support the sounding track's advance across the cut.
    SourceMotion {
        slot: Slot,
    },
    AxisRestarted,
    /// A part names an FX unit the deck was not built with.
    MissingFxUnit {
        unit: usize,
    },
    EqLayoutCapacity,
    ParameterOutdated {
        parameter: DeckParameter,
    },
    ParameterUnavailable {
        parameter: DeckParameter,
    },
    ProgramClock {
        parameter: DeckParameter,
    },
    /// The batch names a source generation the deck left behind.
    StaleGeneration,
    /// The source or its slot state does not fit this deck.
    InvalidSource,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fade {
    Declick,
    Crossfade(CrossfadeEnvelope),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FadeDir {
    In,
    Out,
}

/// Which clock a track keeps through a PCM dropout.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TrackClock {
    /// The track resumes on the frame it stopped on.
    #[default]
    Media,
    /// The track drops the frames the dropout missed and resumes where the
    /// session stands.
    Session,
}

/// Parts are applied in order after validation against the whole batch.
pub enum DeckPart {
    /// Fades the outgoing slot to silence in 4 ms, then applies the rest of the batch.
    MaterialCut {
        from: Slot,
        entry: SessionFrame,
    },
    Attach {
        slot: Slot,
        item_id: TrackId,
        pcm: Box<PcmReceiver>,
        segment: SegmentId,
    },
    Detach {
        slot: Slot,
    },
    Start {
        slot: Slot,
        fade: Fade,
    },
    Stop {
        slot: Slot,
        fade: Fade,
    },
    Adopt {
        slot: Slot,
        segment: SegmentId,
    },
    Fade {
        slot: Slot,
        envelope: CrossfadeEnvelope,
        dir: FadeDir,
    },
    /// Seats the receiver stopped, whether the slot is empty or occupied.
    Replace {
        slot: Slot,
        item_id: TrackId,
        pcm: Box<PcmReceiver>,
        segment: SegmentId,
    },
    Chain {
        from: Slot,
        to: Slot,
    },
    /// Aligns an equivalent source to the sounding one before the batch starts it.
    ContinueSource {
        from: Slot,
        to: Slot,
        window: FrameCount,
    },
    /// Sets the clock of the track seated in `slot`; an empty slot ignores it.
    Clock {
        slot: Slot,
        clock: TrackClock,
    },
    Mix(DeckMixSettingsChange),
    /// Enables or disables this deck's post-fader peak measurement.
    OutputMeter(bool),
    Eq(DeckEqChange),
    Fx(DeckFxChange),
    Program {
        epoch: kithara_signal::SessionEpoch,
        authority: Option<Seq>,
        program: DeckProgram,
    },
    GainProgram {
        slot: Slot,
        binding: SlotBinding,
        authority: Option<Seq>,
        program: SlotGainProgram,
    },
    /// Fences the batch to the generation of the active source.
    SourceGuard(SourceGeneration),
    /// Replaces the active source and its slot state at the batch frame.
    SwapSource {
        expected: SourceGeneration,
        next: SourceGeneration,
        prepared: Box<SourceSwap>,
    },
    Returned(Returned),
}

/// Owning values travel back in their receipt, never dropped by the mixer.
pub enum Returned {
    Program(DeckProgram),
    GainProgram {
        slot: Slot,
        binding: SlotBinding,
        program: SlotGainProgram,
    },
    Pcm {
        slot: Slot,
        pcm: Box<PcmReceiver>,
        packet: Option<PcmPacket>,
    },
    Eq(Box<EqLayout>),
    /// The displaced source and slot state of an applied swap.
    Source(Box<SourceSwap>),
    SourceContinued {
        to: Slot,
        mark: SlotMark,
        media_origin: Duration,
    },
    Stopped {
        slot: Slot,
        resume: Option<SlotMark>,
    },
}

#[derive(Debug)]
pub enum DeckEqChange {
    Gain {
        band: usize,
        layout: super::LayoutRevision,
        gain: GainDb,
    },
    Kill {
        band: usize,
        layout: super::LayoutRevision,
        on: bool,
    },
    Layout(Box<EqLayout>),
    Reset,
}

/// An FX unit's route. A positive value opens its INSERT at that wet mix.
/// Zero or a negative value closes it.
#[derive(Clone, Copy, Debug, PartialEq, Ranged)]
#[ranged(min = -1.0, max = 1.0, default = 0.0)]
pub struct RouteKnob(f32);

/// A change to one FX unit on this deck. Other decks keep their settings.
#[derive(Clone, Copy, Debug)]
pub enum DeckFxChange {
    /// Set one continuous effect parameter in its native range.
    Param { unit: usize, change: FxParamChange },
    /// Moves `unit` to `value` over a short linear transition that keeps effect history.
    /// Updates its INSERT gate or mix and its post-fader SEND level.
    Route { unit: usize, value: RouteKnob },
}

impl DeckFxChange {
    #[must_use]
    pub const fn unit(&self) -> usize {
        match self {
            Self::Param { unit, .. } | Self::Route { unit, .. } => *unit,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeckEvent {
    Ended {
        slot: Slot,
        at: SessionFrame,
    },
    Failed {
        slot: Slot,
        at: SessionFrame,
        fault: PlaybackFault,
    },
    Faded {
        slot: Slot,
        at: SessionFrame,
    },
    UnderrunStarted {
        slot: Slot,
        item: TrackId,
        at: SessionFrame,
        position: Option<Duration>,
    },
    UnderrunEnded {
        slot: Slot,
        item: TrackId,
        at: SessionFrame,
        position: Option<Duration>,
        frames: u32,
        recovered: bool,
    },
}

impl DeckPart {
    /// Whether this part changes the slots of the active source.
    #[must_use]
    pub const fn source_bound(&self) -> bool {
        matches!(
            self,
            Self::Attach { .. }
                | Self::Detach { .. }
                | Self::Start { .. }
                | Self::Stop { .. }
                | Self::Adopt { .. }
                | Self::Fade { .. }
                | Self::Replace { .. }
                | Self::Chain { .. }
                | Self::MaterialCut { .. }
                | Self::ContinueSource { .. }
                | Self::Clock { .. }
                | Self::GainProgram { .. }
        )
    }
}

impl fmt::Debug for DeckPart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Attach {
                slot,
                item_id,
                pcm,
                segment,
            }
            | Self::Replace {
                slot,
                item_id,
                pcm,
                segment,
            } => formatter
                .debug_struct(if matches!(self, Self::Attach { .. }) {
                    "Attach"
                } else {
                    "Replace"
                })
                .field("slot", slot)
                .field("item_id", item_id)
                .field("pcm", pcm)
                .field("segment", segment)
                .finish(),
            Self::Detach { slot } => formatter
                .debug_struct("Detach")
                .field("slot", slot)
                .finish(),
            Self::Start { slot, fade } | Self::Stop { slot, fade } => formatter
                .debug_struct(if matches!(self, Self::Start { .. }) {
                    "Start"
                } else {
                    "Stop"
                })
                .field("slot", slot)
                .field("fade", fade)
                .finish(),
            Self::Adopt { slot, segment } => formatter
                .debug_struct("Adopt")
                .field("slot", slot)
                .field("segment", segment)
                .finish(),
            Self::Fade {
                slot,
                envelope,
                dir,
            } => formatter
                .debug_struct("Fade")
                .field("slot", slot)
                .field("envelope", envelope)
                .field("dir", dir)
                .finish(),
            Self::MaterialCut { from, entry } => formatter
                .debug_struct("MaterialCut")
                .field("from", from)
                .field("entry", entry)
                .finish(),
            Self::Chain { from, to } => formatter
                .debug_struct("Chain")
                .field("from", from)
                .field("to", to)
                .finish(),
            Self::ContinueSource { from, to, window } => formatter
                .debug_struct("ContinueSource")
                .field("from", from)
                .field("to", to)
                .field("window", window)
                .finish(),
            Self::Clock { slot, clock } => formatter
                .debug_struct("Clock")
                .field("slot", slot)
                .field("clock", clock)
                .finish(),
            Self::Mix(change) => formatter.debug_tuple("Mix").field(change).finish(),
            Self::OutputMeter(enabled) => {
                formatter.debug_tuple("OutputMeter").field(enabled).finish()
            }
            Self::Eq(change) => formatter.debug_tuple("Eq").field(change).finish(),
            Self::Fx(change) => formatter.debug_tuple("Fx").field(change).finish(),
            Self::Program {
                epoch,
                authority,
                program,
            } => formatter
                .debug_struct("Program")
                .field("epoch", epoch)
                .field("authority", authority)
                .field("program", program)
                .finish(),
            Self::GainProgram {
                slot,
                binding,
                authority,
                program,
            } => formatter
                .debug_struct("GainProgram")
                .field("slot", slot)
                .field("binding", binding)
                .field("authority", authority)
                .field("program", program)
                .finish(),
            Self::SourceGuard(generation) => formatter
                .debug_tuple("SourceGuard")
                .field(generation)
                .finish(),
            Self::SwapSource { expected, next, .. } => formatter
                .debug_struct("SwapSource")
                .field("expected", expected)
                .field("next", next)
                .finish(),
            Self::Returned(returned) => formatter.debug_tuple("Returned").field(returned).finish(),
        }
    }
}

impl fmt::Debug for Returned {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pcm { slot, pcm, packet } => formatter
                .debug_struct("Pcm")
                .field("slot", slot)
                .field("pcm", pcm)
                .field("held_packet", &packet.is_some())
                .finish(),
            Self::Eq(_) => formatter.write_str("Eq"),
            Self::Source(_) => formatter.write_str("Source"),
            Self::SourceContinued {
                to,
                mark,
                media_origin,
            } => formatter
                .debug_struct("SourceContinued")
                .field("to", to)
                .field("mark", mark)
                .field("media_origin", media_origin)
                .finish(),
            Self::GainProgram {
                slot,
                binding,
                program,
            } => formatter
                .debug_struct("GainProgram")
                .field("slot", slot)
                .field("binding", binding)
                .field("program", program)
                .finish(),
            Self::Program(program) => formatter.debug_tuple("Program").field(program).finish(),
            Self::Stopped { slot, resume } => formatter
                .debug_struct("Stopped")
                .field("slot", slot)
                .field("resume", resume)
                .finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SlotState {
    #[default]
    Empty,
    Stopped,
    Playing,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackFault {
    Source(TrackFailureKind),
    OutputRateMismatch,
    OutputRangeUnavailable,
}

impl fmt::Display for PlaybackFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(failure) => write!(formatter, "{failure}"),
            Self::OutputRateMismatch => formatter.write_str("output sample-rate mismatch"),
            Self::OutputRangeUnavailable => {
                formatter.write_str("render context has no output range")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use kithara_command::{Batch, ChannelConfig, Outcome, Rejection, When, channel};
    use kithara_signal::SessionFrame;
    use kithara_test_utils::kithara;

    use super::{DeckPart, DeckProtocol, Fade, Slot};

    fn start(slot: Slot) -> DeckPart {
        DeckPart::Start {
            slot,
            fade: Fade::Declick,
        }
    }

    fn batch(
        commands: Vec<DeckPart>,
        basis: Vec<(Slot, Option<kithara_command::Seq>)>,
    ) -> Batch<DeckProtocol> {
        Batch { basis, commands }
    }

    #[kithara::test]
    fn a_multi_slot_start_replaces_each_earlier_slot_start() {
        let (mut sender, mut inbox) = channel::<DeckProtocol>(
            ChannelConfig::builder()
                .capacity(NonZeroUsize::new(4).expect("capacity"))
                .targets(2)
                .build(),
        );
        let slot_a = Slot::new(0);
        let slot_b = Slot::new(1);
        let earlier_a = sender
            .send(
                When::At(SessionFrame::new(100)),
                batch(vec![start(slot_a)], vec![(slot_a, None)]),
            )
            .expect("room");
        let earlier_b = sender
            .send(
                When::At(SessionFrame::new(100)),
                batch(vec![start(slot_b)], vec![(slot_b, None)]),
            )
            .expect("room");
        let replacement = sender
            .send(
                When::At(SessionFrame::new(200)),
                batch(
                    vec![start(slot_a), start(slot_b)],
                    vec![(slot_a, None), (slot_b, None)],
                ),
            )
            .expect("room");
        inbox.drain();
        assert!(inbox.next_due(SessionFrame::new(100), 1).is_none());
        assert!(inbox.next_due(SessionFrame::new(100), 1).is_none());
        let due = inbox
            .next_due(SessionFrame::new(200), 1)
            .expect("both slots start together");
        assert_eq!(due.seq(), replacement);
        due.apply(());
        let answered: Vec<_> = sender
            .receipts()
            .map(|receipt| {
                (
                    receipt.seq(),
                    matches!(receipt.outcome(), Outcome::Rejected(Rejection::Stale)),
                )
            })
            .collect();
        assert!(answered.contains(&(earlier_a, true)));
        assert!(answered.contains(&(earlier_b, true)));
    }

    #[kithara::test]
    fn a_single_slot_start_does_not_retire_a_mixed_start_batch() {
        let (mut sender, mut inbox) = channel::<DeckProtocol>(
            ChannelConfig::builder()
                .capacity(NonZeroUsize::new(4).expect("capacity"))
                .targets(2)
                .build(),
        );
        let slot_a = Slot::new(0);
        let slot_b = Slot::new(1);
        let mixed = sender
            .send(
                When::At(SessionFrame::new(100)),
                batch(
                    vec![start(slot_a), start(slot_b)],
                    vec![(slot_a, None), (slot_b, None)],
                ),
            )
            .expect("room");
        let later = sender
            .send(
                When::At(SessionFrame::new(200)),
                batch(vec![start(slot_a)], vec![(slot_a, None)]),
            )
            .expect("room");
        inbox.drain();
        let due = inbox
            .next_due(SessionFrame::new(100), 1)
            .expect("the mixed batch stays whole");
        assert_eq!(due.seq(), mixed);
        due.apply(());
        assert!(
            inbox.next_due(SessionFrame::new(200), 1).is_none(),
            "the single-slot follow-up is stale once the mixed batch has applied"
        );
        let stale = sender.receipts().any(|receipt| {
            receipt.seq() == later
                && matches!(receipt.outcome(), Outcome::Rejected(Rejection::Stale))
        });
        assert!(
            stale,
            "the uncovered slot is not dropped out of the mixed batch"
        );
    }
}
