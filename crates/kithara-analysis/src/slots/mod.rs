#[cfg(feature = "analysis-beat")]
pub(crate) mod beat;
#[cfg(feature = "analysis-energy")]
mod energy;
mod intake;
pub(crate) mod key;
#[cfg(feature = "analysis-loudness")]
pub(crate) mod loudness;
#[cfg(not(feature = "analysis-beat"))]
pub(crate) mod nobeat;
#[cfg(not(feature = "analysis-loudness"))]
pub(crate) mod noloudness;
#[cfg(not(feature = "analysis-waveform"))]
pub(crate) mod nowaveform;
mod resume;
#[cfg(feature = "analysis-waveform")]
pub(crate) mod waveform;

pub(crate) use intake::{BeatSlotOutput, Intake, Opens};
#[cfg(not(feature = "analysis-beat"))]
pub(crate) use nobeat as beat;
#[cfg(not(feature = "analysis-loudness"))]
pub(crate) use noloudness as loudness;
#[cfg(not(feature = "analysis-waveform"))]
pub(crate) use nowaveform as waveform;
use resume::restore;
