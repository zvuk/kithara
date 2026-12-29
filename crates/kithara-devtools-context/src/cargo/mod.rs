//! Native Cargo execution and source-cache isolation.

mod git;
mod process;

pub use git::{GitHome, isolated_git_home};
pub use process::{
    CargoLayout, ExecutableLayout, executable_layout, library_path, profile_dir, rustc,
};

pub mod sysroot;

pub use crate::{build_cache, build_dir};
