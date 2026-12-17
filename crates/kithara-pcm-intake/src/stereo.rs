use ringbuf::traits::{Consumer, Observer, Producer};

/// Planar stereo channel count used by RT intake rings.
pub const STEREO_CHANNELS: usize = 2;

/// Whether `channels` matches the live stereo intake channel count.
#[must_use]
pub fn is_stereo_channels(channels: u16) -> bool {
    usize::from(channels) == STEREO_CHANNELS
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
    use kithara_test_utils::kithara;
    use ringbuf::{
        HeapRb,
        traits::{Consumer, Producer, Split},
    };

    use super::*;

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
    fn is_stereo_channels_matches_live_intake() {
        assert!(is_stereo_channels(2));
        assert!(!is_stereo_channels(1));
        assert!(!is_stereo_channels(6));
    }

    #[kithara::test]
    fn stereo_sample_capacities_checks_overflow() {
        assert_eq!(stereo_sample_capacities(8, 4), Some((16, 8)));
        assert_eq!(stereo_sample_capacities(usize::MAX, 1), None);
    }
}
