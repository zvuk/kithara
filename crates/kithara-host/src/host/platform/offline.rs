use kithara_bufpool::HasPool;
use kithara_platform::maybe_send::MaybeSend;
use kithara_play::PlayError;

use super::Platform;
use crate::{
    HostCore, HostOwner,
    host::{
        HostConfig,
        offline::{OfflineRuntime, StartedOffline},
    },
    rt::SessionOutput,
    session::{HostRoot, RootView},
};

impl<S, O: HostOwner<S>> Platform<S, O> {
    pub(in crate::host) fn offline(
        config: HostConfig<S>,
        output: SessionOutput<S>,
        (root, view): (HostRoot, RootView),
        layer: impl FnOnce(HostCore<S, O::Deck>) -> O + MaybeSend + 'static,
    ) -> Result<StartedOffline<S, O>, PlayError>
    where
        S: HasPool<f32> + Send + Sync + 'static,
    {
        let (dispatcher, runtime) = OfflineRuntime::new(config, output, root, view, layer)?;
        Ok((dispatcher, Self::empty(), runtime))
    }
}
