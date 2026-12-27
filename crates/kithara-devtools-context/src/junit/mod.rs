pub mod instrumentation;
mod merge;
mod parse;
pub mod xcresult;

pub use merge::merge;
pub use parse::{CaseTiming, JunitReport, parse_junit, parse_junit_report};
