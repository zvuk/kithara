use kithara_signal::{ChannelLayout, Speakers};

use crate::{DecodeError, DecodeResult};

/// Validated native-to-canonical order, built alongside the decoded output spec.
pub(crate) struct ChannelOrder {
    pub(crate) layout: ChannelLayout,
    native: [usize; 8],
}

impl ChannelOrder {
    pub(crate) fn from_roles(
        channels: u16,
        roles: impl IntoIterator<Item = Option<Speakers>>,
    ) -> DecodeResult<Self> {
        let mut speakers = Speakers::empty();
        let mut native = [0; 8];
        let mut unknown = false;
        let mut count = 0;
        for (index, role) in roles.into_iter().enumerate() {
            count += 1;
            if let Some(role) = role {
                if role.bits().count_ones() != 1
                    || !Speakers::all().contains(role)
                    || speakers.intersects(role)
                {
                    return Err(DecodeError::InvalidChannelLayout {
                        detail: "duplicate or non-singular speaker role",
                    });
                }
                for (bit, entry) in native.iter_mut().enumerate() {
                    if role.bits() == 1 << bit {
                        *entry = index;
                    }
                }
                speakers |= role;
            } else {
                unknown = true;
            }
        }
        if count != usize::from(channels) || channels == 0 {
            return Err(DecodeError::InvalidChannelLayout {
                detail: "output roles disagree with channel count",
            });
        }
        let layout = if unknown {
            ChannelLayout::unspecified(channels)
        } else {
            ChannelLayout::try_from(speakers)?
        };
        Ok(Self { layout, native })
    }

    pub(crate) fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        let bits = self.layout.speakers().map_or(0, |roles| roles.bits());
        self.native
            .iter()
            .enumerate()
            .filter(move |(bit, _)| bits & (1 << bit) != 0)
            .map(|(_, native)| *native)
    }

    pub(crate) fn is_identity(&self) -> bool {
        self.indices()
            .enumerate()
            .all(|(canonical, native)| canonical == native)
    }
}
