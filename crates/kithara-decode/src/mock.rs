use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_signal::{I24, Sample, U24};

pub use crate::traits::DecoderMock;

pub type Key<T> = VecKey<Sample<T>, 8>;

macro_rules! typed_pools {
    ($($slot:ident: $ty:ty),+) => {
        #[derive(Pool)]
        pub struct TypedPools {
            bytes: PoolSlot<u8>,
            $($slot: PoolSlot<Key<$ty>>),+
        }

        #[must_use]
        pub fn typed_pools() -> PoolRegion<TypedPools> {
            let config = PoolConfig::builder().max_buffers(64).build();
            TypedPools::builder(OverallBudget(8 * 1024 * 1024))
                .bytes(config)$(.$slot(config))+
                .build().expect("typed pools")
        }
    };
}

typed_pools!(f32: f32, f64: f64, i8: i8, i16: i16, i24: I24, i32: i32,
    i64: i64, u8: u8, u16: u16, u24: U24, u32: u32, u64: u64);
