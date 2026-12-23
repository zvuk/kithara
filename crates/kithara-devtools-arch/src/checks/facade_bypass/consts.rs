pub(crate) const ID: &str = "facade_bypass";

pub(super) const FACADE_SRC: &str = "crates/kithara/src";
pub(super) const TESTS_DIR: &str = "tests";

pub(super) const EXPLANATION: &str = "\
Summary: integration tests import a `kithara_*` crate that `kithara` already \
re-exports.

Why: one public path keeps tests on the facade. A direct crate import bypasses \
`kithara` and drifts when the facade later owns that surface.

Fix: import the facade module named in the diagnostic, for example \
`kithara::render` instead of `kithara_render`.";
