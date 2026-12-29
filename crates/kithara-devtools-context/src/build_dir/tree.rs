use std::{io, path::Path, time::SystemTime};

use anyhow::Result;

use crate::build_cache::BuildCache;

#[derive(Clone, Copy, Debug)]
pub struct BuildTree {
    pub cache: BuildCache,
    pub hash_len: usize,
    pub scratch_dir: &'static str,
    pub timings_dir: &'static str,
    pub timing_file: &'static str,
    pub record: &'static str,
    pub provenance: &'static str,
    pub held: &'static str,
    pub settled: &'static str,
    pub recover: fn(&Path) -> Result<()>,
    pub restoring: fn(&Path) -> Result<bool>,
    pub set_mtime: fn(&Path, SystemTime) -> io::Result<()>,
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::build_dir) const TREE: BuildTree = BuildTree {
        cache: crate::build_cache::tests::CACHE,
        hash_len: 16,
        scratch_dir: "tmp",
        timings_dir: "cargo-timings",
        timing_file: "cargo-timing.html",
        record: "sources.tsv",
        provenance: "snapshot-sources.tsv",
        held: "held",
        settled: "settled",
        recover: |_| unreachable!(),
        restoring: |_| unreachable!(),
        set_mtime: |_, _| unreachable!(),
    };
}
