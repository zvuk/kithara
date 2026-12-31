use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_sample::{Sample, SamplePolicy, SampleRepr};

pub(crate) struct TypedPools<T: SampleRepr, P: 'static, const N: usize>
where
    Sample<T, P>: Send,
{
    pcm: PoolSlot<VecKey<Sample<T, P>, N>>,
}

impl<T, P, const N: usize> HasPool<VecKey<Sample<T, P>, N>> for TypedPools<T, P, N>
where
    T: SampleRepr,
    P: SamplePolicy<T>,
    Sample<T, P>: Send + 'static,
{
    fn __slot(&self) -> &PoolSlot<VecKey<Sample<T, P>, N>> {
        &self.pcm
    }
}

#[must_use]
pub(crate) fn typed_pools<T, P, const N: usize>(budget: usize) -> PoolRegion<TypedPools<T, P, N>>
where
    T: SampleRepr,
    P: SamplePolicy<T>,
    Sample<T, P>: Send + 'static,
{
    let config = PoolConfig::builder().max_buffers(32).build();
    PoolRegion::__build(OverallBudget(budget), |context| {
        Ok(TypedPools {
            pcm: context.slot(config)?,
        })
    })
    .expect("typed pool region")
}
