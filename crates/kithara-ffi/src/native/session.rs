use std::sync::OnceLock;

use kithara::{
    host::{HostConfig, HostOwned, HostSettingsControl},
    platform::{CancelScope, sync::Mutex},
    play::{DeckControl, HostedDeck, PlayError, PlayWorkerConfig},
};

use crate::{
    player::AudioPlayer,
    pools::{FfiHost, FfiPools, FfiWorker, Pools},
    types::{FfiDuckingMode, FfiError},
};

struct SessionShutdown(CancelScope);

impl Drop for SessionShutdown {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Process-wide native audio Host paired with the play worker shared by its
/// dispatcher and every attached queue. Field order drops `host` before
/// cancelling and dropping `worker`.
struct SessionHost {
    host: FfiHost,
    _shutdown: SessionShutdown,
    worker: FfiWorker,
}

impl SessionHost {
    fn new(config: HostConfig<FfiPools>, pools: Pools) -> Result<Self, PlayError> {
        let host = FfiHost::new(config)?;
        let shutdown = CancelScope::new(None);
        let worker = FfiWorker::new(
            PlayWorkerConfig::builder(pools)
                .cancel(shutdown.token().child())
                .runtime(Some(crate::FFI_RUNTIME.clone()))
                .build(),
        );
        Ok(Self {
            host,
            _shutdown: SessionShutdown(shutdown),
            worker,
        })
    }
}

static HOST: OnceLock<Mutex<Option<SessionHost>>> = OnceLock::new();

#[cfg(all(test, feature = "mock"))]
pub(crate) mod mock {
    use kithara::{
        output::{
            OfflineRenderError, OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError,
        },
        platform::CancelToken,
        signal::AudioSpec,
    };

    use super::{HostConfig, HostSettingsControl, SessionHost, host};

    struct Discard;

    impl RenderSink for Discard {
        fn write(&mut self, _: &[f32]) -> Result<(), RenderSinkError> {
            Ok(())
        }
    }

    pub(crate) fn offline() {
        let mut slot = host()
            .try_lock()
            .expect("the process Host fixture is uncontended");
        assert!(
            slot.is_none(),
            "the fixture starts before a process Host exists"
        );
        let pools = crate::pools::build().expect("FFI pools");
        let config = HostConfig::offline(pools.clone()).build();
        *slot = Some(SessionHost::new(config, pools).expect("offline FFI Host"));
    }

    pub(crate) fn render(
        frames: std::ops::Range<u64>,
        cancel: &CancelToken,
    ) -> Result<(), OfflineRenderError> {
        let mut slot = host()
            .try_lock()
            .expect("the process Host fixture is uncontended");
        let session = slot.as_mut().expect("offline process Host is installed");
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::new(2, session.host.sample_rate()))
            .frames(frames)
            .build();
        let result = session.host.render(&request, cancel, &mut Discard);
        drop(slot);
        result.map(|_| ())
    }
}

fn host() -> &'static Mutex<Option<SessionHost>> {
    HOST.get_or_init(|| Mutex::new(None))
}

fn active_host(slot: &mut Option<SessionHost>) -> Result<&mut SessionHost, PlayError> {
    if let Some(session) = slot {
        Ok(session)
    } else {
        let pools = crate::pools::build()?;
        let config = HostConfig::builder(pools.clone()).build();
        Ok(slot.insert(SessionHost::new(config, pools)?))
    }
}

pub(crate) fn insert_with<P>(build: impl FnOnce(FfiWorker) -> P) -> Result<HostOwned<P>, PlayError>
where
    P: HostedDeck<FfiPools> + DeckControl,
{
    let mut slot = host().lock();
    let session = active_host(&mut slot)?;
    let player = build(session.worker.clone());
    let result = session.host.insert(player);
    let tear_down = result.is_err() && session.host.is_empty();
    if tear_down {
        drop(slot.take());
    }
    drop(slot);
    result
}

fn with_active<R>(apply: impl FnOnce(&FfiHost) -> Result<R, PlayError>) -> Result<R, PlayError> {
    host().lock().as_ref().map_or(
        Err(PlayError::SessionGone {
            reason: "process audio Host is unavailable",
        }),
        |session| apply(&session.host),
    )
}

pub(crate) fn remove<P>(player: &HostOwned<P>) -> Result<(), PlayError>
where
    P: DeckControl,
{
    let mut slot = host().lock();
    let active = slot.as_mut().ok_or(PlayError::SessionGone {
        reason: "process audio Host is unavailable",
    })?;
    active.host.remove(player)?;
    if active.host.is_empty() {
        drop(slot.take());
    }
    drop(slot);
    Ok(())
}

/// Platform audio-session signals the process Host answers: route changes
/// and competing sounds.
#[cfg_attr(feature = "uniffi", uniffi::export)]
impl AudioPlayer {
    /// Notify the native player that the platform audio route changed.
    ///
    /// This does not change queue state. If playback is active, the
    /// native output stream is recreated so CoreAudio/CPAL cannot keep a
    /// stale route after headphones or Bluetooth devices are removed.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError`] when the native player cannot schedule the
    /// route invalidation.
    pub fn notify_audio_route_changed(&self, reason: &str) -> Result<(), FfiError> {
        with_active(|host| host.invalidate_audio_route(reason)).map_err(FfiError::from)
    }

    /// Lower or restore the whole session output under a competing sound,
    /// such as a call or a navigation prompt.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError`] when the audio session rejects the change.
    pub fn set_ducking_mode(&self, mode: FfiDuckingMode) -> Result<(), FfiError> {
        with_active(|host| host.set_ducking(mode.into())).map_err(FfiError::from)
    }
}
