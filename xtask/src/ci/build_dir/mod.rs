//! A job's own build directory under a build root. Every build reaches it
//! through the root's `build` alias, pointed at the job directory on entry.
//!
//! The compiler cache keys Rust compilations on compiler paths. Using one alias
//! shares keys across lanes and runners, while each lane keeps its own
//! directory. A runner runs one job at a time, so the alias has one writer.

mod entry;
#[cfg(test)]
pub(crate) mod fixture;
mod garbage;
mod sources;
mod target;
mod timings;

pub(crate) use entry::BuildDir;
pub(crate) use garbage::{collect as collect_garbage, path_evicting};
pub(crate) use sources::{
    Claim, SNAPSHOT_SOURCES, claim as claim_sources, claim_beside_alias, invalidate_settled_record,
    snapshot_provenance,
};
pub(crate) use target::{LaneTarget, Target};
