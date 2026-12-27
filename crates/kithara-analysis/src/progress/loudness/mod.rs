mod continuous;
mod local;
mod resume;
#[cfg(feature = "analysis-loudness")]
mod snapshot;

#[cfg(feature = "analysis-loudness")]
pub(crate) use continuous::ContinuousResume;
#[cfg(feature = "analysis-loudness")]
pub(crate) use local::LocalResume;
pub(crate) use resume::LoudnessResume;
