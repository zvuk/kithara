use kithara_platform::sync::atomic::{AtomicBool, Ordering};
use kithara_signal::AudioSpec;
use ringbuf::traits::{Consumer, Observer, Producer};

use crate::STEREO_CHANNELS;

/// Deferred format boundary queued beside a PCM intake ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatChange {
    pub spec: AudioSpec,
    pub frame: u64,
}

/// Overflow handling when a format-change ring rejects a push.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconfigurePolicy {
    /// Stop accepting and request finish.
    Finish,
    /// Stop accepting without requesting finish.
    StopAccepting,
}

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

/// Convert frame capacities into interleaved stereo sample capacities.
#[must_use]
pub fn stereo_sample_capacities(
    buffer_frames: usize,
    tick_frames: usize,
) -> Option<(usize, usize)> {
    let buffer_samples = buffer_frames.checked_mul(STEREO_CHANNELS)?;
    let tick_samples = tick_frames.checked_mul(STEREO_CHANNELS)?;
    Some((buffer_samples, tick_samples))
}

/// Best-effort interleaved stereo push into a PCM ring.
///
/// Returns `(pushed_samples, dropped_samples)` for the requested frame count.
pub fn push_stereo_interleaved<P>(
    ring: &mut P,
    frames: usize,
    left: &[f32],
    right: &[f32],
) -> (usize, usize)
where
    P: Producer<Item = f32> + Observer,
{
    let writable = frames
        .min(left.len())
        .min(right.len())
        .min(ring.vacant_len() / STEREO_CHANNELS);
    let pushed = ring.push_iter(
        left[..writable]
            .iter()
            .zip(&right[..writable])
            .flat_map(|(&left, &right)| [left, right]),
    );
    let requested = frames.saturating_mul(STEREO_CHANNELS);
    let dropped = requested.saturating_sub(pushed);
    (pushed, dropped)
}

/// Pop an even stereo sample count into `scratch`.
///
/// Returns the number of interleaved samples written.
pub fn pop_stereo_scratch<C>(ring: &mut C, scratch: &mut [f32]) -> usize
where
    C: Consumer<Item = f32> + Observer,
{
    let samples = ring.occupied_len().min(scratch.len());
    let samples = samples - samples % STEREO_CHANNELS;
    ring.pop_slice(&mut scratch[..samples])
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_test_utils::kithara;
    use ringbuf::{
        HeapRb,
        traits::{Consumer, Producer, Split},
    };

    use super::*;

    fn stereo_spec(rate: u32) -> AudioSpec {
        AudioSpec::stereo(NonZeroU32::new(rate).expect("test sample rate"))
    }

    #[kithara::test]
    fn push_stereo_interleaved_is_best_effort() {
        let (mut prod, mut cons) = HeapRb::<f32>::new(4).split();
        let left = [1.0, 2.0, 3.0];
        let right = [4.0, 5.0, 6.0];

        let (pushed, dropped) = push_stereo_interleaved(&mut prod, 3, &left, &right);
        assert_eq!((pushed, dropped), (4, 2));

        let mut out = [0.0; 4];
        assert_eq!(cons.pop_slice(&mut out), 4);
        assert_eq!(out, [1.0, 4.0, 2.0, 5.0]);
    }

    #[kithara::test]
    fn pop_stereo_scratch_keeps_even_counts() {
        let (mut prod, mut cons) = HeapRb::<f32>::new(8).split();
        assert_eq!(prod.push_slice(&[1.0, 2.0, 3.0]), 3);

        let mut scratch = [0.0; 4];
        assert_eq!(pop_stereo_scratch(&mut cons, &mut scratch), 2);
        assert_eq!(&scratch[..2], &[1.0, 2.0]);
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
    fn stereo_sample_capacities_checks_overflow() {
        assert_eq!(stereo_sample_capacities(8, 4), Some((16, 8)));
        assert_eq!(stereo_sample_capacities(usize::MAX, 1), None);
    }
}
