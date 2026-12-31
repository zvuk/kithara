use std::num::{NonZeroU32, NonZeroUsize};

use kithara_config::Config;
use kithara_derive::Patch;
use kithara_dsp::param::SmootherConfig;
use kithara_effects::filter::FilterSettings;
use kithara_signal::FrameCount;

use crate::{
    bridge::{DeckMixSettings, DeckMixSettingsPatch},
    consts::{DEFAULT_DECK_SLOTS, DEFAULT_DECLICK, DEFAULT_EVICT_FADE, DEFAULT_SAMPLE_RATE},
};

/// Track slots a deck holds; an instrument deck holds zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotCount(usize);

impl SlotCount {
    /// Wraps `value` slots; zero describes an instrument deck.
    #[must_use]
    pub const fn new(value: usize) -> Self {
        Self(value)
    }

    /// The number of slots.
    #[must_use]
    pub const fn get(self) -> usize {
        self.0
    }
}

impl From<NonZeroUsize> for SlotCount {
    fn from(value: NonZeroUsize) -> Self {
        Self(value.get())
    }
}

impl From<usize> for SlotCount {
    fn from(value: usize) -> Self {
        Self(value)
    }
}

/// What a [`DeckMixer`](super::DeckMixer) is built with, fixed for its life.
#[derive(Clone, Copy, Debug, PartialEq, Config, Patch)]
#[config(default, fields(value, get(copy)), patch(fallible))]
pub struct DeckMixerConfig {
    /// Source axis used to prepare the deck's initial equalizer off-RT.
    #[config(builder(default = DEFAULT_SAMPLE_RATE))]
    sample_rate: NonZeroU32,
    /// Initial log-spaced bands and capacity of later layouts. Default: 10.
    #[config(builder(default = 10))]
    eq_bands: usize,
    /// How many tracks the deck holds at once; its owner assigns them. Default: 4.
    #[config(
        builder(default = SlotCount::new(DEFAULT_DECK_SLOTS.get()), into),
        patch(wire = NonZeroUsize, from = SlotCount::from)
    )]
    slots: SlotCount,
    /// The ramp a slot starts and stops with. Default: 5 ms.
    #[config(builder(default = DEFAULT_DECLICK))]
    declick: SmootherConfig,
    /// Frames of a replaced consumer that play out of its slot's tail, ramped down to silence.
    /// Default: 512.
    #[config(builder(default = DEFAULT_EVICT_FADE), patch(wire = usize, from = FrameCount::new))]
    evict_fade: FrameCount,
    /// Maximum obsolete packets recycled by each slot in one block.
    #[config(builder(default = crate::consts::CAPACITY))]
    recycle_per_block: NonZeroUsize,
    /// Sweep ranges and resonance of the deck filter knob.
    #[config(builder(default), patch(skip))]
    filter: FilterSettings,
    /// How loud the deck sounds before its owner changes it.
    #[config(builder(default), patch(nested))]
    mix: DeckMixSettings,
}

impl DeckMixerConfig {
    /// Output frames in the configured declick, rounded to the nearest frame.
    #[must_use]
    pub fn declick_frames(self, sample_rate: NonZeroU32) -> FrameCount {
        FrameCount::for_seconds(self.declick.smooth_seconds, sample_rate)
    }
}
