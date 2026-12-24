use std::marker::PhantomData;

use kithara_platform::sync::Arc;

use crate::{
    ByteBuffer, PoolConfig, PoolError, PoolStats, PooledString, PooledVec, SampleBuffer,
    pool::Core, region::BuildContext,
};

mod sealed {
    pub trait Sealed {}
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct PoolAccess {
    _private: AccessToken,
}

#[derive(Clone, Copy)]
struct AccessToken;

impl PoolAccess {
    pub(crate) const fn new() -> Self {
        Self {
            _private: AccessToken,
        }
    }
}

pub trait PoolKey: sealed::Sealed {
    type Buffer;
    #[doc(hidden)]
    type Core;
    type Item;

    #[doc(hidden)]
    fn __build(
        context: &BuildContext,
        config: PoolConfig,
        access: PoolAccess,
    ) -> Result<Self::Core, PoolError>;

    #[doc(hidden)]
    fn __get(core: &Self::Core, access: PoolAccess) -> Self::Buffer;

    #[doc(hidden)]
    fn __stats(core: &Self::Core, access: PoolAccess) -> PoolStats;
}

pub trait PoolKeyWithLen: PoolKey {
    #[doc(hidden)]
    fn __get_with_len(
        core: &Self::Core,
        len: usize,
        access: PoolAccess,
    ) -> Result<Self::Buffer, PoolError>;
}

pub struct PoolAlias<Tag, K>(PhantomData<Tag>, PhantomData<K>);

impl<Tag, K> sealed::Sealed for PoolAlias<Tag, K> where K: PoolKey {}

impl<Tag, K> PoolKey for PoolAlias<Tag, K>
where
    K: PoolKey,
{
    type Buffer = K::Buffer;
    type Core = K::Core;
    type Item = K::Item;

    fn __build(
        context: &BuildContext,
        config: PoolConfig,
        access: PoolAccess,
    ) -> Result<Self::Core, PoolError> {
        K::__build(context, config, access)
    }

    fn __get(core: &Self::Core, access: PoolAccess) -> Self::Buffer {
        K::__get(core, access)
    }

    fn __stats(core: &Self::Core, access: PoolAccess) -> PoolStats {
        K::__stats(core, access)
    }
}

impl<Tag, K> PoolKeyWithLen for PoolAlias<Tag, K>
where
    K: PoolKeyWithLen,
{
    fn __get_with_len(
        core: &Self::Core,
        len: usize,
        access: PoolAccess,
    ) -> Result<Self::Buffer, PoolError> {
        K::__get_with_len(core, len, access)
    }
}

pub struct VecKey<T, const SHARDS: usize>(PhantomData<T>);

impl<T, const SHARDS: usize> sealed::Sealed for VecKey<T, SHARDS> {}

#[doc(hidden)]
pub struct VecCore<T, const SHARDS: usize>(Arc<Core<SHARDS, Vec<T>, true>>);

impl<T, const SHARDS: usize> PoolKey for VecKey<T, SHARDS>
where
    T: Send + 'static,
{
    type Buffer = PooledVec<T, SHARDS>;
    type Core = VecCore<T, SHARDS>;
    type Item = T;

    fn __build(
        context: &BuildContext,
        config: PoolConfig,
        _access: PoolAccess,
    ) -> Result<Self::Core, PoolError> {
        context.core::<SHARDS, Vec<T>, true>(config).map(VecCore)
    }

    fn __get(core: &Self::Core, _access: PoolAccess) -> Self::Buffer {
        PooledVec::new(core.0.acquire())
    }

    fn __stats(core: &Self::Core, _access: PoolAccess) -> PoolStats {
        core.0.stats()
    }
}

impl<T, const SHARDS: usize> PoolKeyWithLen for VecKey<T, SHARDS>
where
    T: Clone + Default + Send + 'static,
{
    fn __get_with_len(
        core: &Self::Core,
        len: usize,
        access: PoolAccess,
    ) -> Result<Self::Buffer, PoolError> {
        let mut buffer = Self::__get(core, access);
        buffer.ensure_len(len)?;
        Ok(buffer)
    }
}

pub struct StringKey<const SHARDS: usize>;

impl<const SHARDS: usize> sealed::Sealed for StringKey<SHARDS> {}

#[doc(hidden)]
pub struct StringCore<const SHARDS: usize>(Arc<Core<SHARDS, String, true>>);

impl<const SHARDS: usize> PoolKey for StringKey<SHARDS> {
    type Buffer = PooledString<SHARDS>;
    type Core = StringCore<SHARDS>;
    type Item = String;

    fn __build(
        context: &BuildContext,
        config: PoolConfig,
        _access: PoolAccess,
    ) -> Result<Self::Core, PoolError> {
        context.core::<SHARDS, String, true>(config).map(StringCore)
    }

    fn __get(core: &Self::Core, _access: PoolAccess) -> Self::Buffer {
        PooledString::new(core.0.acquire())
    }

    fn __stats(core: &Self::Core, _access: PoolAccess) -> PoolStats {
        core.0.stats()
    }
}

#[doc(hidden)]
pub struct ByteCore(Arc<Core<32, Vec<u8>, false>>);

#[doc(hidden)]
pub struct SampleCore(Arc<Core<8, Vec<f32>, false>>);

impl sealed::Sealed for u8 {}

impl PoolKey for u8 {
    type Buffer = ByteBuffer;
    type Core = ByteCore;
    type Item = Self;

    fn __build(
        context: &BuildContext,
        config: PoolConfig,
        _access: PoolAccess,
    ) -> Result<Self::Core, PoolError> {
        context.core::<32, Vec<Self>, false>(config).map(ByteCore)
    }

    fn __get(core: &Self::Core, _access: PoolAccess) -> Self::Buffer {
        ByteBuffer::new(core.0.acquire())
    }

    fn __stats(core: &Self::Core, _access: PoolAccess) -> PoolStats {
        core.0.stats()
    }
}

impl PoolKeyWithLen for u8 {
    fn __get_with_len(
        core: &Self::Core,
        len: usize,
        access: PoolAccess,
    ) -> Result<Self::Buffer, PoolError> {
        let mut buffer = Self::__get(core, access);
        buffer.ensure_len(len)?;
        Ok(buffer)
    }
}

impl sealed::Sealed for f32 {}

impl PoolKey for f32 {
    type Buffer = SampleBuffer;
    type Core = SampleCore;
    type Item = Self;

    fn __build(
        context: &BuildContext,
        config: PoolConfig,
        _access: PoolAccess,
    ) -> Result<Self::Core, PoolError> {
        context.core::<8, Vec<Self>, false>(config).map(SampleCore)
    }

    fn __get(core: &Self::Core, _access: PoolAccess) -> Self::Buffer {
        SampleBuffer::new(core.0.acquire())
    }

    fn __stats(core: &Self::Core, _access: PoolAccess) -> PoolStats {
        core.0.stats()
    }
}

impl PoolKeyWithLen for f32 {
    #[inline]
    fn __get_with_len(
        core: &Self::Core,
        len: usize,
        access: PoolAccess,
    ) -> Result<Self::Buffer, PoolError> {
        let mut buffer = Self::__get(core, access);
        buffer.ensure_len(len)?;
        Ok(buffer)
    }
}
