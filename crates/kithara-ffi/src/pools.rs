use kithara::{
    assets::AssetStore,
    bufpool::{OverallBudget, Pool, PoolConfig, PoolError, PoolRegion, PoolSlot},
    play::{PlayWorker, PlaybackResamplerBackend, ResourceConfig},
    queue::{Queue, QueueControl, TrackSource},
};

use crate::consts;

/// Buffer pools owned by one FFI engine composition root.
#[derive(Pool)]
pub struct FfiPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

/// Concrete buffer-pool facade used by FFI player surfaces.
pub type Pools = PoolRegion<FfiPools>;

pub(crate) type FfiStore = AssetStore<FfiPools>;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) type FfiHost = kithara::host::Host<
    FfiPools,
    kithara::link::LinkedHost<
        FfiPools,
        kithara::host::HostCore<FfiPools, kithara::link::LinkedHostDeck<FfiPools>>,
    >,
>;
#[cfg(target_arch = "wasm32")]
pub(crate) type FfiHost = kithara::host::Host<FfiPools>;
pub(crate) type FfiWorker = PlayWorker<FfiPools>;
pub(crate) type FfiResourceConfig<B = PlaybackResamplerBackend> = ResourceConfig<FfiPools, B>;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) type FfiQueue =
    Queue<FfiPools, kithara::link::LinkedFactory<kithara::play::PlayerFactory>>;
#[cfg(target_arch = "wasm32")]
pub(crate) type FfiQueue = Queue<FfiPools>;
pub(crate) type FfiQueueControl = QueueControl<FfiPools>;
pub(crate) type FfiTrackSource = TrackSource<FfiPools>;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn host(
    config: kithara::host::HostConfig<FfiPools>,
) -> Result<FfiHost, kithara::play::PlayError> {
    FfiHost::layered(config, |core| {
        kithara::link::LinkedHost::new(
            kithara::link::LinkedHostConfig::builder()
                .inner(core)
                .build(),
        )
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn factory(
    settings: kithara::host::HostSettings,
) -> kithara::link::LinkedFactory<kithara::play::PlayerFactory> {
    kithara::link::LinkedFactory::new(
        kithara::link::LinkedConfig::builder()
            .inner(kithara::play::PlayerFactory)
            .trajectory(settings.trajectory())
            .build(),
    )
}

/// Build one explicitly registered FFI pool region.
///
/// # Errors
/// Returns an error when pool configuration or initial allocation fails.
pub fn build() -> Result<Pools, PoolError> {
    FfiPools::builder(OverallBudget(consts::OVERALL_BYTES))
        .bytes(
            PoolConfig::builder()
                .initial_buffers(0)
                .max_buffers(consts::BYTE_MAX_BUFFERS)
                .max_retained_capacity(consts::BYTE_MAX_RETAINED_CAPACITY)
                .build(),
        )
        .samples(
            PoolConfig::builder()
                .initial_buffers(consts::INITIAL_SAMPLE_BUFFERS)
                .initial_capacity(consts::INITIAL_SAMPLE_CAPACITY)
                .max_buffers(consts::SAMPLE_MAX_BUFFERS)
                .max_retained_capacity(consts::SAMPLE_MAX_RETAINED_CAPACITY)
                .build(),
        )
        .build()
}
