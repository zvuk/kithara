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
    if crate::hang::soft_fail_matches(SOFT_FAIL.with(Cell::get), &message) {
        return;
    }
    let location = info.location().map_or_else(
        || "<unknown>".to_owned(),
        |location| format!("{}:{}", location.file(), location.line()),
    );
    let diagnostic = format!("panic at {location}: {message}");
    write_dump("panic", &NoContext, None, &diagnostic);
}
