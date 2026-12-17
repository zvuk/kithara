mod check;
pub mod declaration_index;
pub mod indexes;
pub mod struct_index;
pub mod thresholds;

pub use check::{
    Check, CheckConfig, CheckContext, Fixer, Namespace, RedundantAccessorsLookup, ScanPolicy,
    run_check,
};
pub use indexes::SharedIndexes;

pub mod baseline;
pub mod command;
pub mod exclude;
pub mod execution;
pub mod fix;
pub mod imports;
pub mod parse;
pub mod report;
pub mod scan;
pub mod source_identity;
pub mod suppress;
pub mod verdict_cache;
pub mod violation;
pub mod walker;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

#[cfg(doctest)]
#[doc = include_str!("fix/README.md")]
mod fix_readme {}
