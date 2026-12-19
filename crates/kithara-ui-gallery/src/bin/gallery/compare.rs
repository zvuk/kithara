use std::path::{Path, PathBuf};

use kithara_ui::capture::diff;

/// Compares the two sets and writes a difference image per page.
///
/// A budget acts as a gate, pricing each page. Pages over budget or missing
/// from either set fail the run. Without one
/// this only reports.
pub(super) fn run(sets: &[PathBuf], budget: Option<&Path>) -> Result<bool, String> {
    let [left, right, out] = sets else {
        return Err(format!(
            "a comparison takes two sets and a folder to write to, got {} paths",
            sets.len(),
        ));
    };
    let report = diff::compare(left, right, out, budget)?;
    print!("{report}");
    Ok(report.passed())
}
