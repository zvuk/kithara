use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use roxmltree::Document;

/// Preserve each runner's suites in one CI report.
///
/// # Errors
/// Returns an error if a source report cannot be read or parsed as `XML`.
/// Returns an error if the combined report cannot be written.
pub fn merge(files: &[PathBuf], report: &Path) -> Result<()> {
    let mut combined = String::from("<testsuites>\n");
    for file in files {
        let xml =
            fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let doc = Document::parse(&xml).with_context(|| format!("parsing {}", file.display()))?;
        for suite in doc.descendants().filter(|node| {
            node.has_tag_name("testsuite")
                && !node
                    .ancestors()
                    .skip(1)
                    .any(|parent| parent.has_tag_name("testsuite"))
        }) {
            combined.push_str(&xml[suite.range()]);
            combined.push('\n');
        }
    }
    combined.push_str("</testsuites>\n");
    fs::write(report, &combined).with_context(|| format!("writing {}", report.display()))?;
    Ok(())
}
