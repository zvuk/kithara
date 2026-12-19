use kithara_derive::Ranged;

/// Longest per-bin delay in seconds.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.001, max = 2.0, default = 0.25)]
pub struct Longest(f64);

/// Delay tilt from lows last through equal times to highs last.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = -1.0, max = 1.0, default = 0.0)]
pub struct Tilt(f32);

/// Parameter identities in the effect's declared descriptor order.
#[derive(Clone, Copy, Debug)]
pub(super) enum SpectralParam {
    Longest,
    Tilt,
    Feedback,
}

impl TryFrom<usize> for SpectralParam {
    type Error = ();

    fn try_from(index: usize) -> Result<Self, Self::Error> {
        [Self::Longest, Self::Tilt, Self::Feedback]
            .get(index)
            .copied()
            .ok_or(())
    }
}
