mod backing;
mod clip;
mod dfd;
#[cfg(feature = "stream")]
mod load;
#[cfg(feature = "dfd")]
mod tail;
#[cfg(all(test, feature = "dfd"))]
mod tests;

pub use backing::SampleBacking;
pub use clip::{AdmitError, Clip, Slice, SliceError};
pub use dfd::{DfdError, DfdSlice};
#[cfg(feature = "stream")]
pub use load::{DfdClip, DfdLoad, DfdLoader, DfdProgress, Load, LoadError, Loader, Progress};
#[cfg(feature = "dfd")]
pub use tail::{DfdDispatcher, DfdLane, DfdOpen, DfdRequestError, DfdTail};
