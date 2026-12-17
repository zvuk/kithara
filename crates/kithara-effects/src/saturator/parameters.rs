use kithara_derive::Ranged;

/// How hard the saturator drives its curve: zero passes the input untouched,
/// one drives the curve 12 dB harder.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.0, max = 1.0, default = 0.25)]
pub struct Drive(f64);
