use kithara_platform::sync::atomic::{AtomicBool, Ordering};
use kithara_signal::AudioSpec;
use ringbuf::traits::Producer;

use crate::format::{FormatChange, ReconfigurePolicy};

/// Shared RT flags for a live stereo PCM intake.
#[derive(Debug)]
pub struct LiveIntakeControl {
    accepting: AtomicBool,
    finish_requested: AtomicBool,
    generation_overflowed: AtomicBool,
    writing: AtomicBool,
}

impl Default for LiveIntakeControl {
    fn default() -> Self {
        Self {
            accepting: AtomicBool::new(true),
            finish_requested: AtomicBool::new(false),
            generation_overflowed: AtomicBool::new(false),
            writing: AtomicBool::new(false),
        }
    }
}

/// Clears the intake write latch when the RT producer leaves the write path.
#[derive(Debug)]
#[must_use = "the write latch clears when this guard is dropped"]
pub struct WriteGuard<'a> {
    writing: &'a AtomicBool,
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.writing.store(false, Ordering::Release);
    }
}

impl LiveIntakeControl {
    /// Create an intake that is already accepting PCM.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop accepting PCM and request a drain-to-idle finish.
    pub fn finish(&self) {
        self.accepting.store(false, Ordering::Release);
        self.finish_requested.store(true, Ordering::Release);
    }

    /// Whether the intake still accepts PCM writes.
    #[must_use]
    pub fn is_accepting(&self) -> bool {
        self.accepting.load(Ordering::Acquire)
    }

    /// Whether finish was requested, no write is in flight, and PCM is empty.
    #[must_use]
    pub fn is_finished<F: FnOnce() -> bool>(&self, pcm_is_empty: F) -> bool {
        self.finish_requested.load(Ordering::Acquire)
            && !self.writing.load(Ordering::Acquire)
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
        self.accepting.store(false, Ordering::Release);
    }

    /// Claim the write latch for a non-empty block.
    ///
    /// `frames == 0` leaves the latch clear. A closed intake also returns `None`.
    /// The guard clears `writing` on drop.
    #[must_use]
    pub fn try_begin_write(&self, frames: usize) -> Option<WriteGuard<'_>> {
        if frames == 0 {
            return None;
        }
        self.try_enter_write()
    }

    /// Claim the write latch with a double-checked accepting load.
    ///
    /// The returned guard clears `writing` on drop.
    #[must_use]
    pub fn try_enter_write(&self) -> Option<WriteGuard<'_>> {
        if !self.is_accepting() {
            return None;
        }
        self.writing.store(true, Ordering::Release);
        if !self.is_accepting() {
            self.writing.store(false, Ordering::Release);
            return None;
        }
        Some(WriteGuard {
            writing: &self.writing,
        })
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
}
