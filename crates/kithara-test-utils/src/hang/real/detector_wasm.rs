use std::{marker::PhantomData, panic::Location, path::PathBuf};

use kithara_platform::time::{Duration, coarse_now_ms};

use super::{
    platform::write_dump,
    shared::{HangDump, NoContext},
};

/// Watchdog that detects loops stuck without progress (wasm build).
///
/// Mirrors native [`HangDetector`](super::HangDetector) without panicking,
/// because wasm panics trigger fatal `RuntimeError: unreachable`. At the
/// deadline it logs to [`write_dump`](super::platform::write_dump) and re-arms.
/// Uses [`coarse_now_ms`](kithara_platform::time::coarse_now_ms) (`Date.now()`),
/// safe in audio worklets. Sampled sparsely ([`Self::CLOCK_SAMPLE_TICKS`]) to
/// avoid per-tick JS crossings.
///
/// Carries a [`diagnostic`](Self::diagnostic) (stuck location, last progress,
/// spin depth) so console output shows where the worklet stalled.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub struct HangDetector<C: HangDump = NoContext> {
    label: &'static str,
    timeout: Duration,
    ctx: Option<C>,
    #[field(with, option_set_some)]
    dump_dir: Option<PathBuf>,
    /// Source location of the most recent reset - the last observed progress.
    last_progress: Option<(&'static str, u32)>,
    /// Source location of the most recent tick - where the loop stalled.
    last_tick: Option<(&'static str, u32)>,
    /// Clock at the first sampled tick since construction or the last
    /// [`reset`](Self::reset). `None` until the first sample, so the common
    /// fast path never reads the clock.
    started_ms: Option<f64>,
    _marker: PhantomData<C>,
    fired: bool,
    /// Ticks observed since the last reset (spin depth before the deadline).
    spins_since_progress: u32,
    /// `tick()` calls since the last clock sample; gates clock reads to once
    /// per [`Self::CLOCK_SAMPLE_TICKS`].
    ticks: u32,
}

impl<C: HangDump> HangDetector<C> {
    /// Read the clock once per this many `tick()` calls. On wasm, each clock
    /// read crosses the JS boundary and is too costly per tick in
    /// `AudioWorkletGlobalScope`. Short-lived detectors never read the clock.
    /// Stuck loops pass the threshold quickly and are caught within timeouts.
    const CLOCK_SAMPLE_TICKS: u32 = 64;

    /// Milliseconds in a second.
    const MS_PER_SECOND: f64 = 1000.0;

    #[must_use]
    pub fn new(label: &'static str, timeout: Duration) -> Self {
        Self {
            label,
            timeout,
            started_ms: None,
            ticks: 0,
            ctx: None,
            dump_dir: None,
            fired: false,
            _marker: PhantomData,
            last_tick: None,
            last_progress: None,
            spins_since_progress: 0,
        }
    }

    /// Human-readable account of the stall: where it stuck, where it last made
    /// progress, and the spin depth. Carried in the dump/console report.
    fn diagnostic(&self) -> String {
        let fmt = |loc: Option<(&'static str, u32)>| {
            loc.map_or_else(
                || "<unknown>".to_string(),
                |(file, line)| format!("{file}:{line}"),
            )
        };
        format!(
            "stuck at {stuck} | last progress at {progress} | {spins} tick(s) since progress | timeout {timeout:?}",
            stuck = fmt(self.last_tick),
            progress = fmt(self.last_progress),
            spins = self.spins_since_progress,
            timeout = self.timeout,
        )
    }

    fn fire_dump(&mut self) {
        if self.fired {
            return;
        }
        self.fired = true;
        let diag = self.diagnostic();
        match self.ctx.as_ref() {
            Some(ctx) => write_dump(self.label, ctx, self.dump_dir.as_deref(), &diag),
            None => write_dump(self.label, &NoContext, self.dump_dir.as_deref(), &diag),
        }
    }

    /// Liveness budget left before the deadline on the coarse wasm clock; zero
    /// once passed. Mirrors native `remaining` so `hang_park!` bounds waits.
    /// Progress wakes waits early; expiry lets [`tick`](Self::tick) report a
    /// stall. Parks are rare, so one clock read is cheap. First observation
    /// lazily anchors `started_ms`.
    #[must_use]
    pub fn remaining(&mut self) -> Duration {
        let now = coarse_now_ms();
        let start = *self.started_ms.get_or_insert(now);
        let timeout_ms = self.timeout.as_secs_f64() * Self::MS_PER_SECOND;
        let left_ms = (start + timeout_ms - now).max(0.0);
        Duration::from_secs_f64(left_ms / Self::MS_PER_SECOND)
    }

    #[track_caller]
    pub fn reset(&mut self) {
        let loc = Location::caller();
        self.reset_from(loc.file(), loc.line());
    }

    /// `reset` with an explicit source location, forwarded by `hang_reset!`.
    pub fn reset_from(&mut self, file: &'static str, line: u32) {
        self.started_ms = None;
        self.ticks = 0;
        self.fired = false;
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
    /// moved in by the last [`tick_with`](Self::tick_with). Reads the clock
    /// only once per [`CLOCK_SAMPLE_TICKS`] calls. On the deadline it reports
    /// the hang and re-arms (wasm cannot panic).
    #[track_caller]
    pub fn tick(&mut self) {
        let loc = Location::caller();
        self.tick_from(loc.file(), loc.line());
    }

    /// `tick` with an explicit source location, forwarded by `hang_tick!`/
    /// `hang_park!`. Records the location (cheap, no clock read) so a fired
    /// watchdog reports the spinning line.
    pub fn tick_from(&mut self, file: &'static str, line: u32) {
        self.last_tick = Some((file, line));
        self.spins_since_progress = self.spins_since_progress.saturating_add(1);
        self.ticks += 1;
        if self.ticks < Self::CLOCK_SAMPLE_TICKS {
            return;
        }
        self.ticks = 0;

        let now = coarse_now_ms();
        let Some(start) = self.started_ms else {
            self.started_ms = Some(now);
            return;
        };
        if now - start < self.timeout.as_secs_f64() * Self::MS_PER_SECOND {
            return;
        }
        self.fire_dump();
        // Re-anchor so a still-stuck loop reports again only after another
        // timeout rather than on every sampled tick.
        self.started_ms = None;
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
    pub fn tick_with_from<F: FnOnce() -> C>(&mut self, ctx_fn: F, file: &'static str, line: u32) {
        self.ctx = Some(ctx_fn());
        self.tick_from(file, line);
    }
}
