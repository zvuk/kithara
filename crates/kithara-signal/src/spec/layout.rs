use bitflags::bitflags;

use crate::SignalError;

bitflags! {
    /// Signal-owned speaker roles in canonical interleaved PCM order.
    ///
    /// Iteration visits front left, front right, front center, LFE, back left,
    /// back right, side left, side right. These bits are not native decoder masks.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct Speakers: u16 {
        const FRONT_LEFT = 1 << 0;
        const FRONT_RIGHT = 1 << 1;
        const FRONT_CENTER = 1 << 2;
        const LFE = 1 << 3;
        const BACK_LEFT = 1 << 4;
        const BACK_RIGHT = 1 << 5;
        const SIDE_LEFT = 1 << 6;
        const SIDE_RIGHT = 1 << 7;
    }
}

/// Validated decoded channel identity, independent of sample rate.
///
/// Positioned samples follow [`Speakers`] order. Unspecified channels preserve
/// only their count; even one or two channels do not imply speaker roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChannelLayout(Layout);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Layout {
    Positioned(Speakers),
    Unspecified(u16),
}

impl ChannelLayout {
    /// One front-center channel.
    pub const MONO: Self = Self(Layout::Positioned(Speakers::FRONT_CENTER));
    /// Front left followed by front right.
    pub const STEREO: Self = Self(Layout::Positioned(
        Speakers::FRONT_LEFT.union(Speakers::FRONT_RIGHT),
    ));

    /// Declare a channel count without assigning speaker roles.
    /// Zero is reserved for uninitialized metadata and is invalid for PCM math.
    #[must_use]
    pub const fn unspecified(channels: u16) -> Self {
        Self(Layout::Unspecified(channels))
    }

    /// Build a positioned layout from non-overlapping speaker declarations.
    /// Input order is normalized to the canonical PCM order.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] for duplicate roles, an empty set or unsupported bits.
    pub fn from_speakers<I>(speakers: I) -> Result<Self, SignalError>
    where
        I: IntoIterator<Item = Speakers>,
    {
        let mut set = Speakers::empty();
        for roles in speakers {
            let unsupported = roles.bits() & !Speakers::all().bits();
            if unsupported != 0 {
                return Err(SignalError::UnsupportedSpeakerBits { bits: unsupported });
            }
            if set.intersects(roles) {
                return Err(SignalError::DuplicateSpeaker {
                    bits: (set & roles).bits(),
                });
            }
            set |= roles;
        }
        if set.is_empty() {
            return Err(SignalError::EmptyChannelLayout);
        }
        Ok(Self(Layout::Positioned(set)))
    }

    /// Derived positioned count or the explicitly unspecified count.
    #[must_use]
    pub const fn channels(self) -> u16 {
        match self.0 {
            Layout::Positioned(speakers) => (speakers.bits().count_ones() & 0xffff) as u16,
            Layout::Unspecified(channels) => channels,
        }
    }

    /// Speaker set whose iteration follows PCM order, or `None` when unspecified.
    #[must_use]
    pub const fn speakers(self) -> Option<Speakers> {
        match self.0 {
            Layout::Positioned(speakers) => Some(speakers),
            Layout::Unspecified(_) => None,
        }
    }
}

impl TryFrom<Speakers> for ChannelLayout {
    type Error = SignalError;

    fn try_from(speakers: Speakers) -> Result<Self, Self::Error> {
        Self::from_speakers([speakers])
    }
}
