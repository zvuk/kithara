//! Workspace automation support shared by the command-line entry points.

pub mod ci {
    pub mod bootstrap;
    pub mod cache_report;
    pub mod github;
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
