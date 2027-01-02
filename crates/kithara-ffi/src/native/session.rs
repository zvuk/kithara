use std::sync::OnceLock;

use kithara::{
    effects::Ceiling,
    host::{
        DEFAULT_MAX_SAMPLE_RATE, FxSlotChange, HostConfig, HostOwned, HostSettings,
        HostSettingsControl, RealtimeOutput, production_fx_rack, production_master_fx,
    },
    link::LinkedDeck,
    platform::{CancelScope, sync::Mutex},
    play::{DeckControl, PlayError, PlayWorkerConfig},
};
use kithara_command::When;

use crate::{
    master_slots::FfiMasterEdit,
    native::pools::FfiHost,
    player::AudioPlayer,
    pools::{FfiPools, FfiWorker, Pools},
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
        let host = crate::native::pools::host(config)?;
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

static HOST: OnceLock<Mutex<ProcessHost>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(into = RealtimeOutput)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum FfiRealtimeOutput {
    #[default]
    Device,
    /// Device-free realtime pacer that pulls audio blocks without opening hardware.
    Null,
}

#[derive(Default)]
struct ProcessHost {
    output: RealtimeOutput,
    started: bool,
    session: Option<SessionHost>,
}

impl ProcessHost {
    fn active(&mut self) -> Result<&mut SessionHost, PlayError> {
        if self.session.is_none() {
            let pools = crate::pools::build()?;
            let rate = HostSettings::default().sample_rate();
            let config = HostConfig::builder(pools.clone())
                .fx_rack(production_fx_rack(rate, DEFAULT_MAX_SAMPLE_RATE))
                .master_fx(production_master_fx())
                .output(self.output)
                .build();
            self.session = Some(SessionHost::new(config, pools)?);
            self.started = true;
        }
        self.session.as_mut().ok_or(PlayError::SessionGone {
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

    use super::{HostConfig, HostSettingsControl, SessionHost, host};

    struct Discard;

    impl RenderSink for Discard {
        fn write(&mut self, _: &[f32]) -> Result<(), RenderSinkError> {
            Ok(())
        }
    }

    pub(crate) fn offline() {
        offline_with_settings(kithara::host::HostSettings::default());
    }

    pub(crate) fn offline_with_settings(settings: kithara::host::HostSettings) {
        install_offline(settings, Vec::new());
    }

    pub(crate) fn offline_master() {
        install_offline(
            kithara::host::HostSettings::default(),
            super::production_master_fx(),
        );
    }

    fn install_offline(
        settings: kithara::host::HostSettings,
        master: kithara::host::FxRack<crate::pools::FfiPools>,
    ) {
        let mut slot = host()
            .try_lock()
            .expect("the process Host fixture is uncontended");
        assert!(
            slot.session.is_none(),
            "the fixture starts before a process Host exists"
        );
        let pools = crate::pools::build().expect("FFI pools");
        let config = HostConfig::offline(pools.clone())
            .master_fx(master)
            .settings(settings)
            .build();
        slot.session = Some(SessionHost::new(config, pools).expect("offline FFI Host"));
        slot.started = true;
    }

    pub(crate) fn render(
        frames: std::ops::Range<u64>,
        cancel: &CancelToken,
    ) -> Result<(), OfflineRenderError> {
        render_into(frames, cancel, &mut Discard)
    }

    pub(crate) fn render_pcm(
        frames: std::ops::Range<u64>,
        cancel: &CancelToken,
        pcm: &mut Vec<f32>,
    ) -> Result<(), OfflineRenderError> {
        struct Collect<'a>(&'a mut Vec<f32>);

        impl RenderSink for Collect<'_> {
            fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
                self.0.extend_from_slice(samples);
                Ok(())
            }
        }

        render_into(frames, cancel, &mut Collect(pcm))
    }

    pub(crate) fn render_into(
        frames: std::ops::Range<u64>,
        cancel: &CancelToken,
        sink: &mut dyn RenderSink,
    ) -> Result<(), OfflineRenderError> {
        let mut slot = host()
            .try_lock()
            .expect("the process Host fixture is uncontended");
        let session = slot
            .session
            .as_mut()
            .expect("offline process Host is installed");
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(session.host.sample_rate()))
            .frames(frames)
            .build();
        let result = session.host.render(&request, cancel, sink);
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

pub(crate) fn insert_with<P>(
    build: impl FnOnce(FfiWorker, &FfiHost) -> P,
) -> Result<HostOwned<P>, PlayError>
where
    P: LinkedDeck<FfiPools> + DeckControl,
{
    let mut slot = host().lock();
    let result = {
        let session = slot.active()?;
        let player = build(session.worker.clone(), &session.host);
        let inserted = session.host.insert(player);
        let tear_down = inserted.is_err() && session.host.is_empty();
        (inserted, tear_down)
    };
    let (inserted, tear_down) = result;
    let retired = tear_down.then(|| slot.session.take()).flatten();
    drop(slot);
    drop(retired);
    inserted
}

pub(crate) fn with_active<R>(
    apply: impl FnOnce(&FfiHost) -> Result<R, PlayError>,
) -> Result<R, PlayError> {
    host().lock().session.as_ref().map_or(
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
    let active = slot.session.as_mut().ok_or(PlayError::SessionGone {
        reason: "process audio Host is unavailable",
    })?;
    active.host.remove(player)?;
    let retired = active
        .host
        .is_empty()
        .then(|| slot.session.take())
        .flatten();
    drop(slot);
    drop(retired);
    Ok(())
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl AudioPlayer {
    /// Submit one atomic batch for the next session frame.
    /// # Errors
    /// Returns an error if the session is unavailable or refuses the batch.
    pub fn edit_master_slots(&self, edits: Vec<FfiMasterEdit>) -> Result<(), FfiError> {
        let changes = edits.into_iter().map(FxSlotChange::from).collect();
        with_active(|host| host.fx(When::Next, changes).map(drop)).map_err(FfiError::from)
    }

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
        with_active(|host| host.set_ducking(mode.into()).map(drop)).map_err(FfiError::from)
    }

    /// Set the session limiter's ceiling, a linear peak from 0.001 to 1, while
    /// the session plays; the output reaches it within 5 ms.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidArgument`] for a ceiling outside 0.001 to 1
    /// and [`FfiError`] when the audio session rejects the change.
    pub fn set_limiter_ceiling(&self, ceiling: f32) -> Result<(), FfiError> {
        let ceiling = Ceiling::try_from(ceiling).map_err(|error| FfiError::InvalidArgument {
            reason: error.to_string(),
        })?;
        with_active(|host| host.set_limiter_ceiling(ceiling).map(drop)).map_err(FfiError::from)
    }

    /// Switch the session limiter on or off over 5 ms; off, it passes the
    /// output at unity. Every launch starts with it on.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError`] when the audio session rejects the change.
    pub fn set_limiter_enabled(&self, enabled: bool) -> Result<(), FfiError> {
        with_active(|host| host.set_limiter_enabled(enabled).map(drop)).map_err(FfiError::from)
    }

    /// The deepest gain reduction the session limiter applied since the last
    /// call, in positive decibels; zero when it applied none or is off.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError`] when the process audio Host is unavailable.
    pub fn take_limiter_reduction(&self) -> Result<f32, FfiError> {
        with_active(|host| Ok(host.take_limiter_reduction())).map_err(FfiError::from)
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::{
        host::{FxSlotParamSnapshot, MasterFx},
        platform::{CancelScope, sync::Arc, time::Duration},
    };
    use kithara_test_fixtures::assets;
    use kithara_test_utils::{kithara, wait_until_blocking};

    use super::{
        Ceiling, FfiRealtimeOutput, HostSettingsControl, ProcessHost, RealtimeOutput, with_active,
    };
    use crate::{
        config::FfiPlayerConfig,
        item::AudioPlayerItem,
        master_slots::{FfiMasterEdit, FfiMasterFx},
        player::AudioPlayer,
        types::{FfiError, FfiItemConfig, FfiTransition},
    };

    #[kithara::test(native)]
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

    #[kithara::test(native)]
    fn limiter_control_reaches_the_active_host_and_refuses_a_ceiling_out_of_range() {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
        let applied = || {
            with_active(|host| Ok((host.limiter_ceiling(), host.limiter_enabled())))
                .expect("the process Host is active")
        };
        let scope = CancelScope::new(None);
        let mut cursor = 0;
        let mut rendered = |expected: (Ceiling, bool)| {
            wait_until_blocking(
                Duration::from_secs(2),
                "the render applies the controls",
                || {
                    crate::mock::render(cursor..cursor + 512, &scope.token())
                        .expect("offline render");
                    cursor += 512;
                    applied() == expected
                },
            )
            .expect("the render confirms the controls sent before it");
        };
        let half = Ceiling::try_from(0.5).expect("half scale is in range");

        player
            .set_limiter_ceiling(0.5)
            .expect("an in-range ceiling reaches the Host");
        player
            .set_limiter_enabled(false)
            .expect("the switch reaches the Host");
        rendered((half, false));
        assert_eq!(
            player.take_limiter_reduction().expect("the Host reads"),
            0.0,
            "silence, no reduction"
        );

        for refused in [0.0, -1.0, 0.000_5, 1.5, f32::NAN, f32::INFINITY] {
            assert!(
                matches!(
                    player.set_limiter_ceiling(refused),
                    Err(FfiError::InvalidArgument { .. })
                ),
                "{refused} is refused"
            );
        }
        assert_eq!(
            applied(),
            (half, false),
            "a refused ceiling leaves the applied one"
        );
        player
            .set_limiter_enabled(true)
            .expect("the switch reaches the Host");
        rendered((half, true));
    }

    #[kithara::test(native)]
    fn limiter_control_a_read_reports_the_reduction_of_the_playing_audio() {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
        let path = assets::output_meter_wav_left()
            .path()
            .expect("a local WAV whose left plane peaks at half scale");
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(
            path.to_str().expect("fixture path"),
        ));
        player.append(Arc::clone(&item)).expect("append");
        player
            .set_limiter_ceiling(0.25)
            .expect("an in-range ceiling reaches the Host");
        player
            .select(&item, FfiTransition::Cut)
            .expect("select and play");

        let scope = CancelScope::new(None);
        let mut cursor = 0;
        let mut reduction = 0.0;
        wait_until_blocking(
            Duration::from_secs(2),
            "the limiter cuts the playing audio",
            || {
                crate::mock::render(cursor..cursor + 512, &scope.token()).expect("offline render");
                cursor += 512;
                reduction = player.take_limiter_reduction().expect("the Host reads");
                reduction > 5.0
            },
        )
        .expect("half scale plays under a quarter-scale ceiling");
        assert!(
            (reduction - 6.02).abs() < 0.1,
            "half scale is cut by 6 dB to a quarter: {reduction}"
        );
        assert_eq!(
            player.take_limiter_reduction().expect("the Host reads"),
            0.0,
            "a second read without audio since reports none"
        );
    }

    #[kithara::test(native)]
    fn master_edits_round_trip_through_the_active_session() {
        crate::native::session::mock::offline_master();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("player");
        let scope = CancelScope::new(None);
        let mut cursor = 0;
        let mut confirm = |choice: Option<FfiMasterFx>, enabled: bool, controls: &[f64]| {
            wait_until_blocking(Duration::from_secs(2), "master edit", || {
                crate::mock::render(cursor..cursor + 512, &scope.token()).expect("offline render");
                cursor += 512;
                let slots = player.master_slots().expect("confirmed positions");
                assert_eq!(slots.len(), 5);
                let current = &slots[1];
                current.choice == choice
                    && current.params.iter().map(|p| p.value).eq(controls
                        .iter()
                        .copied()
                        .chain(choice.map(|_| f64::from(enabled))))
            })
            .expect("confirmed master slot");
            let snapshot = with_active(|host| Ok(host.fx_snapshot())).expect("active session");
            let slots = player.master_slots().unwrap();
            assert!(slots[4].choices.is_empty() && slots[4].choice.is_none());
            assert_eq!(slots[4].params.len(), 12);
            for (slot, owner) in slots.iter().zip(snapshot.master().iter()) {
                assert!(
                    slot.choices
                        .iter()
                        .copied()
                        .map(MasterFx::from)
                        .eq(owner.choices())
                );
                assert_eq!(slot.params.len(), owner.params().count());
                for (p, source) in slot.params.iter().zip(owner.params()) {
                    let domain = source.descriptor();
                    assert_eq!(p.value, source.value());
                    assert_eq!(p.min..=p.max, *domain.range());
                    assert_eq!(p.mapping, domain.mapping().map(Into::into));
                    assert_eq!(p.unit, domain.unit().into());
                }
            }
            let first = &snapshot.master()[1];
            assert_eq!(first.choice(), choice.map(MasterFx::from));
            let mut values: Vec<_> = first.params().map(FxSlotParamSnapshot::value).collect();
            assert_eq!(values.pop(), choice.map(|_| f64::from(enabled)));
            assert_eq!(values, controls);
        };
        let glue = FfiMasterFx::Glue;
        let switch = |enabled| FfiMasterEdit::Switch { enabled, slot: 1 };
        let select = |choice| FfiMasterEdit::Select { choice, slot: 1 };
        let amount = |value| FfiMasterEdit::Control {
            slot: 1,
            choice: glue,
            index: 0,
            value,
        };
        player
            .edit_master_slots(vec![select(Some(glue)), amount(0.75), switch(true)])
            .expect("assign");
        confirm(Some(glue), true, &[0.75]);
        player
            .edit_master_slots(vec![switch(false)])
            .expect("bypass");
        confirm(Some(glue), false, &[0.75]);
        assert!(matches!(
            player.edit_master_slots(vec![switch(true), amount(1.5)]),
            Err(FfiError::InvalidArgument { .. })
        ));
        confirm(Some(glue), false, &[0.75]);
        let fixed = |index| FfiMasterEdit::Param {
            index,
            slot: 4,
            value: 1.0,
        };
        for invalid in [
            fixed(12),
            FfiMasterEdit::Select {
                slot: 4,
                choice: Some(glue),
            },
        ] {
            let before = player.master_slots().unwrap();
            assert!(
                player
                    .edit_master_slots(vec![switch(true), invalid])
                    .is_err()
            );
            confirm(Some(glue), false, &[0.75]);
            assert_eq!(before, player.master_slots().unwrap());
        }
        let drive = FfiMasterFx::Drive;
        player
            .edit_master_slots(vec![
                fixed(0),
                FfiMasterEdit::Control {
                    slot: 1,
                    choice: drive,
                    index: 0,
                    value: 0.5,
                },
            ])
            .unwrap();
        confirm(Some(glue), false, &[0.75]);
        player.edit_master_slots(vec![select(Some(drive))]).unwrap();
        confirm(Some(drive), false, &[0.5]);
        assert_eq!(player.master_slots().unwrap()[4].params[0].value, 1.0);
        player.edit_master_slots(vec![select(None)]).expect("clear");
        confirm(None, false, &[]);
        player
            .edit_master_slots(vec![select(Some(glue))])
            .expect("recall");
        confirm(Some(glue), false, &[0.75]);
    }
}
