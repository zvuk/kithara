mod analysis;
mod behavior;
mod catalog;
mod cfg;
mod chains;
mod config;
mod consts;
mod dependencies;
mod report;
mod shape;

pub(crate) use config::{Direction, SimilarityConfig, Substitution, TypeRelationConfig};
pub use config::{Profile, SimilarityArgs, run};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
