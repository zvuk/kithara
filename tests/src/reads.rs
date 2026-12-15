use kithara::{
    audio::{AudioRead, ReadOutcome},
    platform::thread,
};
use kithara_test_utils::kithara as watchdog;

/// Default audio read buffer; large enough to keep syscall overhead low but
/// small enough to exercise the pipeline in short bursts.
const READ_BUF_SAMPLES: usize = 4096;

/// The reads whose shape the target decides: the blocking-pool pump exists only
/// where a blocking pool does, and the concurrency check answers a wasm-only
/// starvation guard that native targets do not need.
#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara::{audio::AudioRead, platform::tokio::task::spawn_blocking};

    use super::{ReadLimit, read_to_eof};

    /// Run one synchronous audio phase on the blocking pool, returning both the
    /// audio owner and the operation result to the async caller.
    pub async fn blocking_audio<A, R>(
        mut audio: A,
        operation: impl FnOnce(&mut A) -> R + Send + 'static,
    ) -> (A, R)
    where
        A: Send + 'static,
        R: Send + 'static,
    {
        spawn_blocking(move || {
            let result = operation(&mut audio);
            (audio, result)
        })
        .await
        .expect("blocking audio operation must join")
    }

    /// Native variant: drain to natural EOF (the limit is a wasm-only
    /// starvation guard).
    pub fn read_for_concurrency_check<R: AudioRead + ?Sized>(
        audio: &mut R,
        _limit: ReadLimit,
    ) -> u64 {
        read_to_eof(audio)
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use kithara::{
        audio::{AudioRead, ReadOutcome},
        platform::{thread, time::Duration},
    };
    use kithara_test_utils::kithara as watchdog;

    use super::{READ_BUF_SAMPLES, ReadLimit};

    /// Read until `limit.min_samples` is reached or we stall.
    #[watchdog::hang_watchdog]
    pub fn read_for_concurrency_check<R: AudioRead + ?Sized>(
        audio: &mut R,
        limit: ReadLimit,
    ) -> u64 {
        let mut buf = vec![0.0f32; READ_BUF_SAMPLES];
        let mut total = 0u64;
        let mut zero_reads = 0usize;

        while total < limit.min_samples && zero_reads < limit.max_zero_reads {
            hang_tick!();
            match audio.read(&mut buf) {
                Ok(ReadOutcome::Pending { .. }) => {
                    zero_reads += 1;
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Ok(ReadOutcome::Frames { count, .. }) => {
                    zero_reads = 0;
                    let n = count.get();
                    for &sample in &buf[..n] {
                        assert!(sample.is_finite(), "non-finite sample at offset {total}");
                    }
                    total += n as u64;
                    hang_reset!();
                }
                Ok(ReadOutcome::Eof { .. }) => break,
                Err(e) => panic!("decode error at offset {total}: {e}"),
            }
        }

        assert!(
            total >= limit.min_samples,
            "expected at least {} samples, got {total}",
            limit.min_samples,
        );
        total
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use platform::blocking_audio;
pub use platform::read_for_concurrency_check;

/// Read `audio` to natural EOF, asserting every sample is finite; returns total
/// samples read.
///
/// `ReadOutcome::Pending` means no PCM is ready yet. The pump answers it with
/// [`thread::yield_now`], which hands a flash participant's credit to the
/// quiescence engine so the virtual clock can reach the producer's timers; a
/// bare `continue` keeps that credit and freezes the clock the producer waits
/// on. The pump terminates on the real `ReadOutcome::Eof` rather than guessing
/// EOF from elapsed time; a watchdog catches a wedged pipeline.
pub fn read_to_eof<R: AudioRead + ?Sized>(audio: &mut R) -> u64 {
    let mut buf = vec![0.0f32; READ_BUF_SAMPLES];
    read_samples::<R, true>(audio, &mut buf, None)
}

/// Read `audio` to natural EOF into the caller's buffer; returns total samples
/// read. Same pending, watchdog and EOF policy as [`read_to_eof`], minus the
/// per-sample observations: benchmark workloads measure this loop and keep
/// their own read buffer and observed boundary.
pub fn read_to_eof_into<R: AudioRead + ?Sized>(audio: &mut R, buf: &mut [f32]) -> u64 {
    read_samples::<R, false>(audio, buf, None)
}

#[watchdog::hang_watchdog]
fn read_samples<R: AudioRead + ?Sized, const CHECK_SAMPLES: bool>(
    audio: &mut R,
    buf: &mut [f32],
    target: Option<u64>,
) -> u64 {
    let mut total = 0u64;
    loop {
        hang_tick!();
        if target.is_some_and(|target| total >= target) {
            return total;
        }
        match audio.read(buf) {
            Ok(ReadOutcome::Pending { .. }) => thread::yield_now(),
            Ok(ReadOutcome::Frames { count, .. }) => {
                let n = count.get();
                if CHECK_SAMPLES {
                    for &s in &buf[..n] {
                        assert!(s.is_finite(), "non-finite sample at offset {total}");
                    }
                }
                total += n as u64;
                hang_reset!();
            }
            Ok(ReadOutcome::Eof { .. }) => return total,
            Err(e) => panic!("decode error at offset {total}: {e}"),
        }
    }
}

/// Read until at least `target` samples have been produced, or natural EOF,
/// whichever comes first; returns total samples read.
///
/// State-driven warmup: gates on decoded-sample COUNT (real produced state),
/// never on elapsed (virtual-under-flash) time. Same `Pending => yield` model
/// as [`read_to_eof`].
pub fn read_until_samples<R: AudioRead + ?Sized>(audio: &mut R, target: u64) -> u64 {
    let mut buf = vec![0.0f32; READ_BUF_SAMPLES];
    read_samples::<R, true>(audio, &mut buf, Some(target))
}

/// Bounds for cooperative wasm reads: cap the zero-read retries and require a
/// minimum sample count to have flowed through the pipeline.
#[derive(Debug, Clone, Copy)]
pub struct ReadLimit {
    /// Number of consecutive zero-byte reads to tolerate before giving up.
    pub max_zero_reads: usize,
    /// Minimum samples we require before declaring the reader healthy.
    pub min_samples: u64,
}

impl ReadLimit {
    /// Default wasm concurrency-check limits — conservative enough to survive
    /// cooperative scheduler starvation in the browser runner.
    #[must_use]
    pub const fn wasm_default() -> Self {
        Self {
            max_zero_reads: 200,
            min_samples: 8192,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        any::Any,
        collections::VecDeque,
        num::{NonZeroU32, NonZeroUsize},
        panic::{AssertUnwindSafe, catch_unwind},
    };

    use ::kithara::{
        audio::{AudioRead, AudioReadError, PendingReason, ReadOutcome},
        decode::DecodeError,
        platform::time::{Duration, Instant},
        signal::AudioSpec,
    };
    use kithara_test_utils::kithara;

    use super::read_to_eof_into;

    /// Finite PCM a framed step writes. The value only has to be a real sample.
    const SAMPLE: f32 = 0.25;

    /// One scripted `read`: `n` pending holds, one batch of up to `n` samples,
    /// natural EOF, or a terminal decode error.
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Pending(usize),
        Frames(usize),
        Eof,
        Error,
    }

    /// `AudioRead` whose calls walk a [`Step`] script. Pending counts are
    /// consecutive holds; a frames step yields `min(remaining, capacity)`
    /// samples per call until the scripted count is delivered.
    struct ScriptedReader {
        steps: VecDeque<Step>,
        spec: AudioSpec,
    }

    impl ScriptedReader {
        fn new(steps: impl IntoIterator<Item = Step>) -> Self {
            Self {
                steps: steps.into_iter().collect(),
                spec: AudioSpec::stereo(
                    NonZeroU32::new(44_100).expect("44.1 kHz sample rate is non-zero"),
                ),
            }
        }

        fn pull(&mut self, capacity: usize) -> Result<ReadOutcome, AudioReadError> {
            loop {
                let Some(step) = self.steps.front().copied() else {
                    panic!("scripted reader exhausted its steps");
                };
                match step {
                    Step::Pending(0) | Step::Frames(0) => {
                        self.steps.pop_front();
                    }
                    Step::Pending(left) => {
                        self.steps.pop_front();
                        if left > 1 {
                            self.steps.push_front(Step::Pending(left - 1));
                        }
                        return Ok(ReadOutcome::Pending {
                            reason: PendingReason::Buffering,
                            position: Duration::ZERO,
                        });
                    }
                    Step::Frames(left) => {
                        let written = left.min(capacity);
                        let count = NonZeroUsize::new(written)
                            .expect("a framed read writes into a non-empty buffer");
                        self.steps.pop_front();
                        if left > written {
                            self.steps.push_front(Step::Frames(left - written));
                        }
                        return Ok(ReadOutcome::Frames {
                            count,
                            position: Duration::ZERO,
                            source_span: None,
                        });
                    }
                    Step::Eof => {
                        return Ok(ReadOutcome::Eof {
                            position: Duration::ZERO,
                        });
                    }
                    Step::Error => {
                        return Err(AudioReadError::Decode(DecodeError::Io {
                            source: std::io::Error::other("mock read failure"),
                        }));
                    }
                }
            }
        }
    }

    impl AudioRead for ScriptedReader {
        fn position(&self) -> Duration {
            Duration::ZERO
        }

        fn read(&mut self, buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
            let outcome = self.pull(buf.len())?;
            if let ReadOutcome::Frames { count, .. } = outcome {
                buf[..count.get()].fill(SAMPLE);
            }
            Ok(outcome)
        }

        fn read_planar<'a>(
            &mut self,
            output: &'a mut [&'a mut [f32]],
        ) -> Result<ReadOutcome, AudioReadError> {
            let frames = output
                .iter()
                .map(|channel| channel.len())
                .min()
                .unwrap_or(0);
            let outcome = self.pull(frames)?;
            if let ReadOutcome::Frames { count, .. } = outcome {
                let written = count.get();
                for channel in &mut *output {
                    channel[..written].fill(SAMPLE);
                }
            }
            Ok(outcome)
        }

        fn spec(&self) -> AudioSpec {
            self.spec
        }
    }

    fn unwind_message(payload: &(dyn Any + Send)) -> String {
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_owned();
        }
        panic!("panic payload is a string");
    }

    /// Captures the retired bounded spin failure: the benchmark loop counted
    /// every read attempt against a 16_384-read budget and failed with
    /// "decode exceeded its bounded read budget" whenever the producer held
    /// reads pending that long, even though input arrived. The policy yields
    /// to the producer instead.
    #[kithara::test]
    fn held_pending_producer_outlives_the_finite_spin_budget() {
        const SCRIPTED: usize = 8;
        let mut audio =
            ScriptedReader::new([Step::Pending(20_000), Step::Frames(SCRIPTED), Step::Eof]);
        let mut buf = [0.0f32; 16];

        let total = read_to_eof_into(&mut audio, &mut buf);

        assert_eq!(
            total,
            u64::try_from(SCRIPTED).expect("scripted sample count fits in u64"),
        );
    }

    /// Pending holds between framed batches are waits, not an end of stream.
    /// The consumed total is the sum of framed samples, and only the source
    /// EOF stops the read.
    #[kithara::test]
    fn delayed_input_completes_at_real_eof() {
        const FIRST: usize = 20;
        const SECOND: usize = 12;
        let mut audio = ScriptedReader::new([
            Step::Pending(3),
            Step::Frames(FIRST),
            Step::Pending(2),
            Step::Frames(SECOND),
            Step::Eof,
        ]);
        let mut buf = [0.0f32; 16];

        let total = read_to_eof_into(&mut audio, &mut buf);

        let framed = FIRST + SECOND;
        assert_eq!(
            total,
            u64::try_from(framed).expect("framed sample total fits in u64"),
        );
    }

    /// A producer that never leaves pending fails inside the watchdog budget
    /// and does not report a successful sample total.
    ///
    /// Real-clock scope: under `flash` the watchdog deadline is virtual and a
    /// producer that registers no timers freezes the virtual clock, so the
    /// deadline this contract measures could never pass. The stall bound is the
    /// watchdog's real-time budget.
    #[kithara::test(flash(false))]
    fn permanently_stalled_producer_fails_within_the_watchdog_bound() {
        // `usize::MAX` pending holds cannot run out before the shortened
        // watchdog fires, so the script never reaches EOF.
        let _budget = kithara_test_utils::hang::override_timeout(Duration::from_millis(50));
        let started = Instant::now();
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let mut audio = ScriptedReader::new([Step::Pending(usize::MAX)]);
            let mut buf = [0.0f32; 16];
            read_to_eof_into(&mut audio, &mut buf)
        }));
        let elapsed = started.elapsed();

        let payload = panicked.expect_err("a stalled producer must not return a sample total");
        let message = unwind_message(payload.as_ref());
        assert!(
            message.contains("no progress"),
            "watchdog must report no progress: {message}",
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "stalled input must fail inside the harness bound, elapsed {elapsed:?}",
        );
    }

    /// A terminal decode error fails the workload at the offset already read.
    #[kithara::test]
    fn read_error_fails_the_workload() {
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let mut audio = ScriptedReader::new([Step::Frames(4), Step::Error]);
            let mut buf = [0.0f32; 16];
            read_to_eof_into(&mut audio, &mut buf)
        }));

        let payload = panicked.expect_err("a decode error must fail the workload");
        let message = unwind_message(payload.as_ref());
        assert!(
            message.contains("decode error at offset"),
            "decode failure must name the offset: {message}",
        );
    }
}
