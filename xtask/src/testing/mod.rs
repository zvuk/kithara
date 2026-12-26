mod consts;
mod doubles;
pub(crate) mod workspace;

pub(crate) use consts::ENTRY_HASH;
pub(crate) use doubles::install_double;
#[cfg(unix)]
pub(crate) use doubles::native::{install_copy, install_script, install_scripted_double, signals};
