use crate::DfdSlice;

/// Shared DFD heads from one reader. Each [`DfdSlice`] keeps its source offset.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct DfdClip {
    pub(super) slices: Vec<DfdSlice>,
}

impl DfdClip {
    /// Slice at `index` in request order.
    #[must_use]
    pub fn slice(&self, index: usize) -> Option<&DfdSlice> {
        self.slices.get(index)
    }
}

impl From<DfdClip> for Vec<DfdSlice> {
    fn from(clip: DfdClip) -> Self {
        clip.slices
    }
}
