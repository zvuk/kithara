use std::marker::PhantomData;

use kithara_bufpool::HasPool;
use kithara_command::{Live, ScopedConfig};
use kithara_platform::{maybe_send::MaybeSend, sync::Arc};
use kithara_play::PlayError;

use super::PlatformResult;
use crate::{
    HostCore, HostOwner, HostSettings,
    output_device::RealtimeStreamConfig,
    rt::SessionOutput,
    session::{HostDispatcher, HostProtocol, HostRoot, RootView},
};

type StartedPlatform<S, O> = (
    Arc<dyn HostDispatcher<<O as HostOwner<S>>::Command>>,
    Platform<S, O>,
);

type PlatformMarker<S, O> = PhantomData<fn() -> (S, O)>;

impl<S, O: HostOwner<S>> PlatformResult<Self> for StartedPlatform<S, O> {
    fn resolve(self) -> Result<Self, PlayError> {
        Ok(self)
    }
}

pub(in crate::host) struct Platform<S, O: HostOwner<S>> {
    marker: PlatformMarker<S, O>,
}

impl<S, O: HostOwner<S>> Platform<S, O> {
    #[cfg(feature = "offline")]
    pub(in crate::host) const fn empty() -> Self {
        Self {
            marker: PhantomData,
        }
    }

    pub(in crate::host) fn realtime(
        root: HostRoot,
        view: RootView,
        stream: RealtimeStreamConfig,
        channel_config: ScopedConfig,
        output: SessionOutput<S>,
        settings: Live<HostSettings, HostProtocol>,
        layer: impl FnOnce(HostCore<S, O::Deck>) -> O + MaybeSend + 'static,
    ) -> StartedPlatform<S, O>
    where
        S: HasPool<f32> + Send + Sync + 'static,
    {
        let session = crate::session::native_engine::spawn::<S, O>(
            root,
            view,
            stream,
            channel_config,
            output,
            settings,
            move |state, inbox| layer(HostCore::new(state, inbox)),
        );
        (
            session,
            Self {
                marker: PhantomData,
            },
        )
    }
}
