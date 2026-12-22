use kithara::{
    events::TrackId,
    host::{DeckId, HostOwned},
    link::LinkedHostCommand,
    platform::CancelToken,
    play::{CrossfadeLength, CrossfadeSettings, DeckMixSettingsChange, PlayError},
    queue::{QueueError, Transition},
};
use kithara_command::When;
use tracing::{debug, error};

use super::{DeckRecord, EqMode, record::EqModeChange};
use crate::{
    config::AppConfig,
    engine::DeckCmd,
    mix::{MixState, MixStrip},
    pools::{AppHost, AppQueue},
    state::{GridPost, StateController},
};

/// Owns the deck records and the global mix. A rejected mix edit changes nothing.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct DeckSet {
    #[field(get)]
    host: AppHost,
    #[field(get)]
    mix: MixState,
    #[field(get)]
    records: Vec<DeckRecord>,
}

impl DeckSet {
    /// Letters the engine gives its decks, in build order.
    pub(crate) const LETTERS: [&'static str; 2] = ["a", "b"];

    /// Opens one deck per letter.
    ///
    /// # Errors
    /// Returns [`PlayError`] when the Host rejects a deck.
    pub(crate) fn new(
        config: &AppConfig,
        mut host: AppHost,
        mut controller: impl FnMut(&HostOwned<AppQueue>, &CancelToken, GridPost) -> StateController,
    ) -> Result<Self, PlayError> {
        let count = Self::LETTERS.len();

        let records = Self::LETTERS
            .into_iter()
            .enumerate()
            .map(|(index, letter)| {
                let strip = MixStrip::new(index, count);
                DeckRecord::open(letter, strip, config, &mut host, &mut controller)
            })
            .collect::<Result<_, _>>()?;

        let set = Self {
            host,
            records,
            mix: MixState {
                crossfade_length: config
                    .queue
                    .settings
                    .crossfade
                    .duration
                    .unwrap_or_else(|| CrossfadeSettings::default().duration),
                ..MixState::default()
            },
        };
        if config.eq_bands == EqMode::ThreeBand.bands().len() {
            for record in &set.records {
                record
                    .queue()
                    .set_eq_layout(EqMode::ThreeBand.layout(&record.eq_bands))
                    .map_err(|error| PlayError::InvalidConfiguration {
                        reason: error.to_string(),
                    })?;
            }
        }
        Ok(set)
    }

    /// Applies `cmd` to deck `id`.
    pub(crate) fn apply(&mut self, id: DeckId, cmd: DeckCmd, eq_mode: EqMode, config: &AppConfig) {
        let Some(record) = self.records.iter_mut().find(|record| record.id() == id) else {
            return;
        };

        match cmd {
            DeckCmd::TogglePlay if !record.queue().is_playing() => record.queue().play(),
            #[cfg(not(target_arch = "wasm32"))]
            DeckCmd::Play if !record.queue().is_playing() => record.queue().play(),
            DeckCmd::Pause | DeckCmd::TogglePlay => record.queue().pause(),
            #[cfg(not(target_arch = "wasm32"))]
            DeckCmd::Play => {}
            DeckCmd::Next => {
                if let Err(error) = record.queue().next(Transition::Crossfade) {
                    error!(%error, "advance to next track failed");
                }
            }
            DeckCmd::Prev => {
                if let Err(error) = record.queue().previous(Transition::Crossfade) {
                    error!(%error, "return to previous track failed");
                }
            }
            DeckCmd::SeekFraction(fraction) => record.seek(fraction),
            #[cfg(not(target_arch = "wasm32"))]
            DeckCmd::SeekBy(delta) => record.seek_by(delta),
            #[cfg(not(target_arch = "wasm32"))]
            DeckCmd::SeekPosition {
                queue_rev,
                track_index,
                seconds,
            } => record.seek_position(queue_rev, track_index, seconds),
            DeckCmd::SetEqGain { layout, band, gain } if layout == eq_mode => {
                record.set_eq_gain(band, gain);
            }
            DeckCmd::SetEqGain { layout, band, .. } => {
                debug!(
                    ?layout,
                    ?eq_mode,
                    band,
                    "EQ gain for a replaced band layout rejected"
                );
            }
            DeckCmd::RemoveTrack(track) => Self::remove_track(record, track),
            DeckCmd::SetTempo(tempo) => record.set_tempo(tempo),
            DeckCmd::SetQuality {
                track,
                variant,
                resolved,
            } => record.set_quality(track, variant, resolved, config),
            DeckCmd::ToggleSync => Self::toggle_sync(&self.host, record),
            DeckCmd::Pitch(step) => record.step_pitch(step),
        }
    }

    pub(crate) fn close(&mut self) {
        for record in self.records.drain(..) {
            if let Err(error) = self.host.remove(&record.queue) {
                tracing::error!(
                    deck_id = %record.id(),
                    ?error,
                    "failed to remove deck during shutdown"
                );
            }
        }
    }

    /// Applies `mix` and the strips `edit` returns; stores them only when every
    /// deck accepts.
    ///
    /// # Errors
    /// Returns [`QueueError`] when the mix is invalid or a deck refuses its level.
    fn commit(
        &mut self,
        mix: MixState,
        edit: impl Fn(&DeckRecord) -> MixStrip,
    ) -> Result<(), QueueError> {
        for record in &self.records {
            mix.gains(edit(record))?;
        }

        for record in &self.records {
            let (trim, fader, crossfader) = mix.gains(edit(record))?;
            record
                .queue
                .mix(When::Next, DeckMixSettingsChange::Trim(trim))?;
            record
                .queue
                .mix(When::Next, DeckMixSettingsChange::Volume(fader))?;
            record
                .queue
                .mix(When::Next, DeckMixSettingsChange::Crossfader(crossfader))?;
        }

        for record in &mut self.records {
            record.strip = edit(record);
        }

        self.mix = mix;
        Ok(())
    }

    pub(crate) fn record_mut(&mut self, id: DeckId) -> Option<&mut DeckRecord> {
        self.records.iter_mut().find(|record| record.id() == id)
    }

    fn remove_track(record: &mut DeckRecord, track: TrackId) {
        if let Err(e) = record.queue().remove(track) {
            error!(?track, error = %e, "remove failed");
        } else {
            record.catalogue.remove(track);
            record.bump_queue_rev();
        }
    }

    /// Sends each deck its level from the stored mix.
    ///
    /// # Errors
    /// Returns [`QueueError`] when the mix is invalid or a deck refuses its level.
    pub fn send_levels(&mut self) -> Result<(), QueueError> {
        self.commit(self.mix, |record| record.strip)
    }

    /// Changes the authored length while preserving each deck's gain profile.
    ///
    /// # Errors
    /// Returns invalid settings or a deck's admission refusal.
    pub fn set_crossfade_duration(&mut self, length: CrossfadeLength) -> Result<(), QueueError> {
        CrossfadeSettings {
            duration: length,
            ..CrossfadeSettings::default()
        }
        .validate()
        .map_err(PlayError::from)?;
        for record in &self.records {
            record.queue().set_crossfade_settings(CrossfadeSettings {
                duration: length,
                ..record.queue().crossfade_settings()
            })?;
        }
        self.mix.crossfade_length = length;
        Ok(())
    }

    /// Move the DJ crossfader.
    ///
    /// # Errors
    /// Returns [`QueueError`] when the mix is invalid or a deck refuses its level.
    pub fn set_crossfader(&mut self, position: f32) -> Result<(), QueueError> {
        self.commit(
            MixState {
                position,
                ..self.mix
            },
            |record| record.strip,
        )
    }

    /// Switches every deck to `next`, or none of them; true on success.
    pub(crate) fn set_eq_mode(&mut self, current: EqMode, next: EqMode) -> bool {
        let changes: Option<Vec<EqModeChange>> = self
            .records
            .iter()
            .map(|record| record.eq_mode_change(current, next))
            .collect();
        let Some(changes) = changes else {
            return false;
        };

        let pairs = self.records.iter().zip(&changes);
        for (applied, (record, change)) in pairs.clone().enumerate() {
            if !record.set_eq_layout(&change.next) {
                for (record, change) in pairs.take(applied).rev() {
                    record.set_eq_layout(&change.previous);
                }
                return false;
            }
        }

        for (record, change) in self.records.iter_mut().zip(changes) {
            record.eq_bands = change.gains;
        }

        true
    }

    /// Sets the common output gain through the same admission transaction as the crossfader.
    ///
    /// # Errors
    /// Returns [`QueueError`] when the gain is invalid or a deck refuses its level.
    pub fn set_master_volume(&mut self, volume: f32) -> Result<(), QueueError> {
        self.commit(
            MixState {
                group_master: volume,
                ..self.mix
            },
            |record| record.strip,
        )
    }

    /// The deck's trim before its EQ, in decibels.
    ///
    /// # Errors
    /// Returns [`QueueError`] when the mix is invalid or a deck refuses its level.
    pub fn set_gain(&mut self, id: DeckId, gain: f32) -> Result<(), QueueError> {
        self.commit(self.mix, |record| {
            if record.id() == id {
                MixStrip {
                    gain,
                    ..record.strip
                }
            } else {
                record.strip
            }
        })
    }

    /// The deck's output fader after its FX units, `0.0..=1.0`.
    ///
    /// # Errors
    /// Returns [`QueueError`] when the mix is invalid or a deck refuses its level.
    pub fn set_fader(&mut self, id: DeckId, fader: f32) -> Result<(), QueueError> {
        self.commit(self.mix, |record| {
            if record.id() == id {
                MixStrip {
                    fader,
                    ..record.strip
                }
            } else {
                record.strip
            }
        })
    }

    /// Waits for the host's answer; the deck keeps the change only once accepted.
    fn toggle_sync(host: &AppHost, record: &mut DeckRecord) {
        let deck = record.id();
        let on = !record.shows_sync();
        match host.ask(LinkedHostCommand::Sync { deck, on }) {
            Ok(()) => record.sync_landed(on),
            Err(error) => error!(%deck, on, %error, "sync refused"),
        }
    }
}

impl Drop for DeckSet {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(all(test, feature = "mock"))]
pub(crate) mod mock {
    use super::{AppHost, DeckSet};

    pub(crate) fn host(set: &mut DeckSet) -> &mut AppHost {
        &mut set.host
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use kithara::{
        host::{DeckId, HostConfig},
        platform::{
            CancelToken,
            sync::{Arc, Mutex},
            thread,
            time::{Duration, WallInstant},
        },
        play::{PlayError, Trim},
        queue::{QueueError, Transition},
    };
    use kithara_test_utils::off_thread::OffThread;

    use super::{DeckRecord, DeckSet, mock};
    use crate::{
        analysis::fixtures::{self, constant_fifth_wav, constant_tenth_wav},
        deck::EqMode,
        gui::rig::Rig,
        mock::Capture,
        pools,
        state::{UiState, test_fixture::controller_on},
    };

    async fn deck_set() -> OffThread<DeckSet> {
        OffThread::spawn("app-host", || {
            Ok::<_, Infallible>(open_deck_set(&CancelToken::root()))
        })
        .await
        .expect("deck set fixture is infallible")
    }

    fn open_deck_set(shutdown: &CancelToken) -> DeckSet {
        let config = fixtures::app_config(shutdown, fixtures::memory_store());
        let host = pools::host(HostConfig::offline(config.worker.pools().clone()).build())
            .expect("test host");

        DeckSet::new(&config, host, |queue, cancel, _grids| {
            let state = Arc::new(Mutex::new(UiState::new(queue.control())));
            controller_on(queue.control().clone(), cancel.child(), state)
        })
        .expect("host accepts the decks")
    }

    fn id(set: &DeckSet, letter: &str) -> DeckId {
        set.records
            .iter()
            .find(|record| record.letter == letter)
            .map(DeckRecord::id)
            .expect("the set holds the deck")
    }

    #[kithara::test(native, tokio)]
    async fn a_mixer_mode_change_restarts_every_deck_in_the_written_mode() {
        use kithara::platform::tokio::{runtime::Handle, task};

        let dir = tempfile::tempdir().expect("temporary preferences directory");
        let path = dir.path().join("preferences.yaml");
        let read_path = path.clone();
        let overlay = dir.path().join("operator.yaml");
        let read_overlay = overlay.clone();
        let preferences = task::spawn_sync(move || {
            std::fs::write(&read_overlay, "queue:\n  mixer:\n    eq_bands: 3\n")
                .expect("operator mixer overlay");
            crate::document::Config::load_at(Some(&read_overlay), None, &read_path)
                .expect("initial document")
                .preferences()
                .expect("desktop preferences")
        })
        .await
        .expect("loader finishes");
        let writer = preferences.writer(&Handle::current());
        let commands = writer.clone();
        let rig = OffThread::spawn("preferences-engine", move || {
            Ok::<_, Infallible>(Rig::offline_with(|config| {
                config.eq_bands = EqMode::ThreeBand.bands().len();
                config.preferences = Some(commands);
            }))
        })
        .await
        .expect("engine fixture");
        rig.call(|rig| {
            rig.engine.apply(crate::engine::Envelope {
                seq: 1,
                command: crate::engine::Command::App(crate::engine::AppCmd::SetEqMode(
                    EqMode::FourBand,
                )),
            });
            rig.engine.publish();
            assert_eq!(rig.snapshots.load().eq_mode, EqMode::FourBand);
        })
        .await;
        writer.flush().await;
        rig.close().await;

        let restarted = OffThread::spawn("preferences-restart", move || {
            let document = crate::document::Config::load_at(Some(&overlay), None, &path)
                .expect("restart reads persisted preferences above the operator mixer");
            let shutdown = CancelToken::root();
            let mut config = fixtures::app_config(&shutdown, fixtures::memory_store());
            config.apply(document.app());
            config.queue = document.queue();
            assert_eq!(config.queue.mixer.eq_bands, Some(3));
            assert_eq!(EqMode::from(config.eq_bands), EqMode::FourBand);
            let host = pools::host(HostConfig::offline(config.worker.pools().clone()).build())
                .expect("restart host");
            Ok::<_, Infallible>(
                DeckSet::new(&config, host, |queue, cancel, _grids| {
                    let state = Arc::new(Mutex::new(UiState::new(queue.control())));
                    controller_on(queue.control().clone(), cancel.child(), state)
                })
                .expect("restart decks"),
            )
        })
        .await
        .expect("restart fixture");
        restarted
            .call(|set| {
                assert_eq!(set.records().len(), DeckSet::LETTERS.len());
                assert!(
                    set.records()
                        .iter()
                        .all(|record| record.eq_bands.len() == EqMode::FourBand.bands().len())
                );
                assert!(
                    set.records()
                        .iter()
                        .all(|record| record.queue().eq_band_count()
                            == EqMode::FourBand.bands().len())
                );
            })
            .await;
        restarted.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn decks_own_independent_players_and_share_one_session() {
        let set = deck_set().await;
        set.call(|set| {
            assert_eq!(set.records().len(), DeckSet::LETTERS.len());

            for (i, a) in set.records().iter().enumerate() {
                for b in set.records().iter().skip(i + 1) {
                    assert_ne!(a.id(), b.id());
                }
            }

            // Only accepted if they share one session (a foreign one is rejected).
            set.send_levels().expect("all decks share one session");
        })
        .await;
        set.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn failed_apply_rolls_the_app_mix_back() {
        let set = deck_set().await;
        set.call(|set| {
            set.set_crossfader(0.25).expect("valid crossfader");
            let before = *set.mix();

            let err = set.set_crossfader(1.5).expect_err("invalid position");
            assert!(matches!(
                err,
                QueueError::Play(PlayError::MixPosition { .. })
            ));
            assert_eq!(set.mix(), &before);

            let deck = id(set, "b");
            let strip = set.record_mut(deck).map(|record| record.strip);
            let err = set
                .set_gain(deck, f32::NAN)
                .expect_err("a gain that is not a number");
            assert!(matches!(err, QueueError::Play(PlayError::MixLevel { .. })));
            assert_eq!(set.record_mut(deck).map(|record| record.strip), strip);
        })
        .await;
        set.close().await;
    }

    const DECK_A: f32 = 0.2;
    const DECK_B: f32 = 0.1;
    const TOL: f32 = 1e-3;

    /// The value every sample of `block` holds, if they hold one.
    fn plateau(block: &[f32]) -> Option<f32> {
        let (first, rest) = block.split_first()?;
        rest.iter()
            .all(|sample| (sample - first).abs() < TOL)
            .then_some(*first)
    }

    struct Playing {
        set: DeckSet,
        shutdown: CancelToken,
        rendered: u64,
    }

    impl Playing {
        const BLOCK: u64 = 1024;

        fn block(&mut self) -> Capture {
            let end = self.rendered + Self::BLOCK;
            let mut block = Capture::default();
            crate::mock::render_into(
                mock::host(&mut self.set),
                self.rendered..end,
                &self.shutdown,
                &mut block,
            )
            .expect("the offline mix renders");
            self.rendered = end;
            block
        }

        fn open(a: &str, b: &str) -> Self {
            let shutdown = CancelToken::root();
            let set = open_deck_set(&shutdown);

            for (record, url) in set.records().iter().zip([a, b]) {
                let queue = record.queue();
                let track = queue.append(url).expect("the deck takes the track");
                queue
                    .select(track, Transition::None)
                    .expect("the deck selects the track");
                queue.play();
            }

            Self {
                set,
                shutdown,
                rendered: 0,
            }
        }

        /// Renders until a block holds `expected`; a block holding one of
        /// `wrong` fails.
        fn sounds(&mut self, what: &str, expected: f32, wrong: &[f32]) {
            let deadline = WallInstant::now() + Rig::DEADLINE;

            loop {
                if let Some(level) = plateau(self.block().samples()) {
                    assert!(
                        wrong.iter().all(|value| (level - value).abs() >= TOL),
                        "{what}: a block holds {level}, the mix of a wrong level"
                    );
                    if (level - expected).abs() < TOL {
                        return;
                    }
                }

                assert!(
                    WallInstant::now() < deadline,
                    "{what}: no block holds {expected} within {:?}",
                    Rig::DEADLINE
                );
                thread::paced_backoff(Duration::from_millis(5));
            }
        }
    }

    async fn playing(a: String, b: String) -> OffThread<Playing> {
        OffThread::spawn("app-host", move || {
            Ok::<_, Infallible>(Playing::open(&a, &b))
        })
        .await
        .expect("playing deck set fixture is infallible")
    }

    #[kithara::test(native, tokio)]
    async fn a_crossfader_move_sounds_the_deck_on_its_side(
        constant_fifth_wav: String,
        constant_tenth_wav: String,
    ) {
        let decks = playing(constant_fifth_wav, constant_tenth_wav).await;
        decks
            .call(|decks| {
                decks.set.set_crossfader(0.0).expect("crossfader to A");
                decks.sounds("crossfader at A", DECK_A, &[DECK_B, DECK_A + DECK_B]);

                decks.set.set_crossfader(1.0).expect("crossfader to B");
                decks.sounds("crossfader at B", DECK_B, &[DECK_A, DECK_A + DECK_B]);
            })
            .await;
        decks.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn a_gain_scales_its_deck_alone_and_leaves_its_content_volume(
        constant_fifth_wav: String,
        constant_tenth_wav: String,
    ) {
        /// The share of a bus the crossfader centre passes: -3 dB.
        const CENTRE: f32 = std::f32::consts::FRAC_1_SQRT_2;
        /// -12 dB, the bottom of the gain knob.
        const GAIN: f32 = -12.0;
        // The linear trim `Trim::at_db` sends for `GAIN`.
        let amplitude = f32::from(Trim::at_db(GAIN).expect("the knob's bottom"));

        let decks = playing(constant_fifth_wav, constant_tenth_wav).await;
        decks
            .call(move |decks| {
                decks
                    .set
                    .set_gain(id(&decks.set, "b"), GAIN)
                    .expect("gain deck b");
                decks.sounds(
                    "deck b gained at the crossfader centre",
                    CENTRE * (DECK_A + amplitude * DECK_B),
                    &[
                        DECK_A + DECK_B,
                        CENTRE * (DECK_A + DECK_B),
                        CENTRE * (amplitude * DECK_A + DECK_B),
                        CENTRE * amplitude * (DECK_A + DECK_B),
                    ],
                );

                for record in decks.set.records() {
                    assert_eq!(f32::from(record.queue().mix_settings().volume()), 1.0);
                }
            })
            .await;
        decks.close().await;
    }
}
