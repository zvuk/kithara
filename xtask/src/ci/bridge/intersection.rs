use std::collections::BTreeMap;

use anyhow::Result;
use glob::Pattern;

pub(super) use crate::affected::{Member, reaches};
use crate::config::CiLaneConfig;

/// What the default branch builds and checks, read from one of its commits.
pub(super) struct Workspace {
    pub(super) members: Vec<Member>,
    /// Tooling globs loaded from workspace config whose movement invalidates all PRs.
    pub(super) tooling_paths: Vec<Pattern>,
    /// The lanes each CI job runs, by the bindings of its entrypoint.
    pub(super) jobs: BTreeMap<String, Vec<String>>,
    pub(super) lanes: BTreeMap<String, CiLaneConfig>,
}

/// Whether a move of `moved` paths reaches what a CI job checks. A job that no
/// binding names, or that runs a lane the catalog does not hold, is reached by
/// any move: nothing says what it reads.
pub(super) fn touches(job: &str, moved: &[String], workspace: &Workspace) -> Result<bool> {
    let Some(lanes) = workspace.jobs.get(job) else {
        return Ok(true);
    };
    for name in lanes {
        match workspace.lanes.get(name) {
            Some(lane) if !lane.scheduled_by(name, moved)? => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn a_job_is_touched_unless_every_lane_it_runs_names_paths_the_move_missed() {
        let lane = |globs: &[&str]| CiLaneConfig {
            path_globs: globs.iter().map(|glob| (*glob).to_owned()).collect(),
            ..CiLaneConfig::default()
        };
        let workspace = Workspace {
            members: Vec::new(),
            tooling_paths: Vec::new(),
            jobs: BTreeMap::from([
                (
                    "deps:advisories".to_owned(),
                    vec!["deps-advisories".to_owned()],
                ),
                ("linux:lint".to_owned(), vec!["linux-lint".to_owned()]),
                (
                    "apple:ios-test".to_owned(),
                    vec!["apple-ios-test".to_owned()],
                ),
            ]),
            lanes: BTreeMap::from([
                ("deps-advisories".to_owned(), lane(&["Cargo.lock"])),
                ("linux-lint".to_owned(), lane(&[])),
            ]),
        };
        let moved = paths(&["crates/kithara-net/src/http.rs"]);

        for (job, touched) in [
            ("deps:advisories", false),
            ("linux:lint", true),
            ("apple:ios-test", true),
            ("verdict", true),
        ] {
            assert_eq!(touches(job, &moved, &workspace).unwrap(), touched, "{job}");
        }
        assert!(touches("deps:advisories", &paths(&["Cargo.lock"]), &workspace).unwrap());
    }
}
