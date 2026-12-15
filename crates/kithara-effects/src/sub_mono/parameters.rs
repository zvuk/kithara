use kithara_derive::Ranged;

/// Frequency in hertz below which stereo bass is summed to mono.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 40.0, max = 200.0, default = 120.0)]
pub struct Frequency(f64);
