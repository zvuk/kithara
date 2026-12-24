use kithara::{
    audio::{AudioRead, ReadOutcome},
    platform::thread,
};
use kithara_test_utils::kithara as watchdog;

const READ_BUF_SAMPLES: usize = 4096;

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara::{audio::AudioRead, platform::tokio::task::spawn_blocking};

    use super::{ReadLimit, read_to_eof};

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

    /// Native drains to EOF; `limit` guards wasm starvation only.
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

/// Yields on `Pending` so flash advances the clock; stops on `Eof`.
pub fn read_to_eof<R: AudioRead + ?Sized>(audio: &mut R) -> u64 {
    let mut buf = vec![0.0f32; READ_BUF_SAMPLES];
    read_samples::<R, true>(audio, &mut buf, None)
}

/// Buffer-reusing [`read_to_eof`] without per-sample checks.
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

/// Reads until `target` samples or `Eof`, yielding on `Pending`.
pub fn read_until_samples<R: AudioRead + ?Sized>(audio: &mut R, target: u64) -> u64 {
    let mut buf = vec![0.0f32; READ_BUF_SAMPLES];
    read_samples::<R, true>(audio, &mut buf, Some(target))
}

#[derive(Debug, Clone, Copy)]
pub struct ReadLimit {
    pub max_zero_reads: usize,
    pub min_samples: u64,
}

impl ReadLimit {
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

    const SAMPLE: f32 = 0.25;

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Pending(usize),
        Frames(usize),
        Eof,
        Error,
    }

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

    /// Uses real clock because virtual deadlines freeze when a producer has no timers.
    #[kithara::test(flash(false))]
    fn permanently_stalled_producer_fails_within_the_watchdog_bound() {
        let _budget = kithara_test_utils::hang::override_timeout(Duration::from_millis(50));
        let started = Instant::now();
        let panicked =
            kithara_test_utils::hang::with_expected_panic_dump_suppressed(&["no progress"], || {
                catch_unwind(AssertUnwindSafe(|| {
                    let mut audio = ScriptedReader::new([Step::Pending(usize::MAX)]);
                    let mut buf = [0.0f32; 16];
                    read_to_eof_into(&mut audio, &mut buf)
                }))
            });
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

    #[kithara::test]
    fn read_error_fails_the_workload() {
        let panicked = kithara_test_utils::hang::with_expected_panic_dump_suppressed(
            &["decode error at offset"],
            || {
                catch_unwind(AssertUnwindSafe(|| {
                    let mut audio = ScriptedReader::new([Step::Frames(4), Step::Error]);
                    let mut buf = [0.0f32; 16];
                    read_to_eof_into(&mut audio, &mut buf)
                }))
            },
        );

        let payload = panicked.expect_err("a decode error must fail the workload");
        let message = unwind_message(payload.as_ref());
        assert!(
            message.contains("decode error at offset"),
            "decode failure must name the offset: {message}",
        );
    }
}
