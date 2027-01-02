mod acquisition;
mod admission;
mod handle;
mod identity;
mod state;

pub(crate) use acquisition::DiscardCoverage;
pub use acquisition::{AcquisitionResult, RawWriteHandle, ReadSide, WriteSide};
pub(crate) use admission::WriteAdmission;
pub use handle::{BaseReader, BaseWriter};
pub use identity::RequestIdentity;
pub use state::AssetResourceState;
