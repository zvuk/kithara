#![cfg(not(target_arch = "wasm32"))]

mod cases;
mod deck_programs;
mod eq_programs;
mod filter_programs;
mod gain;
mod lookahead;
mod starvation;
mod takeover;

pub(super) use cases::{ROOMY_CAPACITY, load_source, render_blocks};
pub(super) use starvation::{ProgramPlan, run_withheld_windows};
