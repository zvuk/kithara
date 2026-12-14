//! Safe retirement of completed, project-scoped GitLab pipeline checkouts.
mod api;
mod layout;
mod owner;
mod state;

pub(in crate::ci) use owner::hold_for_job;
pub(super) use owner::{prune, tree_is_idle_with};
