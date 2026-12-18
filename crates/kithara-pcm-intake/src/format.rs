use std::num::NonZeroU64;

use kithara_signal::AudioSpec;
use ringbuf::traits::Consumer;

use crate::stereo::STEREO_CHANNELS;

/// Deferred format boundary queued beside a PCM intake ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatChange {
    pub spec: AudioSpec,
    pub frame: u64,
}

/// Peekable deferred format-change consumer beside a PCM intake ring.
#[derive(Debug)]
pub struct FormatQueue<C> {
    formats: C,
    pending: Option<FormatChange>,
}

impl<C> FormatQueue<C>
where
    C: Consumer<Item = FormatChange>,
{
    /// Create a queue with no pending format change.
    #[must_use]
    pub fn new(formats: C) -> Self {
        Self {
            formats,
            pending: None,
        }
    }

    /// Discard the pending change after it has been applied.
    pub fn clear(&mut self) {
        self.pending = None;
    }

    fn peek(&mut self) -> Option<FormatChange> {
        if self.pending.is_none() {
            self.pending = self.formats.try_pop();
        }
        self.pending
    }

    /// Return a due format change, retaining it until successful application and `clear`.
    #[must_use]
    pub fn due_format(&mut self, current_frame: u64) -> Option<FormatChange> {
        self.peek().filter(|change| change.frame <= current_frame)
    }

    /// Borrow whole stereo frames up to the nearest format, positive bound, or PCM end.
    /// An empty span can indicate a pending boundary; it does not consume PCM or the change.
    pub fn next_span<'a>(
        &mut self,
        pcm: &'a [f32],
        current_frame: u64,
        bound: Option<NonZeroU64>,
    ) -> &'a [f32] {
        if pcm.len() < STEREO_CHANNELS {
            return &[];
        }
        let mut take = pcm.len() / STEREO_CHANNELS;
        if let Some(bound) = bound {
            take = take.min(usize::try_from(bound.get()).unwrap_or(usize::MAX));
        }
        if let Some(change) = self.peek() {
            let distance =
                usize::try_from(change.frame.saturating_sub(current_frame)).unwrap_or(usize::MAX);
            take = take.min(distance);
        }
        let end = take * STEREO_CHANNELS;
        &pcm[..end]
    }
}

/// Overflow handling when a format-change ring rejects a push.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconfigurePolicy {
    /// Stop accepting and request finish.
    Finish,
    /// Stop accepting without requesting finish.
    StopAccepting,
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use kithara_test_utils::kithara;
    use ringbuf::{
        HeapRb,
        traits::{Producer, Split},
    };

    use super::*;

    fn stereo_spec(rate: u32) -> AudioSpec {
        AudioSpec::stereo(NonZeroU32::new(rate).expect("test sample rate"))
    }

    #[kithara::test]
    fn format_queue_peeks_until_cleared() {
        let (mut prod, cons) = HeapRb::<FormatChange>::new(2).split();
        let first = FormatChange {
            spec: stereo_spec(48_000),
            frame: 0,
        };
        let second = FormatChange {
            spec: stereo_spec(44_100),
            frame: 10,
        };
        assert!(prod.try_push(first).is_ok());
        assert!(prod.try_push(second).is_ok());

        let mut queue = FormatQueue::new(cons);
        assert_eq!(queue.peek(), Some(first));
        assert_eq!(queue.peek(), Some(first));
        queue.clear();
        assert_eq!(queue.peek(), Some(second));
        queue.clear();
        assert_eq!(queue.peek(), None);
    }

    #[kithara::test]
    fn format_queue_due_format_keeps_future_changes_pending() {
        let (mut prod, cons) = HeapRb::<FormatChange>::new(2).split();
        let at_zero = FormatChange {
            spec: stereo_spec(48_000),
            frame: 0,
        };
        let at_ten = FormatChange {
            spec: stereo_spec(44_100),
            frame: 10,
        };
        assert!(prod.try_push(at_zero).is_ok());
        assert!(prod.try_push(at_ten).is_ok());

        let mut queue = FormatQueue::new(cons);
        assert_eq!(queue.due_format(0), Some(at_zero));
        queue.clear();
        assert_eq!(queue.due_format(9), None);
        assert_eq!(queue.due_format(10), Some(at_ten));
    }

    #[kithara::test]
    fn next_span_ends_at_earliest_boundary() {
        let (mut prod, cons) = HeapRb::<FormatChange>::new(1).split();
        assert!(
            prod.try_push(FormatChange {
                spec: stereo_spec(48_000),
                frame: 4,
            })
            .is_ok()
        );

        let mut queue = FormatQueue::new(cons);
        let pcm = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        assert_eq!(queue.next_span(&pcm, 0, None), &pcm[..8]);
        assert_eq!(queue.next_span(&pcm, 2, None), &pcm[..4]);
        assert_eq!(queue.next_span(&pcm, 0, NonZeroU64::new(1)), &pcm[..2]);
        assert_eq!(queue.next_span(&pcm[..2], 0, None), &pcm[..2]);
    }

    #[kithara::test]
    fn next_span_drains_odd_remainder_and_due_boundary() {
        let (mut prod, cons) = HeapRb::<FormatChange>::new(1).split();
        assert!(
            prod.try_push(FormatChange {
                spec: stereo_spec(48_000),
                frame: 0,
            })
            .is_ok()
        );

        let mut queue = FormatQueue::new(cons);
        assert!(queue.next_span(&[1.0], 0, None).is_empty());
        assert!(queue.next_span(&[1.0, 2.0], 0, None).is_empty());
    }

    #[kithara::test]
    fn next_span_matches_frame_boundary_limits() {
        let (mut prod, cons) = HeapRb::<FormatChange>::new(1).split();
        let mut queue = FormatQueue::new(cons);
        let pcm = [0.0; 16];
        assert_eq!(queue.next_span(&pcm, 0, None).len() / 2, 8);
        assert!(
            prod.try_push(FormatChange {
                spec: stereo_spec(48_000),
                frame: 10,
            })
            .is_ok()
        );
        for (frame, expected) in [(0, 8), (4, 6), (10, 0), (12, 0)] {
            assert_eq!(queue.next_span(&pcm, frame, None).len() / 2, expected);
        }
        queue.clear();
        assert!(
            prod.try_push(FormatChange {
                spec: stereo_spec(48_000),
                frame: u64::MAX,
            })
            .is_ok()
        );
        assert_eq!(queue.next_span(&pcm, 0, NonZeroU64::new(u64::MAX)), &pcm);
    }

    #[kithara::test]
    fn a_format_published_between_reads_preserves_pending_and_pcm() {
        let (mut prod, cons) = HeapRb::<FormatChange>::new(1).split();
        let mut queue = FormatQueue::new(cons);
        let pcm = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(queue.due_format(u64::MAX), None);
        let change = FormatChange {
            spec: stereo_spec(44_100),
            frame: u64::MAX,
        };
        assert!(prod.try_push(change).is_ok());
        assert!(queue.next_span(&pcm, u64::MAX, None).is_empty());
        assert_eq!(queue.due_format(u64::MAX), Some(change));
        assert_eq!(queue.due_format(u64::MAX), Some(change));
        queue.clear();
        let span = queue.next_span(&pcm, u64::MAX, None);
        assert_eq!(span, &pcm);
        let frames = u64::try_from(span.len() / 2).expect("two stereo frames fit in u64");
        assert_eq!(u64::MAX.checked_add(frames), None);
    }

    #[kithara::test]
    fn next_span_keeps_pcm_order_and_even_counts() {
        let (_, cons) = HeapRb::<FormatChange>::new(1).split();
        let mut queue = FormatQueue::new(cons);
        let pcm = [0.0, 1.0, 2.0, 3.0, 4.0];
        assert_eq!(queue.next_span(&pcm, 0, None), &[0.0, 1.0, 2.0, 3.0]);
    }
}
