use std::fmt;

use kithara_audio::TrackFailureKind;
use kithara_command::{Protocol, Seq, Target};
use kithara_derive::Ranged;
use kithara_effects::{DeckEffect, FxParamChange, GainDb, eq::EqLayout};
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_signal::{FrameCount, SegmentId, SessionFrame};

use super::{
    DeckMixSettingsChange, DeckParameter, DeckProgram, SlotBinding, SlotGainProgram, SlotMark,
};
use crate::{CrossfadeSettings, PcmPacket, PcmReceiver};

/// One scoped deck's commands, clock and verdicts.
#[derive(Debug)]
pub enum DeckProtocol {}

impl Protocol for DeckProtocol {
    type Applied = ();
    type Clock = SessionFrame;
    type Command = DeckPart;
    type Refusal = DeckRefusal;
    type Target = Slot;

    fn frames_since(at: SessionFrame, start: SessionFrame) -> Option<u64> {
        at.frames_since(start)
    }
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
    /// A part changes a parameter the effect in `unit` does not have or cannot
    /// take.
    RefusedFxParam {
        unit: usize,
    },
    EqLayoutCapacity,
    /// An installed effect declares more parameters than the deck has program
    /// room for in each unit.
    FxParamCapacity {
        unit: usize,
    },
    ParameterOutdated {
        parameter: DeckParameter,
    },
    ParameterUnavailable {
        parameter: DeckParameter,
    },
    ProgramClock {
        parameter: DeckParameter,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fade {
    Declick,
    Crossfade(CrossfadeSettings),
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
        settings: CrossfadeSettings,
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
    Returned(Returned),
}

/// Owning values travel back in their receipt, never dropped by the mixer.
pub enum Returned {
    Program(DeckProgram),
    Pcm {
        slot: Slot,
        pcm: Box<PcmReceiver>,
        /// Keeps a popped packet owned when the reverse ring is full.
        packet: Option<PcmPacket>,
    },
    Eq(Box<EqLayout>),
    SourceContinued {
        to: Slot,
        mark: SlotMark,
        media_origin: Duration,
    },
    Stopped {
        slot: Slot,
        resume: Option<SlotMark>,
    },
    /// The effect an install or clear took out of `unit`.
    Fx {
        unit: usize,
        effect: Box<dyn DeckEffect>,
    },
}

#[derive(Debug)]
pub enum DeckEqChange {
    Gain {
        band: usize,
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

/// An FX unit's dry/wet: `0.0` sounds its input alone, `1.0` its effect's wet
/// signal alone.
#[derive(Clone, Copy, Debug, PartialEq, Ranged)]
#[ranged(min = 0.0, max = 1.0)]
pub struct FxMix(f32);

/// A change of one of the deck's FX units, which run in series after its
/// equaliser.
#[derive(Debug)]
pub enum DeckFxChange {
    /// Puts `effect` in `unit`, returning the effect it held.
    Install {
        unit: usize,
        effect: Box<dyn DeckEffect>,
    },
    /// Empties `unit`, returning the effect it held.
    Clear { unit: usize },
    /// Switches `unit` on, its effect reset, or off to pass its input.
    Power { unit: usize, on: bool },
    /// Ramps the dry/wet of `unit` to `value`.
    Mix { unit: usize, value: FxMix },
    /// Changes a parameter of the effect in `unit`, checked against the effect
    /// it holds when the batch arrives.
    Param { unit: usize, change: FxParamChange },
}

impl DeckFxChange {
    #[must_use]
    pub const fn unit(&self) -> usize {
        match self {
            Self::Install { unit, .. }
            | Self::Clear { unit }
            | Self::Power { unit, .. }
            | Self::Mix { unit, .. }
            | Self::Param { unit, .. } => *unit,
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
                settings,
                dir,
            } => formatter
                .debug_struct("Fade")
                .field("slot", slot)
                .field("settings", settings)
                .field("dir", dir)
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
            Self::Program(program) => formatter.debug_tuple("Program").field(program).finish(),
            Self::Stopped { slot, resume } => formatter
                .debug_struct("Stopped")
                .field("slot", slot)
                .field("resume", resume)
                .finish(),
            Self::Fx { unit, .. } => formatter.debug_struct("Fx").field("unit", unit).finish(),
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
