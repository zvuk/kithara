mod decision;
mod declaration;
mod model;
mod receipt;
mod runner;
#[cfg(test)]
mod tests;

use decision::decide;
#[cfg(test)]
use decision::paired_interval;
use model::{
    Arm, ArmEvidence, Bounds, CaseDecision, CaseEvidence, Decision, Declaration, Invocation,
    MetricDecision, Outcome, PairEvidence, Receipt, Verdict,
};
use receipt::read_run;
pub(super) use runner::run;
