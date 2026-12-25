use std::ops::{Deref, Range};

use kithara_sample::{Sample, SamplePolicy};

use super::{StatefulError, StatefulSample};

pub(crate) fn shape<T, P, B>(
    planes: &[B],
    range: &Range<usize>,
    channels: usize,
    block: usize,
) -> Result<(), StatefulError>
where
    T: StatefulSample,
    P: SamplePolicy<T>,
    B: Deref<Target = [Sample<T, P>]>,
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
