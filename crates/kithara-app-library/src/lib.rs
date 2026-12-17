//! The contract between the application's library shell and the sources it
//! mounts: a source's branch and rows, its page, and how the shell builds it
//! from its configuration.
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
