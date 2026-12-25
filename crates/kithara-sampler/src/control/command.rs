use std::{convert::Infallible, ops::Range};

use kithara_command::{Batch, Protocol, Seq, When};
use kithara_signal::{SessionEpoch, SessionFrame};

#[cfg(feature = "dfd")]
use crate::DfdTail;
use crate::{Adsr, Lfo, ModRoute, SampleBacking, VoiceFilter};

/// Monotonic generational identity of one voice minted by
/// [`Control::voice`](crate::Control::voice).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VoiceId(pub(crate) u64);

/// Index of one bank slot below the configured slot capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SlotId(pub usize);

/// Read direction of a voice through its slice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Direction {
    /// From first slice frame towards last.
    #[default]
    Forward,
    /// From last slice frame towards first.
    Reverse,
}

/// Behaviour when a voice reaches `rate == 0.0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ZeroRateMode {
    /// Zero playback rate is refused; playback rates must stay strictly positive.
    #[default]
    Refuse,
    /// Sustain resident PCM with two overlapping windowed grains at zero rate.
    DronePad,
}

/// Parameters of one voice trigger.
#[derive(Clone, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
#[non_exhaustive]
pub struct Start {
    #[field(get, copy, with)]
    adsr: Adsr,
    #[field(get, copy, with)]
    direction: Direction,
    #[field(get, copy, with)]
    lfo: Lfo,
    #[field(get, with, option_set_some)]
    span: Option<Range<usize>>,
    #[field(get, copy)]
    slot: SlotId,
    #[field(get, with)]
    routes: Vec<ModRoute>,
    #[field(get, copy, with)]
    filter: VoiceFilter,
    #[field(get, copy)]
    voice: VoiceId,
    #[field(get, copy, with)]
    zero_rate: ZeroRateMode,
    #[field(get, copy, with)]
    gain: f32,
    #[field(get, copy, with)]
    rate: f64,
}

impl Start {
    /// Forward voice at unit rate, unit gain, gate ADSR, bypassed filter, and no loop.
    #[must_use]
    pub fn new(voice: VoiceId, slot: SlotId) -> Self {
        Self {
            adsr: Adsr::default(),
            direction: Direction::Forward,
            lfo: Lfo::default(),
            span: None,
            slot,
            routes: Vec::new(),
            filter: VoiceFilter::bypass(),
            voice,
            zero_rate: ZeroRateMode::Refuse,
            gain: 1.0,
            rate: 1.0,
        }
    }
}

/// One frame-addressed operation inside an atomic command batch.
#[derive(Debug)]
#[non_exhaustive]
pub enum Command {
    /// Starts a voice: the batch frame plays its first output sample.
    Start(Start),
    /// Transitions a live voice ADSR into release and retains the slot until release finishes.
    Release(VoiceId),
    /// Immediately silences a live voice and frees its slot at the batch frame.
    Stop(VoiceId),
    /// Updates linear gain of a live voice.
    Gain { voice: VoiceId, gain: f32 },
    /// Updates playback rate of a live voice.
    Rate { voice: VoiceId, rate: f64 },
    /// Scrubs sample cursor position (in slice frames) of a live voice.
    Scrub { voice: VoiceId, position: f64 },
    /// Sets or clears loop span (in slice frames) of a live voice.
    Loop {
        voice: VoiceId,
        span: Option<Range<usize>>,
    },
    /// Updates ADSR envelope parameters of a live voice.
    Envelope { voice: VoiceId, adsr: Adsr },
    /// Updates per-voice filter parameters of a live voice.
    Filter { voice: VoiceId, filter: VoiceFilter },
    /// Updates per-voice LFO parameters of a live voice without phase click.
    Lfo { voice: VoiceId, lfo: Lfo },
    /// Replaces modulation routing table of a live voice.
    Modulate {
        voice: VoiceId,
        routes: Vec<ModRoute>,
    },
    /// Attaches a streamed [`DfdTail`] (`PlayWorker` / `PcmReceiver`) to a live or new DFD voice.
    #[cfg(feature = "dfd")]
    AttachTail {
        voice: VoiceId,
        tail: Option<DfdTail>,
    },
    /// Binds `backing` to `slot` and stops active voices on `slot`.
    Bind {
        slot: SlotId,
        backing: Option<SampleBacking>,
    },
    /// Requires the render epoch to match this snapshot.
    Epoch(SessionEpoch),
    /// Cancels an earlier unapplied batch. Submit alone at the next block.
    Cancel(Seq),
}

/// Typed domain refusal for an atomic batch. A refused batch mutates nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Refusal {
    #[error("all voice slots are occupied")]
    Voices,
    #[error("all DFD stream slots are occupied")]
    DfdStreams,
    #[error("all zero-rate DronePad voice slots are occupied")]
    DroneVoices,
    #[error("voice {0:?} is not active")]
    Unknown(VoiceId),
    #[error("slot {0:?} exceeds bank slot capacity")]
    Slot(SlotId),
    #[error("slot {0:?} has no sample backing")]
    Unbound(SlotId),
    #[error("loop span for voice {0:?} is empty or exceeds slice length")]
    Span(VoiceId),
    #[error("playback rate for voice {0:?} is invalid")]
    Rate(VoiceId),
    #[error("gain for voice {0:?} is not finite")]
    Gain(VoiceId),
    #[error("scrub position for voice {0:?} is not finite")]
    Scrub(VoiceId),
    #[error("ADSR envelope for voice {0:?} is invalid")]
    Envelope(VoiceId),
    #[error("filter settings for voice {0:?} are invalid")]
    Filter(VoiceId),
    #[error("LFO settings for voice {0:?} are invalid")]
    Lfo(VoiceId),
    #[error("modulation routes for voice {0:?} exceed configured capacity")]
    ModCapacity(VoiceId),
    #[error("modulation depth for voice {0:?} exceeds bounds")]
    ModRoute(VoiceId),
    #[error("reverse playback on unbuffered DFD backing refused for voice {0:?}")]
    ReverseDfd(VoiceId),
    #[error("voice {0:?} is not backed by an unbuffered DFD slot")]
    NotDfd(VoiceId),
    #[error("DFD tail format or coverage differs from the slot")]
    Tail,
    #[error("operation on voice {0:?} requires resident PCM")]
    Unbuffered(VoiceId),
    #[error("session epoch changed before timed batch frame")]
    Epoch,
}

/// `kithara-command` protocol executed by [`Sampler`](crate::Sampler).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Voices {}

impl Protocol for Voices {
    type Applied = ();
    type Clock = SessionFrame;
    type Command = Command;
    type Refusal = Refusal;
    type Target = Infallible;

    fn frames_since(at: SessionFrame, start: SessionFrame) -> Option<u64> {
        at.frames_since(start)
    }

    fn replaces(
        later: (Seq, When<SessionFrame>, &Batch<Self>),
        earlier: (Seq, When<SessionFrame>, &Batch<Self>),
    ) -> bool {
        later.0 > earlier.0
            && later.1 == When::Next
            && matches!(later.2.commands.as_slice(), [Command::Cancel(seq)] if *seq == earlier.0)
            && !matches!(earlier.2.commands.as_slice(), [Command::Cancel(_)])
    }
}
