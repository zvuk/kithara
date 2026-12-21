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

/// The panicking site already wrote its envelope (hang watchdog fire or
/// wall/sync timeout). The next panic on this thread must not write a duplicate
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

pub(crate) fn is_expected_panic(message: &str) -> bool {
    SUPPRESS_ALL.with(Cell::get)
        || crate::hang::soft_fail_matches(SOFT_FAIL.with(Cell::get), message)
}

/// Process-wide hook recording a `kithara.hang.v1` envelope for every
/// unexpected panic, including assertion failures. `write_dump` attaches the
/// flight-recorder tail, adding DEBUG context without a pre-set filter.
/// Idempotent. Chains to the earlier hook first, because writing the envelope
/// can outlast the wall budget and the panic message must print first.
pub fn install_panic_dump() {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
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
    if is_expected_panic(&message) {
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
        assert!(!is_expected_panic("scoped expected panic"));
        assert!(!is_expected_panic("unexpected assertion"));
        let observed = with_expected_panic_dump_suppressed(&["outer scope"], || {
            let nested = with_expected_panic_dump_suppressed(&["inner scope"], || {
                (
                    is_expected_panic("inner scope"),
                    is_expected_panic("outer scope"),
                )
            });
            (
                nested,
                is_expected_panic("outer scope"),
                is_expected_panic("inner scope"),
            )
        });
        assert_eq!(observed, ((true, false), true, false));
        assert!(!is_expected_panic("outer scope"));
    }

    #[kithara::test(native, flash(false))]
    fn expected_watchdog_scope_skips_its_early_dump() {
        let directory = tempfile::tempdir().expect("watchdog dump directory");
        let caught = with_expected_panic_dump_suppressed(&["no progress"], || {
            catch_unwind(|| {
                let mut detector = crate::hang::HangDetector::<NoContext>::new(
                    "expected-watchdog",
                    kithara_platform::time::Duration::from_millis(1),
                )
                .with_dump_dir(directory.path().to_path_buf());
                detector.tick();
                std::thread::sleep(std::time::Duration::from_millis(10));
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
        assert!(!is_expected_panic("no progress"));
    }
}
