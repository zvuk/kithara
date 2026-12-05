use kithara::queue::Queue;

use crate::pools::FfiPools;

pub(crate) type FfiHost = kithara::host::Host<
    FfiPools,
    kithara::link::LinkedHost<
        FfiPools,
        kithara::host::HostCore<FfiPools, kithara::link::LinkedHostDeck<FfiPools>>,
    >,
>;
pub(crate) type FfiQueue =
    Queue<FfiPools, kithara::link::LinkedFactory<kithara::play::PlayerFactory>>;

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
