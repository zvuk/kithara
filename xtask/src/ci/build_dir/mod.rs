mod policy;
pub(crate) use kithara_devtools::cargo::build_dir::{BuildDir, Claim};
use policy::TREE;
pub(crate) use policy::collect_garbage;
#[cfg(test)]
mod entry;
#[cfg(test)]
pub(crate) mod fixture;
mod sources;
mod target;

pub(crate) use sources::{
    claim as claim_sources, claim_beside_alias, invalidate_settled_record, snapshot_provenance,
};
pub(crate) use target::{LaneTarget, Target};
