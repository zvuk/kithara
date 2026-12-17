use kithara_derive::Ranged;

/// Base delay in seconds before LFO modulation.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.005, max = 0.030, default = 0.012)]
pub struct BaseDelay(f64);

/// LFO modulation rate in hertz.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.05, max = 5.0, default = 0.5)]
pub struct Rate(f64);

/// Peak unipolar modulation excursion in seconds.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.0, max = 0.015, default = 0.004)]
pub struct Depth(f64);

/// Inter-channel LFO phase offset in turns.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.0, max = 1.0, default = 0.25)]
pub struct StereoPhase(f64);

/// Parameter identities in the effect's declared descriptor order.
#[derive(Clone, Copy, Debug)]
pub(super) enum ChorusParam {
    BaseDelay,
    Rate,
    Depth,
    StereoPhase,
}

impl TryFrom<usize> for ChorusParam {
    type Error = ();

    fn try_from(index: usize) -> Result<Self, Self::Error> {
        [Self::BaseDelay, Self::Rate, Self::Depth, Self::StereoPhase]
            .get(index)
            .copied()
            .ok_or(())
    }
}
