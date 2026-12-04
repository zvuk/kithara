use kithara::{
    play::{
        CrossfadeSettings, DeckMixSettings, DeckMixSettingsChange, DeckMixerConfig, TrackSettings,
        TrackSettingsChange,
    },
    queue::{ActionAtItemEnd, PlaybackOrder, QueueCommand, QueueSettingsChange, RepeatMode},
};
use kithara_command::When;

use super::WasmInner;
use crate::{
    pools::FfiQueueControl,
    types::{FfiActionAtItemEnd, FfiCrossfadeSettings, FfiError, FfiPlaybackOrder, FfiRepeatMode},
    web::worker,
};

impl WasmInner {
    pub(crate) fn reset_eq(&self) -> Result<(), FfiError> {
        self.submit(QueueCommand::ResetEq)
    }

    pub(crate) fn set_action_at_item_end(
        &self,
        action: FfiActionAtItemEnd,
    ) -> Result<(), FfiError> {
        self.submit(QueueCommand::SetActionAtItemEnd(action.try_into()?))
    }

    pub(crate) fn set_crossfade_settings(
        &self,
        settings: FfiCrossfadeSettings,
    ) -> Result<(), FfiError> {
        let settings: CrossfadeSettings = settings.try_into()?;
        self.submit(QueueCommand::ConfigureQueue(
            QueueSettingsChange::Crossfade(settings),
            When::Next,
        ))
    }

    pub(crate) fn set_eq_gain(&self, band: u32, gain_db: f32) -> Result<(), FfiError> {
        self.submit(QueueCommand::SetEqGain {
            band: band as usize,
            gain_db,
        })
    }

    pub(crate) fn set_muted(&self, muted: bool) -> Result<(), FfiError> {
        self.submit(QueueCommand::Mix(
            DeckMixSettingsChange::Muted(muted),
            When::Next,
        ))
    }

    pub(crate) fn set_playback_order(&self, order: FfiPlaybackOrder) -> Result<(), FfiError> {
        self.submit(QueueCommand::SetPlaybackOrder(order.try_into()?))
    }

    pub(crate) fn configure_track(&self, change: TrackSettingsChange) -> Result<(), FfiError> {
        self.submit(QueueCommand::ConfigureTrack(change, When::Next))
    }

    pub(crate) fn set_repeat_mode(&self, mode: FfiRepeatMode) -> Result<(), FfiError> {
        let mode = RepeatMode::try_from(mode).map_err(|rejected| FfiError::InvalidArgument {
            reason: format!("repeat mode {rejected:?} is not supported"),
        })?;
        self.submit(QueueCommand::SetRepeat(mode))
    }

    pub(crate) fn set_volume(&self, volume: f32) -> Result<(), FfiError> {
        self.submit(QueueCommand::Mix(
            DeckMixSettingsChange::Volume(volume.into()),
            When::Next,
        ))
    }

    pub(crate) fn action_at_item_end(&self) -> FfiActionAtItemEnd {
        self.bridge
            .queue()
            .map_or_else(
                ActionAtItemEnd::default,
                FfiQueueControl::action_at_item_end,
            )
            .into()
    }

    pub(crate) fn crossfade_settings(&self) -> FfiCrossfadeSettings {
        self.bridge
            .queue()
            .map_or_else(
                || worker::queue_settings().crossfade(),
                FfiQueueControl::crossfade_settings,
            )
            .into()
    }

    pub(crate) fn eq_band_count(&self) -> u32 {
        let count = self.bridge.queue().map_or_else(
            || DeckMixerConfig::default().eq_bands(),
            FfiQueueControl::eq_band_count,
        );
        u32::try_from(count).unwrap_or_else(|_| {
            tracing::error!(eq_band_count = count, "BUG: EQ band count exceeds u32::MAX");
            0
        })
    }

    pub(crate) fn eq_gain(&self, band: u32) -> f32 {
        self.bridge
            .queue()
            .and_then(|queue| queue.eq_gain(band as usize))
            .unwrap_or_default()
    }

    pub(crate) fn is_muted(&self) -> bool {
        self.bridge
            .queue()
            .is_some_and(|queue| queue.mix_settings().muted())
    }

    pub(crate) fn playback_order(&self) -> FfiPlaybackOrder {
        self.bridge
            .queue()
            .map_or_else(PlaybackOrder::default, FfiQueueControl::playback_order)
            .into()
    }

    pub(crate) fn playing_rate(&self) -> f32 {
        self.bridge.queue().map_or_else(
            || TrackSettings::default().speed(),
            FfiQueueControl::default_rate,
        )
    }

    pub(crate) fn repeat_mode(&self) -> FfiRepeatMode {
        self.bridge
            .queue()
            .map_or_else(RepeatMode::default, FfiQueueControl::repeat_mode)
            .into()
    }

    pub(crate) fn volume(&self) -> f32 {
        self.bridge.queue().map_or_else(
            || f32::from(DeckMixSettings::default().volume()),
            |queue| f32::from(queue.mix_settings().volume()),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use ::kithara::{
        platform::{
            sync::{Arc, Mutex},
            thread,
            time::Duration,
        },
        play::{
            DeckMixSettings, DeckPass, DeckProtocol, DeckSnapshot, DispatcherProtocol, HostedDeck,
            MIN_SPEED, Outbox, PlayError, PlayWorker, PlayWorkerConfig, ResourceLoad, ResourcePrep,
            SessionOutputView,
        },
        queue::{QueueCommand, QueueConfig},
        signal::{Count, SessionFrame},
    };
    use kithara_command::{ChannelConfig, ScopedConfig, channel, scoped_channel};
    use kithara_test_utils::{kithara, wait_until};

    use crate::{
        observer::PlayerObserver,
        player::AudioPlayer,
        pools::FfiQueue,
        types::{FfiError, FfiPlayerEvent},
        web::inner::core::answer,
    };

    struct EventRecorder(Arc<Mutex<Vec<FfiPlayerEvent>>>);

    impl PlayerObserver for EventRecorder {
        fn on_event(&self, event: FfiPlayerEvent) {
            self.0.lock().push(event);
        }
    }

    fn queue() -> FfiQueue {
        thread::set_wasm_shim_name("wasm-bindgen-test");
        let worker = PlayWorker::new(
            PlayWorkerConfig::builder(crate::pools::build().expect("queue pools")).build(),
        );
        FfiQueue::new(
            QueueConfig::builder()
                .prep(ResourcePrep::builder().worker(worker).build())
                .build(),
        )
    }

    fn drain(queue: &mut FfiQueue) {
        let config = HostedDeck::mixer_config(queue);
        let (mut ring, _inbox) = scoped_channel::<DeckProtocol, DeckProtocol>(
            ScopedConfig::builder()
                .scope(
                    ChannelConfig::builder()
                        .targets(config.slots().get())
                        .build(),
                )
                .build(),
        );
        let scope = ring.open(config.slots().get()).expect("open deck scope");
        let (mut dispatcher, _opens) =
            channel::<DispatcherProtocol<ResourceLoad>>(ChannelConfig::builder().build());
        let rate = NonZeroU32::new(48_000).expect("sample rate");
        let output = SessionOutputView::new(rate).get();
        let mut deck = DeckSnapshot::new(
            config.slots(),
            config.eq_bands(),
            config.fx_units(),
            config.fx_parameters(),
        );
        deck.sample_rate = rate.get();
        let pass = DeckPass {
            mix: DeckMixSettings::default(),
            suspended: false,
            now: SessionFrame::default(),
            delivery: Count::default(),
            deck_delivery: Count::default(),
            output: &output,
            deck: &deck,
            planned_tempo: &::kithara::play::mock::planned_tempo(),
        };
        let mut scope = ring.scope(scope).expect("borrow deck scope");
        let mut out = Outbox::new(&mut scope, &mut dispatcher).in_pass(pass);
        HostedDeck::drain(queue, pass, &mut out);
    }

    fn assert_rate(player: &AudioPlayer, expected: f32) {
        assert_eq!(player.playing_rate(), expected);
        assert_eq!(player.playing_rate_js(), expected);
        assert_eq!(player.snapshot().playing_rate, expected);
    }

    #[kithara::test(wasm)]
    async fn rate_command_validates_publishes_on_accept_and_reports_closed_owner_refusal() {
        let mut queue = queue();
        let control = queue.control();
        let player = Arc::new(AudioPlayer::new_js());
        assert!(player.inner.bridge.queue.set(control.clone()).is_ok());
        let events = Arc::new(Mutex::new(Vec::new()));
        player.set_observer(Arc::new(EventRecorder(Arc::clone(&events))));

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let expected = PlayError::InvalidParameter {
                name: "speed".to_owned(),
                value: bad,
            }
            .to_string();
            let rust_err = player.set_playing_rate(bad);
            assert!(
                matches!(&rust_err, Err(FfiError::InvalidArgument { reason }) if reason == &expected),
                "nonfinite rate {bad} must fail with owner message: {rust_err:?}"
            );
            let js_err = player
                .set_playing_rate_js(bad)
                .expect_err("JS setter must reject nonfinite rate immediately");
            let js_msg = js_err.as_string().unwrap_or_default();
            assert!(
                js_msg.contains(&expected),
                "JS error {js_msg:?} must carry owner message {expected:?}"
            );
            assert_rate(&player, 1.0);
        }
        assert!(events.lock().is_empty());

        let mut expected_rate = 1.0_f32;
        for (input, applied, via_js) in [
            (1.5, 1.5, false),
            (0.0, MIN_SPEED, true),
            (-1.0, MIN_SPEED, false),
            (0.75, 0.75, true),
        ] {
            if via_js {
                player
                    .set_playing_rate_js(input)
                    .expect("JS setter admits finite rate");
            } else {
                player
                    .set_playing_rate(input)
                    .expect("Rust facade setter admits finite rate");
            }
            assert_rate(&player, expected_rate);
            drain(&mut queue);
            assert_rate(&player, applied);
            expected_rate = applied;
        }

        let close = control.post(QueueCommand::Close).expect("post close");
        drain(&mut queue);
        answer(close).await.expect("close queue");

        let closed_message = PlayError::Closed.to_string();
        player
            .set_playing_rate(2.0)
            .expect("closed queue mailbox still admits submission nonblockingly");
        assert_rate(&player, 0.75);
        drain(&mut queue);
        wait_until(
            Duration::from_secs(5),
            "closed rate refusal via AudioPlayer",
            || {
                events.lock().iter().any(|event| {
                    matches!(event, FfiPlayerEvent::Error { error } if error == &closed_message)
                })
            },
        )
        .await
        .expect("closed owner refusal reaches PlayerObserver automatically");
        assert_eq!(events.lock().len(), 1);
        assert_rate(&player, 0.75);

        player
            .set_playing_rate_js(1.25)
            .expect("JS setter admits submission nonblockingly on closed queue");
        assert_rate(&player, 0.75);
        drain(&mut queue);
        wait_until(
            Duration::from_secs(5),
            "closed rate refusal via JS setter",
            || {
                events
                    .lock()
                    .iter()
                    .filter(|event| {
                        matches!(event, FfiPlayerEvent::Error { error } if error == &closed_message)
                    })
                    .count()
                    == 2
            },
        )
        .await
        .expect("closed owner refusal from JS setter reaches PlayerObserver");
        assert_eq!(events.lock().len(), 2);
        assert_rate(&player, 0.75);
    }
}
