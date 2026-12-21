use std::{marker::PhantomData, panic::Location, path::PathBuf};

use kithara_platform::time::{Duration, Instant, WallInstant};

use super::{
    platform::write_dump,
    shared::{HangDump, NoContext},
};
use crate::clock;

mod consts {
    use kithara_platform::time::Duration;

    /// Overshoot past `deadline` after a `remaining()`-bounded wait. Indicates
    /// the thread slept across a process pause, not timer slack during a peer
    /// deadlock.
    pub(super) const PAUSE_OVERSHOOT_MIN: Duration = Duration::from_millis(50);

    /// Fraction of `timeout` used as the pause-overshoot threshold for short
    /// budgets before capping at [`PAUSE_OVERSHOOT_MIN`].
    pub(super) const PAUSE_OVERSHOOT_DIVISOR: u32 = 4;

    /// Upper bound on the single post-wakeup progress check granted after a
    /// continuous wait overshoots `deadline`.
    pub(super) const MAX_POST_WAKEUP_WINDOW: Duration = Duration::from_millis(500);
}

/// Watchdog that detects loops stuck without progress.
///
/// Generic over context `C` (default [`NoContext`]) for source compatibility.
/// At the deadline it calls [`write_dump`](super::platform::write_dump) with
/// stored context and panics loudly.
///
/// The panic and dump include [`diagnostic`](Self::diagnostic): spinning
/// `hang_tick!` location, last `hang_reset!` progress location, and spin count.
/// Macros pass `file!()`/`line!()` to `*_from`; direct calls use `#[track_caller]`.
///
/// Native checks a monotonic [`Instant`] on every [`tick`](Self::tick).
/// Wasm uses a separate detector with its own clock and reporting.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub struct HangDetector<C: HangDump = NoContext> {
    label: &'static str,
    timeout: Duration,
    ctx: Option<C>,
    /// Stamped lazily on the first observation (`tick`/`remaining`), NOT in
    /// `new`, so all comparisons read the SAME clock.
    /// Under `flash`, `new` can run outside the flash scope, where
    /// `Instant::now` is real while the body is virtual. An eager stamp mixes
    /// clocks and false-fires when virtual time outruns real time.
    deadline: Option<Instant>,
    /// Real-clock stamp taken with the deadline on unvirtualised `WallInstant`.
    /// Under `flash`, virtual time jumps forward on quiescence, so a budget can
    /// expire with no real time spent. Only this second reading separates that
    /// from a stall lasting the real budget.
    started_real: Option<WallInstant>,
    #[field(with, option_set_some)]
    dump_dir: Option<PathBuf>,
    /// Source location of the most recent reset - the last observed progress.
    last_progress: Option<(&'static str, u32)>,
    /// Source location of the most recent tick - where the loop stalled.
    last_tick: Option<(&'static str, u32)>,
    _marker: PhantomData<C>,
    fired: bool,
    /// True after `remaining()` hands out a non-zero wait budget.
    wait_armed: bool,
    /// One-shot deadline granted after a single wait overshoots `deadline`.
    recovery_deadline: Option<Instant>,
    /// Ticks observed since the last reset (spin depth before the deadline).
    spins_since_progress: u32,
}

impl<C: HangDump> HangDetector<C> {
    #[must_use]
    pub const fn new(label: &'static str, timeout: Duration) -> Self {
        Self {
            label,
            timeout,
            deadline: None,
            started_real: None,
            ctx: None,
            dump_dir: None,
            fired: false,
            wait_armed: false,
            recovery_deadline: None,
            _marker: PhantomData,
            last_tick: None,
            last_progress: None,
            spins_since_progress: 0,
        }
    }

    fn active_deadline(&mut self) -> Instant {
        if let Some(recovery) = self.recovery_deadline {
            return recovery;
        }
        self.deadline()
    }

    fn deadline(&mut self) -> Instant {
        self.started_real.get_or_insert_with(WallInstant::now);
        *self
            .deadline
            .get_or_insert_with(|| Instant::now() + self.timeout)
    }

    /// Human-readable account of the stall: where it stuck, where it last made
    /// progress, and the spin depth. Carried in both the panic and the dump.
    fn diagnostic(&self) -> String {
        let fmt = |loc: Option<(&'static str, u32)>| {
            loc.map_or_else(
                || "<unknown>".to_string(),
                |(file, line)| format!("{file}:{line}"),
            )
        };
        format!(
            "stuck at {stuck} | last progress at {progress} | {spins} tick(s) since progress | timeout {timeout:?} | {real}",
            stuck = fmt(self.last_tick),
            progress = fmt(self.last_progress),
            spins = self.spins_since_progress,
            timeout = self.timeout,
            real = self.real_clock_verdict(),
        )
    }

    fn fire_dump(&mut self, diagnostic: &str) {
        if self.fired {
            return;
        }
        self.fired = true;
        match self.ctx.as_ref() {
            Some(ctx) => write_dump(self.label, ctx, self.dump_dir.as_deref(), diagnostic),
            None => write_dump(self.label, &NoContext, self.dump_dir.as_deref(), diagnostic),
        }
        // The imminent watchdog panic is already documented by this dump.
        super::panic_dump::suppress_next_panic_dump();
    }

    /// What the real clock did while the virtual deadline ran out.
    fn real_clock_verdict(&self) -> &'static str {
        self.started_real
            .map_or("real clock never started", |started| {
                clock::real_clock_verdict(started, self.timeout)
            })
    }

    /// Liveness budget left before the deadline on the active clock; zero once
    /// passed. Event waits park bounded by this budget. Progress wakes them
    /// early; expiry lets the next [`tick`](Self::tick) fire without busy-polling.
    #[must_use]
    pub fn remaining(&mut self) -> Duration {
        let remaining = self
            .active_deadline()
            .saturating_duration_since(Instant::now());
        if !remaining.is_zero() && self.recovery_deadline.is_none() {
            self.wait_armed = true;
        }
        remaining
    }

    #[track_caller]
    pub fn reset(&mut self) {
        let loc = Location::caller();
        self.reset_from(loc.file(), loc.line());
    }

    /// `reset` with an explicit source location, forwarded by `hang_reset!`.
    pub fn reset_from(&mut self, file: &'static str, line: u32) {
        self.deadline = Some(Instant::now() + self.timeout);
        self.started_real = Some(WallInstant::now());
        self.fired = false;
        self.wait_armed = false;
        self.recovery_deadline = None;
        self.last_progress = Some((file, line));
        self.spins_since_progress = 0;
    }

    /// `reset` that also refreshes the stored context, forwarded by
    /// `hang_reset!($ctx)`. Records app state at the last progress point for
    /// later stalls. This real detector calls the closure; no-`hang` builds drop
    /// it uncalled in release.
    #[track_caller]
    pub fn reset_with<F: FnOnce() -> C>(&mut self, ctx_fn: F) {
        self.ctx = Some(ctx_fn());
        let loc = Location::caller();
        self.reset_from(loc.file(), loc.line());
    }

    /// `reset_with` with an explicit source location, forwarded by
    /// `hang_reset!($ctx)`.
    pub fn reset_with_from<F: FnOnce() -> C>(&mut self, ctx_fn: F, file: &'static str, line: u32) {
        self.ctx = Some(ctx_fn());
        self.reset_from(file, line);
    }

    /// Progress check without updating the stored context. Keeps whatever was
    /// moved in by the last [`tick_with`](Self::tick_with).
    ///
    /// # Panics
    ///
    /// Panics when no progress is observed before the configured timeout.
    #[track_caller]
    pub fn tick(&mut self) {
        let loc = Location::caller();
        self.tick_from(loc.file(), loc.line());
    }

    /// `tick` with an explicit source location, forwarded by `hang_tick!`/
    /// `hang_park!`. Records the location so a fired watchdog reports the
    /// spinning line, not just that something stalled.
    ///
    /// # Panics
    ///
    /// Panics when no progress is observed before the configured timeout.
    pub fn tick_from(&mut self, file: &'static str, line: u32) {
        self.last_tick = Some((file, line));
        let observed = Instant::now();
        let deadline = self.deadline();
        let active = self.recovery_deadline.unwrap_or(deadline);
        if observed < active {
            self.spins_since_progress = self.spins_since_progress.saturating_add(1);
            return;
        }
        let single_wait_expired =
            self.wait_armed || (self.spins_since_progress == 0 && self.last_progress.is_some());
        if self.recovery_deadline.is_none() && single_wait_expired {
            let overshoot = observed.saturating_duration_since(deadline);
            let pause_threshold =
                (self.timeout / consts::PAUSE_OVERSHOOT_DIVISOR).min(consts::PAUSE_OVERSHOOT_MIN);
            if overshoot >= pause_threshold {
                let window = self.timeout.min(consts::MAX_POST_WAKEUP_WINDOW);
                if !window.is_zero() {
                    self.wait_armed = false;
                    self.recovery_deadline = Some(observed + window);
                    self.spins_since_progress = self.spins_since_progress.saturating_add(1);
                    return;
                }
            }
        }
        let elapsed = self
            .timeout
            .saturating_add(observed.saturating_duration_since(deadline));
        let diagnostic = format!("{} | elapsed_ns={}", self.diagnostic(), elapsed.as_nanos());
        let message = format!(
            "[HangDetector] `{label}` no progress for {timeout:?} — {diag}{ctx}",
            label = self.label,
            timeout = self.timeout,
            diag = diagnostic,
            ctx = self
                .ctx
                .as_ref()
                .map_or_else(Default::default, |ctx| format!(
                    " | ctx {}",
                    ctx.dump_json()
                )),
        );
        if !super::panic_dump::matches_expected_panic_patterns(&message) {
            self.fire_dump(&diagnostic);
        }
        panic!("{message}");
    }

    /// Progress check that refreshes the stored context from a closure. The
    /// closure runs only in this real detector; the no-`hang` build drops it
    /// uncalled, so the app-context collection is provably skipped in release.
    #[track_caller]
    pub fn tick_with<F: FnOnce() -> C>(&mut self, ctx_fn: F) {
        self.ctx = Some(ctx_fn());
        let loc = Location::caller();
        self.tick_from(loc.file(), loc.line());
    }

    /// `tick_with` with an explicit source location, forwarded by `hang_tick!`.
    ///
    /// # Panics
    ///
    /// Panics when no progress is observed before the configured timeout.
    pub fn tick_with_from<F: FnOnce() -> C>(&mut self, ctx_fn: F, file: &'static str, line: u32) {
        self.ctx = Some(ctx_fn());
        self.tick_from(file, line);
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::{Duration, Instant};

    use super::{HangDetector, WallInstant};

    #[test]
    fn reset_extends_deadline() {
        let timeout = Duration::from_millis(50);
        let mut detector: HangDetector = HangDetector::new("test", timeout);
        detector.deadline = Some(Instant::now() - timeout);

        let earliest = Instant::now() + timeout;
        detector.reset();
        let latest = Instant::now() + timeout;

        let deadline = detector.deadline.expect("reset arms the deadline");
        assert!(deadline >= earliest);
        assert!(deadline <= latest);
    }

    #[test]
    fn a_budget_no_real_time_paid_for_is_reported_as_a_leap() {
        let mut detector: HangDetector = HangDetector::new("test", Duration::from_secs(600));
        detector.started_real = Some(WallInstant::now());

        assert_eq!(detector.real_clock_verdict(), "real clock leapt the budget");
    }

    #[test]
    fn a_budget_the_real_clock_outlived_is_reported_as_spent() {
        let mut detector: HangDetector = HangDetector::new("test", Duration::ZERO);
        detector.started_real = Some(WallInstant::now());

        assert_eq!(detector.real_clock_verdict(), "real clock spent the budget");
    }

    #[test]
    fn a_detector_that_never_observed_has_no_real_reading() {
        let detector: HangDetector = HangDetector::new("test", Duration::from_secs(1));

        assert_eq!(detector.real_clock_verdict(), "real clock never started");
    }
}
