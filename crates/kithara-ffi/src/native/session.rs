use std::sync::OnceLock;

use kithara::{
    host::{HostConfig, HostOwned, HostSettingsControl, RealtimeOutput},
    platform::sync::Mutex,
    play::{DeckControl, HostedDeck, PlayError},
};

use crate::{
    player::AudioPlayer,
    pools::{FfiHost, FfiPools},
    types::{FfiDuckingMode, FfiError},
};

static HOST: OnceLock<Mutex<ProcessHost>> = OnceLock::new();

/// Output backend selected for the process-wide realtime `Host`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(into = RealtimeOutput)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum FfiRealtimeOutput {
    /// Platform audio output device.
    #[default]
    Device,
    /// Device-free realtime pacer that pulls audio blocks without opening hardware.
    Null,
}

#[derive(Default)]
struct ProcessHost {
    output: RealtimeOutput,
    started: bool,
    host: Option<FfiHost>,
}

impl ProcessHost {
    fn active(&mut self) -> Result<&mut FfiHost, PlayError> {
        if self.host.is_none() {
            let config = HostConfig::builder(crate::pools::build()?)
                .output(self.output)
                .build();
            self.host = Some(FfiHost::new(config)?);
            self.started = true;
        }
        self.host.as_mut().ok_or(PlayError::SessionGone {
            reason: "process audio Host is unavailable",
        })
    }

    fn set_output(&mut self, output: RealtimeOutput) -> Result<(), FfiError> {
        if self.started && self.output != output {
            return Err(FfiError::InvalidArgument {
                reason: format!(
                    "host output is already locked to {:?} after start; cannot switch to {output:?}",
                    self.output
                ),
            });
        }
        self.output = output;
        Ok(())
    }
}

#[cfg(all(test, feature = "mock"))]
pub(crate) mod mock {
    use kithara::{
        output::{
            OfflineRenderError, OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError,
        },
        platform::CancelToken,
        signal::AudioSpec,
    };

    use super::{FfiHost, HostConfig, HostSettingsControl, host};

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
            slot.host.is_none(),
            "the fixture starts before a process Host exists"
        );
        slot.host = Some(
            FfiHost::new(HostConfig::offline(crate::pools::build().expect("FFI pools")).build())
                .expect("offline FFI Host"),
        );
        slot.started = true;
    }

    pub(crate) fn render(
        frames: std::ops::Range<u64>,
        cancel: &CancelToken,
    ) -> Result<(), OfflineRenderError> {
        let mut slot = host()
            .try_lock()
            .expect("the process Host fixture is uncontended");
        let host = slot
            .host
            .as_mut()
            .expect("offline process Host is installed");
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::new(2, host.sample_rate()))
            .frames(frames)
            .build();
        let result = host.render(&request, cancel, &mut Discard);
        drop(slot);
        result.map(|_| ())
    }
}

fn host() -> &'static Mutex<ProcessHost> {
    HOST.get_or_init(|| Mutex::new(ProcessHost::default()))
}

/// Configure the output backend for the process-wide audio `Host`.
///
/// Call before the first [`AudioPlayer`] is created. Repeating the active
/// mode is allowed; requesting a different mode after the Host has started
/// returns [`FfiError::InvalidArgument`].
///
/// # Errors
///
/// Returns [`FfiError::InvalidArgument`] when the Host has already started
/// with a different output backend.
#[cfg_attr(feature = "uniffi", uniffi::export)]
pub fn set_host_output(output: FfiRealtimeOutput) -> Result<(), FfiError> {
    host().lock().set_output(output.into())
}

pub(crate) fn insert<P>(player: P) -> Result<HostOwned<P>, PlayError>
where
    P: HostedDeck<FfiPools> + DeckControl,
{
    host().lock().active()?.insert(player)
}

fn with_active<R>(apply: impl FnOnce(&FfiHost) -> Result<R, PlayError>) -> Result<R, PlayError> {
    host().lock().host.as_ref().map_or(
        Err(PlayError::SessionGone {
            reason: "process audio Host is unavailable",
        }),
        apply,
    )
}

pub(crate) fn remove<P>(player: &HostOwned<P>) -> Result<(), PlayError>
where
    P: DeckControl,
{
    let mut slot = host().lock();
    let active = slot.host.as_mut().ok_or(PlayError::SessionGone {
        reason: "process audio Host is unavailable",
    })?;
    active.remove(player)?;
    let retired = active.is_empty().then(|| slot.host.take()).flatten();
    drop(slot);
    drop(retired);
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{FfiRealtimeOutput, ProcessHost, RealtimeOutput};
    use crate::types::FfiError;

    #[kithara::test(native, flash(false))]
    fn process_host_output_allows_prestart_change_and_rejects_poststart_conflict() {
        let mut slot = ProcessHost::default();
        assert_eq!(slot.output, RealtimeOutput::Device);

        slot.set_output(FfiRealtimeOutput::Null.into())
            .expect("switch before start");
        slot.set_output(FfiRealtimeOutput::Device.into())
            .expect("switch back before start");
        slot.set_output(FfiRealtimeOutput::Null.into())
            .expect("select null before start");

        assert!(
            slot.active().is_ok(),
            "null FfiHost starts without hardware"
        );
        assert!(slot.started);

        assert!(
            slot.set_output(RealtimeOutput::Null).is_ok(),
            "repeating active output mode is idempotent"
        );
        assert!(
            matches!(
                slot.set_output(RealtimeOutput::Device),
                Err(FfiError::InvalidArgument { .. })
            ),
            "changing output mode after Host start must fail explicitly"
        );
    }
}
