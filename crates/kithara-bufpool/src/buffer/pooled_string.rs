use super::OwnedBuffer;
use crate::PoolError;

#[derive(derive_more::Debug)]
#[debug("{:?}", _0.value)]
pub struct PooledString<const SHARDS: usize>(pub(super) OwnedBuffer<SHARDS, String, true>);

impl<const SHARDS: usize> PooledString<SHARDS> {
    pub(crate) const fn new(inner: OwnedBuffer<SHARDS, String, true>) -> Self {
        Self(inner)
    }

    delegate::delegate! {
        to self.0 {
            #[must_use]
            pub fn capacity(&self) -> usize;
            pub fn clear(&mut self);
            /// # Errors
            ///
            /// Returns an error when capacity overflows, exceeds the region budget,
            /// or cannot be allocated.
            pub fn try_push_str(&mut self, content: &str) -> Result<(), PoolError>;
        }
    }
}

impl<const SHARDS: usize> std::ops::Deref for PooledString<SHARDS> {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0.value
    }
}
