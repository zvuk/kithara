mod bench;
pub mod callback_tail;
mod cli;
mod clock_inventory;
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
mod trace;

pub use cli::{PerfArgs, run};

#[cfg(test)]
#[path = "../tests/contracts/fixtures.rs"]
mod contract_fixtures;
