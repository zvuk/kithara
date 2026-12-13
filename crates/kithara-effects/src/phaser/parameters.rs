use kithara_derive::Ranged;

/// LFO sweep rate in hertz.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.05, max = 5.0, default = 0.4)]
pub struct Rate(f64);

/// Share of the two-octave excursion the sweep spans either side of the center.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.0, max = 1.0, default = 0.7)]
pub struct Depth(f64);

/// Sweep center cutoff in hertz.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 100.0, max = 6000.0, default = 1000.0)]
pub struct Center(f64);

/// Share of the previous wet sample fed back into the cascade input.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.0, max = 0.85, default = 0.5)]
pub struct PhaserFeedback(f64);
