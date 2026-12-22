use super::OwnedBuffer;
use crate::PoolError;

/// A checked vector guard returned by a registered [`crate::VecKey`].
#[derive(derive_more::Debug)]
#[debug(bound(T: std::fmt::Debug))]
#[debug("{:?}", _0.value)]
pub struct PooledVec<T, const SHARDS: usize>(pub(super) OwnedBuffer<SHARDS, Vec<T>, true>);

impl<T, const SHARDS: usize> PooledVec<T, SHARDS> {
    pub(crate) const fn new(inner: OwnedBuffer<SHARDS, Vec<T>, true>) -> Self {
        Self(inner)
    }

    /// Append elements under the region budget.
    ///
    /// # Errors
    ///
    /// Returns an error when capacity overflows, exceeds the region budget,
    /// or cannot be allocated.
    pub fn try_extend<I>(&mut self, values: I) -> Result<(), PoolError>
    where
        I: IntoIterator<Item = T>,
    {
        self.0.try_extend(values)
    }

    delegate::delegate! {
        to self.0 {
            /// Return the allocated element capacity.
            #[must_use]
            pub fn capacity(&self) -> usize;
            /// Remove every element while retaining capacity.
            pub fn clear(&mut self);
            /// Append one element under the region budget.
            ///
            /// # Errors
            ///
            /// Returns an error when capacity overflows, exceeds the region budget,
            /// or cannot be allocated.
            pub fn try_push(&mut self, value: T) -> Result<(), PoolError>;
            /// Reserve room for `additional` elements without changing length.
            ///
            /// # Errors
            ///
            /// Returns an error if capacity overflows or exceeds the pool budget.
            pub fn try_reserve(&mut self, additional: usize) -> Result<(), PoolError>;
            /// Grow to at least `min_len` default elements under the region budget.
            ///
            /// # Errors
            ///
            /// Returns an error when capacity overflows, exceeds the region budget,
            /// or cannot be allocated.
            pub fn ensure_len(&mut self, min_len: usize) -> Result<(), PoolError>
            where
                T: Clone + Default,;
        }
    }
}

impl<T, const SHARDS: usize> std::ops::Deref for PooledVec<T, SHARDS> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        &self.0.value
    }
}

impl<T, const SHARDS: usize> std::ops::DerefMut for PooledVec<T, SHARDS> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0.value
    }
}
