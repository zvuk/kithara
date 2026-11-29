use std::sync::OnceLock;

use kithara::{
    host::{HostOwned, HostSettingsControl},
    platform::sync::Mutex,
    play::{DeckControl, HostedDeck, PlayError},
};

use self::offline::OutputHost;
use crate::{
    player::AudioPlayer,
    pools::{FfiHost, FfiPools},
    types::{FfiDuckingMode, FfiError},
};

static HOST: OnceLock<Mutex<Option<OutputHost>>> = OnceLock::new();

#[cfg(feature = "offline")]
mod offline {
    use std::num::NonZeroU32;

    use kithara::{
        host::{HostConfig, HostOwned},
        output::{
            OfflineRenderError, OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError,
        },
        platform::{
            CancelScope,
            sync::{Arc, Mutex, mpsc},
            thread::{JoinHandle, spawn_named},
            time::{Duration, Instant},
        },
        play::{DeckControl, HostedDeck, PlayError},
        signal::AudioSpec,
    };

    use crate::pools::{FfiHost, FfiPools, Pools};

    mod consts {
        use std::num::NonZeroU32;

        use kithara::platform::time::Duration;

        pub(super) const BLOCK_FRAMES: u32 = 512;
        pub(super) const CHANNELS: u16 = 2;
        pub(super) const DEFAULT_SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(44_100) {
            Some(rate) => rate,
            None => unreachable!(),
        };
        pub(super) const MAX_CATCHUP_LAG: Duration = Duration::from_millis(250);
    }

    pub(in crate::native::session) struct Discard;

    impl RenderSink for Discard {
        fn write(&mut self, _: &[f32]) -> Result<(), RenderSinkError> {
            Ok(())
        }
    }

    pub(super) enum OutputHost {
        Direct(FfiHost),
        Paced(PacedHost),
    }

    impl OutputHost {
        pub(super) fn start() -> Result<Self, PlayError> {
            let pools = crate::pools::build()?;
            if offline_output_enabled() {
                tracing::info!("process audio Host started in device-free offline mode");
                Ok(Self::Paced(PacedHost::new(pools)?))
            } else {
                Ok(Self::Direct(FfiHost::new(
                    HostConfig::builder(pools).build(),
                )?))
            }
        }

        pub(super) fn insert<P>(&mut self, player: P) -> Result<HostOwned<P>, PlayError>
        where
            P: HostedDeck<FfiPools> + DeckControl,
        {
            match self {
                Self::Direct(host) => host.insert(player),
                Self::Paced(paced) => paced.host.lock().insert(player),
            }
        }

        pub(super) fn remove<P>(&mut self, player: &HostOwned<P>) -> Result<bool, PlayError>
        where
            P: DeckControl,
        {
            match self {
                Self::Direct(host) => {
                    host.remove(player)?;
                    Ok(host.is_empty())
                }
                Self::Paced(paced) => {
                    let mut guard = paced.host.lock();
                    guard.remove(player)?;
                    Ok(guard.is_empty())
                }
            }
        }

        pub(super) fn with_host<R>(
            &self,
            apply: impl FnOnce(&FfiHost) -> Result<R, PlayError>,
        ) -> Result<R, PlayError> {
            match self {
                Self::Direct(host) => apply(host),
                Self::Paced(paced) => apply(&paced.host.lock()),
            }
        }
    }

    /// Lock ordering: callers hold `HOST` then `self.host`; the pacer thread
    /// acquires `self.host` only for one render block and never touches `HOST`.
    pub(super) struct PacedHost {
        pub(super) host: Arc<Mutex<FfiHost>>,
        cancel: CancelScope,
        stop: Option<mpsc::Sender<()>>,
        worker: Option<JoinHandle<()>>,
    }

    impl PacedHost {
        pub(super) fn new(pools: Pools) -> Result<Self, PlayError> {
            let host = Arc::new(Mutex::new(FfiHost::new(
                HostConfig::offline(pools).build(),
            )?));
            let cancel = CancelScope::new(None);
            let (stop_tx, stop_rx) = mpsc::channel();
            let thread_host = Arc::clone(&host);
            let thread_cancel = cancel.token();
            let worker = spawn_named("kithara-ffi-offline-pacer", move || {
                pace_loop(&thread_host, &thread_cancel, &stop_rx);
            });
            Ok(Self {
                host,
                cancel,
                stop: Some(stop_tx),
                worker: Some(worker),
            })
        }
    }

    impl Drop for PacedHost {
        fn drop(&mut self) {
            self.cancel.cancel();
            drop(self.stop.take());
            if let Some(worker) = self.worker.take()
                && worker.join().is_err()
            {
                tracing::warn!("offline process Host pacer thread panicked");
            }
        }
    }

    pub(super) fn offline_output_requested(
        override_var: Option<&str>,
        has_xctest_env: bool,
        exe_name: Option<&str>,
    ) -> bool {
        let parsed =
            override_var.and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => Some(true),
                "0" | "false" | "no" => Some(false),
                _ => None,
            });
        parsed.unwrap_or_else(|| has_xctest_env || exe_name.is_some_and(is_apple_test_runner_exe))
    }

    fn is_apple_test_runner_exe(name: &str) -> bool {
        matches!(name, "swiftpm-testing-helper" | "xctest") || name.ends_with("PackageTests")
    }

    fn offline_output_enabled() -> bool {
        let override_var = std::env::var("KITHARA_OFFLINE_OUTPUT").ok();
        let has_xctest_env = std::env::var_os("XCTestConfigurationFilePath").is_some()
            || std::env::var_os("XCTestBundlePath").is_some();
        let exe_path = std::env::current_exe().ok();
        let exe_name = exe_path
            .as_deref()
            .and_then(std::path::Path::file_name)
            .and_then(std::ffi::OsStr::to_str);
        offline_output_requested(override_var.as_deref(), has_xctest_env, exe_name)
    }

    fn pace_loop(
        host: &Mutex<FfiHost>,
        cancel: &kithara::platform::CancelToken,
        stop_rx: &mpsc::Receiver<()>,
    ) {
        let mut cursor = 0_u64;
        let mut due = Instant::now();
        while let Some(interval) = render_paced_block(host, cancel, &mut cursor) {
            let now = Instant::now();
            let next = due + interval;
            let excess_lag = now
                .saturating_duration_since(next)
                .saturating_sub(consts::MAX_CATCHUP_LAG);
            due = next + excess_lag;
            match stop_rx.recv_timeout(due) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn render_paced_block(
        host: &Mutex<FfiHost>,
        cancel: &kithara::platform::CancelToken,
        cursor: &mut u64,
    ) -> Option<Duration> {
        if cancel.is_cancelled() {
            return None;
        }
        let mut guard = host.lock();
        let rate = NonZeroU32::new(guard.output_sample_rate().output())
            .unwrap_or(consts::DEFAULT_SAMPLE_RATE);
        let interval =
            Duration::from_secs_f64(f64::from(consts::BLOCK_FRAMES) / f64::from(rate.get()));
        if guard.is_empty() {
            return Some(interval);
        }
        let end = cursor.saturating_add(u64::from(consts::BLOCK_FRAMES));
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::new(consts::CHANNELS, rate))
            .frames(*cursor..end)
            .build();
        let outcome = guard.render(&request, cancel, &mut Discard);
        drop(guard);
        match outcome {
            Ok(report) => {
                *cursor = cursor.saturating_add(report.frames);
                Some(interval)
            }
            Err(OfflineRenderError::RangeUnavailable { current, .. }) => {
                *cursor = current;
                Some(interval)
            }
            Err(OfflineRenderError::Cancelled { .. }) => None,
            Err(error) => {
                tracing::warn!(%error, "offline process Host render stopped");
                None
            }
        }
    }
}

#[cfg(not(feature = "offline"))]
mod offline {
    use kithara::{
        host::{HostConfig, HostOwned},
        play::{DeckControl, HostedDeck, PlayError},
    };

    use crate::pools::{FfiHost, FfiPools};

    pub(super) struct OutputHost(FfiHost);

    impl OutputHost {
        pub(super) fn start() -> Result<Self, PlayError> {
            Ok(Self(FfiHost::new(
                HostConfig::builder(crate::pools::build()?).build(),
            )?))
        }

        pub(super) fn insert<P>(&mut self, player: P) -> Result<HostOwned<P>, PlayError>
        where
            P: HostedDeck<FfiPools> + DeckControl,
        {
            self.0.insert(player)
        }

        pub(super) fn remove<P>(&mut self, player: &HostOwned<P>) -> Result<bool, PlayError>
        where
            P: DeckControl,
        {
            self.0.remove(player)?;
            Ok(self.0.is_empty())
        }

        pub(super) fn with_host<R>(
            &self,
            apply: impl FnOnce(&FfiHost) -> Result<R, PlayError>,
        ) -> Result<R, PlayError> {
            apply(&self.0)
        }
    }
}

#[cfg(all(test, feature = "mock"))]
pub(crate) mod mock {
    use kithara::{
        host::{HostConfig, HostSettingsControl},
        output::{OfflineRenderError, OfflineRenderRequest, OfflineRenderer},
        platform::CancelToken,
        signal::AudioSpec,
    };

    use super::{
        FfiHost, host,
        offline::{Discard, OutputHost},
    };

    pub(crate) fn offline() {
        let mut slot = host()
            .try_lock()
            .expect("the process Host fixture is uncontended");
        assert!(
            slot.is_none(),
            "the fixture starts before a process Host exists"
        );
        *slot = Some(OutputHost::Direct(
            FfiHost::new(HostConfig::offline(crate::pools::build().expect("FFI pools")).build())
                .expect("offline FFI Host"),
        ));
    }

    pub(crate) fn render(
        frames: std::ops::Range<u64>,
        cancel: &CancelToken,
    ) -> Result<(), OfflineRenderError> {
        let mut slot = host()
            .try_lock()
            .expect("the process Host fixture is uncontended");
        let OutputHost::Direct(host) = slot.as_mut().expect("offline process Host is installed")
        else {
            panic!("manual render fixture requires a direct offline Host");
        };
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::new(2, host.sample_rate()))
            .frames(frames)
            .build();
        let result = host.render(&request, cancel, &mut Discard);
        drop(slot);
        result.map(|_| ())
    }
}

fn host() -> &'static Mutex<Option<OutputHost>> {
    HOST.get_or_init(|| Mutex::new(None))
}

fn active_host(slot: &mut Option<OutputHost>) -> Result<&mut OutputHost, PlayError> {
    match slot {
        Some(host) => Ok(host),
        None => Ok(slot.insert(OutputHost::start()?)),
    }
}

pub(crate) fn insert<P>(player: P) -> Result<HostOwned<P>, PlayError>
where
    P: HostedDeck<FfiPools> + DeckControl,
{
    active_host(&mut host().lock())?.insert(player)
}

fn with_active<R>(apply: impl FnOnce(&FfiHost) -> Result<R, PlayError>) -> Result<R, PlayError> {
    host().lock().as_ref().map_or(
        Err(PlayError::SessionGone {
            reason: "process audio Host is unavailable",
        }),
        |session| session.with_host(apply),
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
    let empty = active.remove(player)?;
    let retired = empty.then(|| slot.take()).flatten();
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

#[cfg(all(test, feature = "offline"))]
mod tests {
    use kithara::platform::{
        thread::paced_backoff,
        time::{Duration, WallInstant},
    };

    use super::{
        host,
        offline::{OutputHost, PacedHost, offline_output_requested},
    };
    use crate::{
        config::FfiPlayerConfig,
        item::AudioPlayerItem,
        player::AudioPlayer,
        types::{FfiItemConfig, FfiTransition},
    };

    #[kithara::test]
    fn offline_output_selection_policy() {
        assert!(!offline_output_requested(None, false, Some("KitharaDemo")));
        assert!(!offline_output_requested(Some("0"), true, Some("xctest")));
        assert!(!offline_output_requested(
            Some("FALSE"),
            true,
            Some("swiftpm-testing-helper")
        ));
        assert!(!offline_output_requested(
            Some(" no "),
            true,
            Some("KitharaPackageTests")
        ));

        assert!(offline_output_requested(
            Some("1"),
            false,
            Some("KitharaDemo")
        ));
        assert!(offline_output_requested(
            Some("True"),
            false,
            Some("KitharaDemo")
        ));
        assert!(offline_output_requested(
            Some(" YES "),
            false,
            Some("KitharaDemo")
        ));

        assert!(offline_output_requested(None, true, Some("KitharaDemo")));
        assert!(offline_output_requested(
            Some("unexpected"),
            true,
            Some("KitharaDemo")
        ));
        assert!(offline_output_requested(
            None,
            false,
            Some("swiftpm-testing-helper")
        ));
        assert!(offline_output_requested(None, false, Some("xctest")));
        assert!(offline_output_requested(
            None,
            false,
            Some("KitharaPackageTests")
        ));
    }

    #[kithara::allow_block]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5))]
    fn wait_for_playback_advance(mut condition: impl FnMut() -> bool) {
        let deadline = WallInstant::now() + Duration::from_secs(5);
        while !condition() {
            hang_tick!();
            assert!(
                WallInstant::now() < deadline,
                "timed out waiting for offline playback time to advance"
            );
            hang_park!(|_| paced_backoff(Duration::from_millis(10)));
        }
        hang_reset!();
    }

    #[kithara::test(flash(false))]
    fn paced_offline_session_advances_playback_and_restarts_without_audio_device() {
        {
            let mut slot = host()
                .try_lock()
                .expect("the process Host fixture is uncontended");
            assert!(
                slot.is_none(),
                "the fixture starts before a process Host exists"
            );
            let pools = crate::pools::build().expect("FFI pools");
            let paced = PacedHost::new(pools).expect("paced offline FFI Host");
            assert!(paced.host.lock().is_offline());
            *slot = Some(OutputHost::Paced(paced));
        }

        let path = kithara_test_fixtures::assets::timeline_wav_default()
            .path()
            .expect("local WAV fixture");
        let path = path.to_str().expect("UTF-8 fixture path");

        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(path));
        player.append(item.clone()).expect("append fixture item");
        player
            .select(&item, FfiTransition::None)
            .expect("select fixture item");
        player.play();

        wait_for_playback_advance(|| player.current_time() > 0.05);

        player
            .notify_audio_route_changed("AVAudioSession.interruptionEnded")
            .expect("offline route restart succeeds");
        let after_restart = player.current_time();
        wait_for_playback_advance(|| player.current_time() > after_restart + 0.05);

        drop(player);
        assert!(host().lock().is_none());
    }
}
