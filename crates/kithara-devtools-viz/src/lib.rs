mod calls;
mod cli;
mod contour;
mod cycle;
mod filter;
mod graph;
mod hierarchy;
mod manifest;
mod mermaid;
mod metrics;
mod ownership;
mod report;
mod run;
mod scenario;
mod semantic;
mod source;
mod trace;
mod view;

pub use cli::VizArgs;
pub use run::run;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
