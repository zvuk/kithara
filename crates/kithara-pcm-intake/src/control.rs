use kithara_platform::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use kithara_signal::AudioSpec;
use ringbuf::traits::Producer;

use crate::format::{FormatChange, ReconfigurePolicy};

/// Shared RT flags for a live stereo PCM intake.
#[derive(Debug)]
pub struct LiveIntakeControl {
    generation_overflowed: AtomicBool,
    state: AtomicU8,
}

impl Default for LiveIntakeControl {
    fn default() -> Self {
        Self {
            generation_overflowed: AtomicBool::new(false),
            state: AtomicU8::new(Self::STATE_ACCEPTING),
        }
    }
}

/// Clears the intake write latch when the RT producer leaves the write path.
#[derive(Debug)]
#[must_use = "the write latch clears when this guard is dropped"]
pub struct WriteGuard<'a> {
    state: &'a AtomicU8,
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.state
            .fetch_and(!LiveIntakeControl::STATE_WRITING, Ordering::Release);
    }
}

impl LiveIntakeControl {
    const STATE_ACCEPTING: u8 = 1 << 0;
    const STATE_FINISH_REQUESTED: u8 = 1 << 1;
    const STATE_WRITING: u8 = 1 << 2;

    /// Create an intake that is already accepting PCM.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop accepting PCM and request a drain-to-idle finish.
    pub fn finish(&self) {
        self.update_state(|state| {
            Some((state & !Self::STATE_ACCEPTING) | Self::STATE_FINISH_REQUESTED)
        });
    }

    /// Whether the intake still accepts PCM writes.
    #[must_use]
    pub fn is_accepting(&self) -> bool {
        (self.state.load(Ordering::Acquire) & Self::STATE_ACCEPTING) != 0
    }

    /// Whether finish was requested, no write is in flight, and PCM is empty.
    #[must_use]
    pub fn is_finished<F: FnOnce() -> bool>(&self, pcm_is_empty: F) -> bool {
        let state = self.state.load(Ordering::Acquire);
        (state & Self::STATE_FINISH_REQUESTED) != 0
            && (state & Self::STATE_WRITING) == 0
            && pcm_is_empty()
    }

    /// Whether a format-change ring overflow stopped the intake.
    #[must_use]
    pub fn is_generation_overflowed(&self) -> bool {
        self.generation_overflowed.load(Ordering::Acquire)
    }

    /// Return `spec` when it differs from `current` and the intake still accepts PCM.
    ///
    /// `None` means the caller returns without queueing a boundary or waking.
    /// Callers that receive `Some` build the [`crate::FormatChange`] from their
    /// frame cursor, call [`Self::reconfigure`], publish `spec` only when that
    /// returns `true`, and wake after the attempt, including overflow.
    #[must_use]
    pub fn format_boundary(&self, current: AudioSpec, spec: AudioSpec) -> Option<AudioSpec> {
        if spec == current || !self.is_accepting() {
            return None;
        }
        Some(spec)
    }

    /// Queue a format boundary, or apply `policy` when the ring is full.
    ///
    /// Returns `true` when the change was queued.
    pub fn reconfigure<P>(
        &self,
        formats: &mut P,
        change: FormatChange,
        policy: ReconfigurePolicy,
    ) -> bool
    where
        P: Producer<Item = FormatChange>,
    {
        if !self.is_accepting() {
            return false;
        }
        if formats.try_push(change).is_err() {
            self.generation_overflowed.store(true, Ordering::Release);
            match policy {
                ReconfigurePolicy::Finish => self.finish(),
                ReconfigurePolicy::StopAccepting => self.stop_accepting(),
            }
            false
        } else {
            true
        }
    }

    /// Stop accepting PCM without requesting finish.
    pub fn stop_accepting(&self) {
        self.state
            .fetch_and(!Self::STATE_ACCEPTING, Ordering::AcqRel);
    }

    /// Claim the write latch for a non-empty block.
    ///
    /// `frames == 0` leaves the latch clear. A closed intake also returns `None`.
    /// The guard clears `STATE_WRITING` on drop.
    #[must_use]
    pub fn try_begin_write(&self, frames: usize) -> Option<WriteGuard<'_>> {
        if frames == 0 {
            return None;
        }
        self.try_enter_write()
    }

    /// Atomically claim the write latch while the intake is accepting and idle.
    ///
    /// Serializes with [`Self::finish`] and [`Self::stop_accepting`] on a
    /// single atomic state word. The returned guard clears `STATE_WRITING` on
    /// drop.
    #[must_use]
    pub fn try_enter_write(&self) -> Option<WriteGuard<'_>> {
        self.update_state(|state| {
            ((state & Self::STATE_ACCEPTING) != 0 && (state & Self::STATE_WRITING) == 0)
                .then_some(state | Self::STATE_WRITING)
        })
        .then(|| WriteGuard { state: &self.state })
    }

    fn update_state(&self, mut next: impl FnMut(u8) -> Option<u8>) -> bool {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            let Some(updated) = next(current) else {
                return false;
            };
            match self.state.compare_exchange_weak(
                current,
                updated,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_test_utils::kithara;
    use ringbuf::{HeapRb, traits::Split};

    use super::*;

    fn stereo_spec(rate: u32) -> AudioSpec {
        AudioSpec::stereo(NonZeroU32::new(rate).expect("test sample rate"))
    }

    #[kithara::test]
    fn format_boundary_requires_a_new_spec_while_accepting() {
        let control = LiveIntakeControl::new();
        let current = stereo_spec(48_000);
        let next = stereo_spec(44_100);
        assert_eq!(control.format_boundary(current, current), None);
        assert_eq!(control.format_boundary(current, next), Some(next));
        control.finish();
        assert_eq!(control.format_boundary(current, next), None);
    }

    #[kithara::test]
    fn try_begin_write_rejects_empty_blocks() {
        let control = LiveIntakeControl::new();
        assert!(control.try_begin_write(0).is_none());
        let guard = control.try_begin_write(1).expect("accepting write");
        drop(guard);
        control.finish();
        assert!(control.try_begin_write(1).is_none());
    }

    #[kithara::test]
    fn live_intake_try_enter_write_finish_and_is_finished() {
        let control = LiveIntakeControl::new();
        let guard = control.try_enter_write().expect("accepting write");
        assert!(!control.is_finished(|| panic!("must not check pcm before finish")));
        control.finish();
        assert!(!control.is_accepting());
        assert!(!control.is_finished(|| panic!("must not check pcm while writing")));
        drop(guard);
        assert!(control.is_finished(|| true));
        assert!(!control.is_finished(|| false));
    }

    #[kithara::test]
    fn live_intake_reconfigure_applies_overflow_policy() {
        let control = LiveIntakeControl::new();
        let (mut formats, _cons) = HeapRb::<FormatChange>::new(1).split();
        let first = FormatChange {
            spec: stereo_spec(48_000),
            frame: 0,
        };
        let second = FormatChange {
            spec: stereo_spec(44_100),
            frame: 10,
        };

        assert!(control.reconfigure(&mut formats, first, ReconfigurePolicy::Finish));
        assert!(!control.reconfigure(&mut formats, second, ReconfigurePolicy::Finish));
        assert!(control.is_generation_overflowed());
        assert!(!control.is_accepting());
        assert!(control.is_finished(|| true));

        let control = LiveIntakeControl::new();
        let (mut formats, _cons) = HeapRb::<FormatChange>::new(1).split();
        assert!(control.reconfigure(&mut formats, first, ReconfigurePolicy::StopAccepting));
        assert!(!control.reconfigure(&mut formats, second, ReconfigurePolicy::StopAccepting));
        assert!(control.is_generation_overflowed());
        assert!(!control.is_accepting());
        assert!(!control.is_finished(|| panic!("must not check pcm when not finished")));
    }

    #[kithara::test]
    fn write_admission_serializes_with_stop_and_finish() {
        let control = LiveIntakeControl::new();
        let guard = control.try_enter_write().expect("first write admitted");
        assert!(control.try_enter_write().is_none());

        control.stop_accepting();
        assert!(!control.is_accepting());
        assert!(!control.is_finished(|| panic!("must not finish before finish()")));

        control.finish();
        assert!(!control.is_finished(|| panic!("must not finish while guard is held")));

        drop(guard);
        assert!(control.is_finished(|| true));
        assert!(control.try_enter_write().is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[kithara::test]
    fn concurrent_write_admission_and_finish_never_drop_published_block() {
        use kithara_platform::{sync::Arc, thread};

        for _ in 0..64 {
            let control = Arc::new(LiveIntakeControl::new());
            let published = Arc::new(AtomicBool::new(false));

            let producer_control = Arc::clone(&control);
            let producer_published = Arc::clone(&published);
            let producer = thread::spawn(move || {
                let Some(guard) = producer_control.try_enter_write() else {
                    return false;
                };
                producer_published.store(true, Ordering::Release);
                drop(guard);
                true
            });

            control.finish();
            let observed_empty_finish = control.is_finished(|| !published.load(Ordering::Acquire));

            let admitted = producer.join().expect("producer thread");
            if admitted {
                assert!(
                    !observed_empty_finish,
                    "finish must not observe empty PCM when a write was admitted"
                );
                assert!(published.load(Ordering::Acquire));
            }
            assert!(control.is_finished(|| true));
        }
    }
}
