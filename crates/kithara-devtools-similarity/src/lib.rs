mod analysis;
mod behavior;
mod catalog;
mod cfg;
mod chains;
mod config;
mod consts;
mod dependencies;
mod report;
mod score;
mod shape;

pub(crate) use config::{Direction, SimilarityConfig, Substitution, TypeRelationConfig};
pub use config::{Profile, SimilarityArgs, run};
