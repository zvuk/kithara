//! The release flow. CI builds every artifact once, then publishing runs
//! channel steps. The tag step stamps the Swift manifest and changelog beside
//! the branch and tags both remotes. The release step publishes that tag with
//! its changelog section on GitHub and `GitLab`. The Pages step builds the
//! project site from demo, docs, archives, and crates. The nightly channel
//! replaces one rolling release with what the branch built today.

mod app;
mod artifact;
mod changelog;
mod coherence;
mod command;
mod git;
mod github;
mod gitlab;
mod notes;
mod site;
mod swift;
mod tag;

pub(crate) use artifact::sha256;
pub(crate) use command::{
    ReleaseArgs, publish_nightly, publish_pages, publish_release, run, tag_release,
};
pub(crate) use site::hosting_base;
