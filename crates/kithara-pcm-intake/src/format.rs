use kithara_signal::AudioSpec;
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Producer, Split},
};

/// Independent capacity for format changes and frame positions.
/// Queue both kinds in ascending frame order. Equal positions are valid.
#[non_exhaustive]
pub struct MarkerWriter {
    formats: HeapProd<(u64, AudioSpec)>,
    positions: HeapProd<u64>,
    last_position: Option<u64>,
}

#[non_exhaustive]
pub struct MarkerReader {
    formats: HeapCons<(u64, AudioSpec)>,
    positions: HeapCons<u64>,
}

impl MarkerWriter {
    /// Allocate both rings before the first callback.
    #[must_use]
    pub fn channel(formats: usize, positions: usize) -> (Self, MarkerReader) {
        let (formats, changes) = HeapRb::new(formats).split();
        let (positions, splits) = HeapRb::new(positions).split();
        (
            Self {
                formats,
                positions,
                last_position: None,
            },
            MarkerReader {
                formats: changes,
                positions: splits,
            },
        )
    }

    /// # Errors
    /// Return the rejected change when the format ring is full.
    pub fn try_format(&mut self, frame: u64, spec: AudioSpec) -> Result<(), (u64, AudioSpec)> {
        self.formats.try_push((frame, spec))
    }

    /// Keep one split per accepted frame position.
    /// # Errors
    /// Return the position when the split ring is full.
    pub fn try_split(&mut self, frame: u64) -> Result<(), u64> {
        if self.last_position != Some(frame) {
            self.positions.try_push(frame)?;
            self.last_position = Some(frame);
        }
        Ok(())
    }
}

impl Iterator for MarkerReader {
    type Item = (u64, Option<AudioSpec>);

    fn next(&mut self) -> Option<Self::Item> {
        // Observe one publication before comparing the two ring heads.
        if self.formats.first().is_none() && self.positions.first().is_none() {
            return None;
        }
        if let Some((frame, _)) = self.formats.first()
            && self.positions.first().is_none_or(|at| frame <= at)
        {
            return self.formats.try_pop().map(|(at, spec)| (at, Some(spec)));
        }
        self.positions.try_pop().map(|at| (at, None))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_test_utils::kithara;

    use super::{AudioSpec, MarkerWriter};

    fn stereo() -> AudioSpec {
        const RATE: u32 = 44_100;
        AudioSpec::stereo(NonZeroU32::new(RATE).expect("rate"))
    }

    #[kithara::test]
    fn positions_share_a_timeline_and_have_separate_capacity() {
        const POSITIONS: usize = 2;
        let (mut tx, mut rx) = MarkerWriter::channel(1, POSITIONS);
        let spec = stereo();
        assert!(tx.try_split(1).is_ok());
        assert!(tx.try_format(2, spec).is_ok());
        assert!(tx.try_format(3, spec).is_err());
        assert!(tx.try_split(2).is_ok());
        assert!(tx.try_split(2).is_ok());
        assert!(tx.try_split(3).is_err());
        assert_eq!(rx.next(), Some((1, None)));
        assert_eq!(rx.next(), Some((2, Some(spec))));
        assert_eq!(rx.next(), Some((2, None)));
        assert_eq!(rx.next(), None);
        assert!(tx.try_split(3).is_ok());
        assert_eq!(rx.next(), Some((3, None)));
    }

    #[kithara::test(cfg(not(target_arch = "wasm32")))]
    fn interleaved_publications_keep_their_order_across_threads() {
        use kithara_platform::thread;

        const BATCH: usize = 32;
        let (mut tx, mut rx) = MarkerWriter::channel(BATCH, BATCH);
        let spec = stereo();
        let producer = thread::spawn(move || {
            for i in 0..u64::try_from(BATCH).expect("batch") {
                assert!(tx.try_format(2 * i, spec).is_ok());
                assert!(tx.try_split(2 * i + 1).is_ok());
                thread::yield_now();
            }
        });
        let mut frames = Vec::new();
        for _ in 0..BATCH {
            frames.extend(rx.by_ref());
            thread::yield_now();
        }
        producer.join().expect("producer");
        frames.extend(rx);
        assert_eq!(frames.len(), 2 * BATCH);
        assert!(
            frames
                .iter()
                .map(|(at, _)| *at)
                .eq(0..u64::try_from(2 * BATCH).expect("markers"))
        );
    }
}
