use std::path::Path;

use kithara_platform::{flash, logging, time::Duration};

use super::shared::{HangDump, NoContext};

/// Native stress pre-kill timer counterpart. Browser runners use their own
/// termination model, so this guard is inert on wasm.
#[doc(hidden)]
#[must_use]
#[derive(Debug)]
pub struct PreKillGuard {
    _private: (),
}

impl PreKillGuard {
    /// Construct the inert browser counterpart of the native timer.
    #[must_use]
    pub const fn new(_test_name: &str) -> Self {
        Self { _private: () }
    }
}

/// Report a detected hang. wasm cannot panic because `panic = "immediate-abort"`
/// triggers fatal `RuntimeError: unreachable` and kills the Worker. Reports go
/// through [`kithara_platform::logging::log_error`] to `console`, safe even in
/// audio worklets where `tracing` traps.
pub(crate) fn write_dump<C: HangDump>(label: &str, ctx: &C, _dir: Option<&Path>, diag: &str) {
    let flash = flash::hang_dump(label);
    let flash = if flash.trim().is_empty() {
        String::new()
    } else {
        format!("\n{flash}")
    };
    logging::log_error(&format!(
        "[kithara_hang_detector] hang detected: {label} [{diag}] - {}{flash}",
        ctx.dump_json()
    ));
}

/// Record try-correlated hang evidence for `#[kithara::test]` expansions.
#[doc(hidden)]
#[must_use]
pub fn record_test_hang(label: &str, diagnostic: &str) -> Option<&'static str> {
    write_dump(label, &NoContext, None, diagnostic);
    None
}

#[must_use]
pub(crate) fn env_timeout() -> Option<Duration> {
    None
}

/// Run synchronous work without native panic-dump machinery.
pub fn with_expected_panic_dump_suppressed<R, F>(_patterns: &'static [&'static str], work: F) -> R
where
    F: FnOnce() -> R,
{
    work()
}
