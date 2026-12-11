use kithara::{
    host::{Host, HostConfig, HostCore, HostSettings},
    link::{LinkedConfig, LinkedFactory, LinkedHost, LinkedHostConfig, LinkedHostDeck},
    play::{PlayError, PlayerFactory},
    queue::Queue,
};

use crate::pools::FfiPools;

pub(crate) type FfiHost =
    Host<FfiPools, LinkedHost<FfiPools, HostCore<FfiPools, LinkedHostDeck<FfiPools>>>>;
pub(crate) type FfiQueue = Queue<FfiPools, LinkedFactory<PlayerFactory>>;

pub(crate) fn host(config: HostConfig<FfiPools>) -> Result<FfiHost, PlayError> {
    FfiHost::layered(config, |core| {
        LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
    })
}

pub(crate) fn factory(settings: HostSettings) -> LinkedFactory<PlayerFactory> {
    LinkedFactory::new(
        LinkedConfig::builder()
            .inner(PlayerFactory)
            .trajectory(settings.trajectory())
            .build(),
    )
}
