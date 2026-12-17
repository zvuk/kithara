//! Runtime context, configuration, process, and scope helpers shared across devtools crates.

pub mod git;
#[cfg(any(test, feature = "test-support"))]
pub mod libtest;
pub mod process;
pub mod project;
pub mod scope;
pub mod shell;
pub mod style;
pub mod timestamp;
pub mod toggle;
pub mod tools;

#[cfg(any(test, feature = "test-support"))]
pub use libtest::{args_of, child_test_args, init_git_repo, package};
