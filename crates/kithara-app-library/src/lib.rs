//! Contract between the library shell and the sources it mounts. Covers each
//! source's branch, rows, page, and configuration-based build.
#![forbid(unsafe_code)]

mod access;
mod capabilities;
mod context;
mod fault;
mod page;
mod playable;
mod secrets;
mod source;
mod stream;

pub use access::{AccessToken, KeyAccess};
pub use capabilities::{PlaylistOps, RadioSeeds, SourceCapabilities};
pub use context::{
    Cause, Context, Environment, Factory, OpenUrlError, RegisterError, SectionError,
};
pub use fault::{RefusalReason, SourceFault};
pub use page::{Document, Endpoint, Registration, SourcePage};
pub use playable::{InvalidPlayable, Playable, PlaybackChoice};
pub use secrets::{SecretError, Secrets};
pub use source::{BranchNode, LibrarySource, PAGES, PageStatus, SECTIONS, worded};
pub use stream::{DirectStream, ResolvedStream, StreamAccess};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
