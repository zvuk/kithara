use std::{
    cell::Cell,
    panic::{self, PanicHookInfo},
};

use kithara_platform::sync::OnceLock;

use super::{platform::write_dump, shared::NoContext};

thread_local! {
    static SUPPRESS_NEXT: Cell<bool> = const { Cell::new(false) };
    static SUPPRESS_ALL: Cell<bool> = const { Cell::new(false) };
    static SOFT_FAIL: Cell<&'static [&'static str]> = const { Cell::new(&[]) };
}

/// The panicking site already submitted its evidence (hang watchdog fire or
/// wall/sync timeout). The next panic on this thread must not start a duplicate
/// `panic` dump.
pub(crate) fn suppress_next_panic_dump() {
    SUPPRESS_NEXT.with(|cell| cell.set(true));
}

/// The running test expects a panic (`#[should_panic]`), so its panics are
/// the contract, not evidence. Called by the `#[kithara::test]` prelude.
#[doc(hidden)]
pub fn suppress_expected_panic_dumps() {
    SUPPRESS_ALL.with(|cell| cell.set(true));
}

/// The running test tolerates panics matching its `soft_fail(...)` patterns,
/// so a matching panic on this thread is not evidence. The dump would also
/// spend the test's wall budget before the panic reaches the filter.
/// Called by the `#[kithara::test]` prelude.
#[doc(hidden)]
pub fn suppress_soft_fail_panic_dumps(patterns: &'static [&'static str]) {
    SOFT_FAIL.with(|cell| cell.set(patterns));
}

/// Run synchronous work with matching panic dumps suppressed, then restore the filter.
pub fn with_expected_panic_dump_suppressed<R, F>(patterns: &'static [&'static str], work: F) -> R
where
    F: FnOnce() -> R,
{
    struct Restore(&'static [&'static str]);

    impl Drop for Restore {
        fn drop(&mut self) {
            SOFT_FAIL.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(SOFT_FAIL.with(|cell| cell.replace(patterns)));
    work()
}

pub(crate) fn matches_expected_panic_patterns(message: &str) -> bool {
    crate::hang::soft_fail_matches(SOFT_FAIL.with(Cell::get), message)
}

/// Process-wide hook recording a `kithara.hang.v1` envelope for every
/// unexpected panic, including assertion failures. `write_dump` attaches the
/// flight-recorder tail, adding DEBUG context without a pre-set filter.
/// Idempotent. Chains to the earlier hook first, because writing the envelope
/// can outlast the wall budget and the panic message must print first.
pub fn install_panic_dump() {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        // Windows allocates when it reads an environment variable. Resolve the
        // run-wide budget before a watchdog enters an allocation-free scope.
        let _ = super::platform::env_timeout();
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            previous(info);
            record_panic(info);
        }));
    });
}

fn record_panic(info: &PanicHookInfo<'_>) {
    let suppressed = SUPPRESS_ALL.with(Cell::get) || SUPPRESS_NEXT.with(|cell| cell.replace(false));
    if suppressed {
        return;
    }
    // Every panic this workspace raises carries a message. A payload that is
    // neither form is a dependency unwinding for control flow rather than
    // failing - `loom` cancels each suspended generator that way at the end of
    // every execution, and building a dump for it reaches state that execution
    // owned.
    let Some(message) = info
        .payload()
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
    else {
        return;
    };
    if matches_expected_panic_patterns(&message) {
        return;
    }
    let location = info.location().map_or_else(
        || "<unknown>".to_owned(),
        |location| format!("{}:{}", location.file(), location.line()),
    );
    let diagnostic = format!("panic at {location}: {message}");
    write_dump("panic", &NoContext, None, &diagnostic);
}

#[cfg(test)]
mod tests {
    use std::panic::catch_unwind;

    use kithara_platform::{thread::sleep, time::Duration};
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn expected_dump_scope_restores_after_caught_panic_and_nesting() {
        let caught = catch_unwind(|| {
            with_expected_panic_dump_suppressed(&["scoped expected panic"], || {
                panic!("scoped expected panic")
            })
        });
        assert!(caught.is_err());
        assert!(!matches_expected_panic_patterns("scoped expected panic"));
        assert!(!matches_expected_panic_patterns("unexpected assertion"));
        let observed = with_expected_panic_dump_suppressed(&["outer scope"], || {
            let nested = with_expected_panic_dump_suppressed(&["inner scope"], || {
                (
                    matches_expected_panic_patterns("inner scope"),
                    matches_expected_panic_patterns("outer scope"),
                )
            });
            (
                nested,
                matches_expected_panic_patterns("outer scope"),
                matches_expected_panic_patterns("inner scope"),
            )
        });
        assert_eq!(observed, ((true, false), true, false));
        assert!(!matches_expected_panic_patterns("outer scope"));
    }

    #[kithara::test(native, flash(false))]
    fn expected_watchdog_scope_skips_its_early_dump() {
        let directory = tempfile::tempdir().expect("watchdog dump directory");
        let caught = with_expected_panic_dump_suppressed(&["no progress"], || {
            catch_unwind(|| {
                let mut detector = crate::hang::HangDetector::<NoContext>::new(
                    "expected-watchdog",
                    Duration::from_millis(1),
                )
                .with_dump_dir(directory.path().to_path_buf());
                detector.tick();
                sleep(Duration::from_millis(10));
                detector.tick();
            })
        });
        assert!(caught.is_err());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("dump directory")
                .count(),
            0
        );
        assert!(!matches_expected_panic_patterns("no progress"));
    }

    #[kithara::test(native, flash(false), timeout(Long))]
    fn should_panic_flag_keeps_unexpected_watchdog_dump() {
        struct RestoreAll(bool);

        impl Drop for RestoreAll {
            fn drop(&mut self) {
                SUPPRESS_ALL.with(|cell| cell.set(self.0));
            }
        }
        let directory = tempfile::tempdir().expect("unexpected watchdog dump directory");
        let caught = {
            let _restore = RestoreAll(SUPPRESS_ALL.with(|cell| cell.replace(true)));
            catch_unwind(|| {
                let mut detector = crate::hang::HangDetector::<NoContext>::new(
                    "unexpected-watchdog-under-should-panic",
                    Duration::from_millis(1),
                )
                .with_dump_dir(directory.path().to_path_buf());
                detector.tick();
                sleep(Duration::from_millis(10));
                detector.tick();
            })
        };
        assert!(caught.is_err());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("dump directory")
                .count(),
            1
        );
    }
}
