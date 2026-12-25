mod backing;
mod clip;
mod dfd;
#[cfg(feature = "stream")]
mod load;
#[cfg(feature = "dfd")]
mod tail;

pub use backing::SampleBacking;
pub use clip::{AdmitError, Clip, Slice, SliceError};
pub use dfd::{DfdError, DfdSlice};
#[cfg(feature = "stream")]
pub use load::{DfdLoad, Load, LoadError, Loader, Progress};
#[cfg(feature = "dfd")]
pub(crate) use tail::RetiredDfd;
#[cfg(feature = "dfd")]
pub use tail::{DfdDispatcher, DfdOpen, DfdTail, LoadedTail};
