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
