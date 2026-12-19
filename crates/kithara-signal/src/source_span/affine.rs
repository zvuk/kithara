use std::num::NonZeroU128;

use super::ratio::Ratio;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Affine {
    pub(super) scale: Ratio,
    pub(super) offset: Offset,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Offset {
    Add(Ratio),
    Subtract(Ratio),
}

impl Offset {
    fn add(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Add(first), Self::Add(second)) => Some(Self::Add(first.checked_add(second)?)),
            (Self::Subtract(first), Self::Subtract(second)) => {
                Some(Self::Subtract(first.checked_add(second)?))
            }
            (Self::Add(first), Self::Subtract(second)) => Self::difference(first, second),
            (Self::Subtract(first), Self::Add(second)) => Self::difference(second, first),
        }
    }

    fn apply(self, value: Ratio) -> Option<Ratio> {
        match self {
            Self::Add(offset) => value.checked_add(offset),
            Self::Subtract(offset) => value.checked_sub(offset),
        }
    }

    pub(super) fn difference(first: Ratio, second: Ratio) -> Option<Self> {
        let denominator = Ratio::common(first.denominator, second.denominator)?;
        let first = first.at(denominator)?;
        let second = second.at(denominator)?;
        if first >= second {
            Some(Self::Add(Ratio::new(first - second, denominator)?))
        } else {
            Some(Self::Subtract(Ratio::new(second - first, denominator)?))
        }
    }

    fn scaled(self, scale: Ratio) -> Option<Self> {
        match self {
            Self::Add(value) => Some(Self::Add(value.checked_mul(scale)?)),
            Self::Subtract(value) => Some(Self::Subtract(value.checked_mul(scale)?)),
        }
    }
}

impl Affine {
    pub(super) fn new(pivot: Ratio, position: Ratio, scale: Ratio) -> Option<Self> {
        if scale.numerator == 0 {
            return None;
        }
        Some(Self {
            scale,
            offset: Offset::difference(position, pivot.checked_mul(scale)?)?,
        })
    }

    pub(super) fn apply(self, value: Ratio) -> Option<Ratio> {
        self.offset.apply(value.checked_mul(self.scale)?)
    }

    pub(super) fn identity() -> Option<Self> {
        Some(Self {
            scale: Ratio::new(1, NonZeroU128::MIN)?,
            offset: Offset::Add(Ratio::new(0, NonZeroU128::MIN)?),
        })
    }

    pub(super) fn scale(self, value: Ratio) -> Option<Ratio> {
        value.checked_mul(self.scale)
    }

    pub(super) fn then(self, next: Self) -> Option<Self> {
        Some(Self {
            scale: self.scale.checked_mul(next.scale)?,
            offset: self.offset.scaled(next.scale)?.add(next.offset)?,
        })
    }
}
