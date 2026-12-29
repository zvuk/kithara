use std::{path::Path, time::Duration};

use anyhow::Result;

mod consts {
    use kithara_devtools::cargo::build_dir::BuildTree;

    use crate::{
        ci::{build_cache::CACHE, cache::snapshot},
        consts,
    };

    pub(in crate::ci::build_dir) const TREE: BuildTree = BuildTree {
        cache: CACHE,
        hash_len: consts::UNIT_HASH_LEN,
        scratch_dir: consts::BUILD_SCRATCH,
        timings_dir: consts::CARGO_TIMINGS_DIR,
        timing_file: consts::CARGO_TIMING_FILE,
        record: consts::SOURCES_RECORD,
        provenance: consts::SNAPSHOT_SOURCES,
        held: consts::SOURCES_HELD,
        settled: consts::SOURCES_SETTLED,
        recover: snapshot::recover_interrupted,
        restoring: snapshot::restore_in_progress,
        set_mtime: |path, at| {
            filetime::set_file_mtime(path, filetime::FileTime::from_system_time(at))
        },
    };
}

pub(super) use consts::TREE;

pub(crate) fn collect_garbage(dir: &Path, window: Duration) -> Result<()> {
    TREE.collect(dir, window)
}
