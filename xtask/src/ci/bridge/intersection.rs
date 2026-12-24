use glob::Pattern;

pub(super) use crate::affected::{Member, reaches};

/// What the default branch builds and checks, read from one of its commits.
pub(super) struct Workspace {
    pub(super) members: Vec<Member>,
    /// Tooling globs loaded from workspace config whose movement invalidates all PRs.
    pub(super) tooling_paths: Vec<Pattern>,
}
