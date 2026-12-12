use kithara_platform::time::{Duration, WallInstant};

/// Worded account of what the real clock did while `budget` ran out.
///
/// Worded rather than measured because the stress report clusters diagnostics
/// by text: a raw duration would make every firing its own cluster and hide the
/// very pattern the verdict exists to show.
#[must_use]
pub fn real_clock_verdict(started: WallInstant, budget: Duration) -> &'static str {
    if started.elapsed() < budget {
        "real clock leapt the budget"
    } else {
        "real clock spent the budget"
    }
}
