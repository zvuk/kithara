mod bench;
pub mod callback_tail;
mod cli;
pub mod compare;
mod consts;
mod evidence;
mod gecko;
pub mod host;
mod lanes;
mod list;
mod matrix;
mod profile;
mod report;
mod slow;
#[cfg(test)]
mod testing;
mod trace;

pub use cli::{PerfArgs, run};
