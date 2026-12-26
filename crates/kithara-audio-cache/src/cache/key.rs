use kithara_bufpool::{HasPool, PoolKey, PoolRegion, VecKey};
use kithara_sample::{Sample, SamplePolicy, SampleRepr};
use kithara_signal::PlaneStorage;

use crate::CacheError;

/// Registered pool key backing fixed-size planar audio pages.
pub trait PageKey<S>: PoolKey
where
    Self::Buffer: PlaneStorage,
{
    /// Allocate a page initialized to equilibrium.
    /// # Errors
    /// Returns an error for an invalid sample policy or pool exhaustion.
    fn allocate_page(pools: &PoolRegion<S>, samples: usize) -> Result<Self::Buffer, CacheError>;
}

impl<S: HasPool<Self>> PageKey<S> for f32 {
    fn allocate_page(pools: &PoolRegion<S>, samples: usize) -> Result<Self::Buffer, CacheError> {
        let mut page = pools
            .get_with_len::<Self>(samples)
            .map_err(|_| CacheError::Budget)?;
        page.truncate(samples);
        page.shrink_to_fit();
        page.fill(0.0);
        Ok(page)
    }
}

impl<S, T: SampleRepr, P: SamplePolicy<T>, const N: usize> PageKey<S> for VecKey<Sample<T, P>, N>
where
    Sample<T, P>: Send,
    S: HasPool<Self>,
{
    fn allocate_page(pools: &PoolRegion<S>, samples: usize) -> Result<Self::Buffer, CacheError> {
        let mut page = pools.get::<Self>();
        let silence = Sample::<T, P>::silence().map_err(|_| CacheError::Sample)?;
        page.grow(samples, silence)
            .map_err(|_| CacheError::Budget)?;
        Ok(page)
    }
}
