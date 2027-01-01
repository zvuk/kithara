use kithara_platform::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// One admission latch for PCM, markers and terminal drain.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct LiveIntakeControl {
    published: AtomicU64,
    state: AtomicU8,
}

pub(super) struct WriteGuard<'writer>(&'writer AtomicU8);

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.0
            .fetch_and(!LiveIntakeControl::WRITING, Ordering::Release);
    }
}

impl LiveIntakeControl {
    const CLOSED: u8 = 2;
    const FORMAT_OVERFLOW: u8 = 4;
    const WRITING: u8 = 1;

    /// Close admission. An active writer retains its claim.
    pub fn finish(&self) {
        self.state.fetch_or(Self::CLOSED, Ordering::AcqRel);
    }

    pub(super) fn format_overflow(&self) {
        self.state
            .fetch_or(Self::CLOSED | Self::FORMAT_OVERFLOW, Ordering::AcqRel);
    }

    /// Return the number of complete frames that entered the ring.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.published.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn is_accepting(&self) -> bool {
        self.state.load(Ordering::Acquire) & Self::CLOSED == 0
    }

    pub(super) fn is_finished(&self, consumed: u64) -> bool {
        let state = self.state.load(Ordering::Acquire);
        state & (Self::CLOSED | Self::WRITING) == Self::CLOSED && self.frames() == consumed
    }

    #[must_use]
    pub fn is_generation_overflowed(&self) -> bool {
        self.state.load(Ordering::Acquire) & Self::FORMAT_OVERFLOW != 0
    }

    pub(super) fn publish(&self, frames: u64) {
        self.published.store(frames, Ordering::Release);
    }

    pub(super) fn try_enter_write(&self) -> Option<WriteGuard<'_>> {
        self.state
            .compare_exchange(0, Self::WRITING, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| WriteGuard(&self.state))
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::LiveIntakeControl;

    #[kithara::test]
    fn finish_waits_for_the_claimed_write_and_its_frames() {
        let control = LiveIntakeControl::default();
        let guard = control.try_enter_write().expect("admitted");
        assert!(control.try_enter_write().is_none());
        control.finish();
        assert!(!control.is_accepting());
        assert!(!control.is_finished(0));
        control.publish(1);
        drop(guard);
        assert!(!control.is_finished(0));
        assert!(control.is_finished(1));
        assert!(control.try_enter_write().is_none());
    }

    #[kithara::test(cfg(not(target_arch = "wasm32")))]
    fn concurrent_write_admission_and_finish_never_drop_published_block() {
        use kithara_platform::{sync::Arc, thread};

        const RACES: usize = 64;
        for _ in 0..RACES {
            let control = Arc::new(LiveIntakeControl::default());

            let producer_control = Arc::clone(&control);
            let producer = thread::spawn(move || {
                let Some(guard) = producer_control.try_enter_write() else {
                    return false;
                };
                producer_control.publish(1);
                drop(guard);
                true
            });

            control.finish();
            let observed_empty_finish = control.is_finished(0);

            let admitted = producer.join().expect("producer thread");
            if admitted {
                assert!(
                    !observed_empty_finish,
                    "finish must not observe empty PCM when a write was admitted"
                );
                assert_eq!(control.frames(), 1);
            }
            assert!(control.is_finished(u64::from(admitted)));
        }
    }
}
