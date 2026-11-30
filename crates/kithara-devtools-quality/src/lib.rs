pub mod assessment;
pub mod ci_report;
mod cohesion;
mod consts;
pub mod lab;
pub mod quality;

pub use ci_report::{CiReportArgs, run as ci_report};
pub use quality::{QualityCommand, run};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
