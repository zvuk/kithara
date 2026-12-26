use std::ops::{Deref, Range};

use super::StatefulError;

pub(crate) fn shape<E, B>(
    planes: &[B],
    range: &Range<usize>,
    channels: usize,
    block: usize,
) -> Result<(), StatefulError>
where
    B: Deref<Target = [E]>,
{
    if planes.len() != channels
        || range.start > range.end
        || range.len() > block
        || planes.iter().any(|p| p.get(range.clone()).is_none())
    {
        Err(StatefulError::Shape)
    } else {
        Ok(())
    }
}

pub(crate) fn channel_window_len(len: usize, channels: usize) -> Option<usize> {
    len.checked_sub(channels)?.checked_add(1)
}

pub(crate) fn validate_fraction(fraction: f64) -> Result<(), StatefulError> {
    if !(0.0..1.0).contains(&fraction) {
        return Err(StatefulError::Parameters);
    }
    Ok(())
}
