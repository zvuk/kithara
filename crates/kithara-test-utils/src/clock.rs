use kithara_platform::time::{Duration, WallInstant};

/// Worded account of what the real clock did while `budget` ran out.
///
/// Worded instead of measured because the stress report clusters diagnostics by
/// text. A raw duration would split each firing into its own cluster and hide
/// the pattern.
#[must_use]
pub fn real_clock_verdict(started: WallInstant, budget: Duration) -> &'static str {
    if started.elapsed() < budget {
        "real clock leapt the budget"
    } else {
        "real clock spent the budget"
    }
}
