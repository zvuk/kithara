use kithara::ui::render::{Node, Scope};

use super::{
    audio::AudioNode,
    broadcast::BroadcastNode,
    clock::ClockNode,
    deck::{DeckNode, DecksNode, EngineNode},
    library::{LibraryNode, SourcesNode},
    mix::{MixNode, PlayerNode, StripsNode},
    recording::RecordingNode,
    stage::{DeckTempo, TempoNode, VisNode},
    ui::UiNode,
};
use crate::{
    broadcast::Broadcaster,
    gui::{app::Kithara, settings::SettingsNode},
};

pub(in crate::gui) struct ReadRoot<'a> {
    broadcast: BroadcastNode<'a>,
    recording: RecordingNode<'a>,
    audio: AudioNode<'a>,
    clock: ClockNode<'a>,
    engine: EngineNode,
    library: LibraryNode<'a>,
    mix: MixNode<'a>,
    player: PlayerNode<'a>,
    mixer: StripsNode<'a>,
    settings: SettingsNode<'a>,
    source: SourcesNode<'a>,
    tempo: TempoNode,
    ui: UiNode<'a>,
    decks: Vec<DeckNode<'a>>,
    vis: VisNode<'a>,
}

impl<'a> ReadRoot<'a> {
    pub(in crate::gui) fn new(state: &'a Kithara) -> Self {
        let cache = &state.ui.cache;
        let focus = cache.focus_deck();
        let snapshot = &*state.snapshot;

        let decks: Vec<DeckNode<'a>> = snapshot
            .decks
            .iter()
            .filter_map(|deck| {
                let deck_cache = cache.deck(deck.letter)?;
                Some(
                    DeckNode::new(deck, deck_cache, snapshot.eq_mode, deck.letter == focus)
                        .with_text(state.ui.package.text()),
                )
            })
            .collect();
        let engine = EngineNode::new(&decks);

        let tempos: Vec<DeckTempo> = snapshot
            .decks
            .iter()
            .map(|deck| DeckTempo {
                bpm: deck.analysis.bpm,
                focused: deck.letter == focus,
                position: deck.position.max(0.0),
            })
            .collect();

        Self {
            audio: AudioNode::new(snapshot),
            decks,
            clock: ClockNode::new(&cache.master_bpm, f64::from(snapshot.tempo)),
            engine,
            library: LibraryNode::new(&state.library, !Kithara::PICKS_FOLDERS),
            settings: SettingsNode::new(&state.settings, snapshot),
            source: SourcesNode::new(&state.library, &snapshot.track_facts),
            broadcast: BroadcastNode::new(&snapshot.broadcast, Broadcaster::is_available()),
            recording: RecordingNode::new(&snapshot.recording),
            mix: MixNode::new(&snapshot.mix, &cache.crossfade_duration),
            mixer: StripsNode::new(snapshot),
            player: PlayerNode::new(&snapshot.mix, &snapshot.decks),
            tempo: TempoNode::new(&tempos),
            vis: VisNode::new(&cache.stage, &tempos),
            ui: UiNode::new(
                cache.layout(),
                &cache.modules,
                &cache.window,
                &state.config_path,
                state.ui.module_states(),
                cache.notice(),
                &cache.open_url,
            ),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a ReadRoot<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let node: Box<dyn Node<'a> + 'a> = match segment {
            "broadcast" => Box::new(&self.broadcast),
            "recording" => Box::new(&self.recording),
            "audio" => Box::new(&self.audio),
            "clock" => Box::new(self.clock),
            "library" => Box::new(&self.library),
            "deck" => Box::new(DecksNode::new(&self.decks)),
            "engine" => Box::new(self.engine),
            "mix" => Box::new(self.mix),
            "mixer" => Box::new(self.mixer),
            "player" => Box::new(self.player),
            "settings" => Box::new(&self.settings),
            "source" => Box::new(&self.source),
            "tempo" => Box::new(&self.tempo),
            "vis" => Box::new(self.vis),
            "ui" => Box::new(&self.ui),
            _ => return None,
        };
        Some(node)
    }
}

#[cfg(test)]
mod tests {
    use std::{mem, num::NonZeroU32};

    use ::kithara::{
        abr::AbrMode,
        analysis::{KeyEstimate, Mode, MusicalKey, PitchClass, TrackAnalysis},
        decode::TrackMetadata,
        effects::GainDb,
        platform::{time::Duration, tokio::runtime::Handle},
        play::{
            AppliedDither, ConversionPreservation, DeviceStage, OutputMode, PathEvidence,
            PathInputs, PcmRepresentation, Pitch, ResamplerStage, SignalPathSnapshot,
            StageEvidence, TrackSettings, TransportOrigin,
        },
        signal::{ChannelLayout, SampleDomain},
        stream::{AudioCodec, ContainerFormat, MediaInfo},
        ui::{
            render::{ReadValue, Reads, TableCell, Walk, WaveBands, WaveBucket},
            skin::ColorRole,
        },
        warp::{Semitones, WarpControls},
    };
    use iced::Size;
    use image::ImageFormat;
    use kithara_test_utils::{kithara, wait_until};

    use super::*;
    use crate::{
        analysis::{
            TrackFacts,
            fixtures::{self, short_wav},
        },
        deck::{DeckSet, EqMode, TempoPercent},
        engine::{DeckSnapshot, EngineSnapshot},
        gui::{
            library::{Library, StartupSource},
            settings::Settings,
            test_fixture::{self, Probe},
            ui::{
                cache::{DeckCache, DeckLayout, StageView, ViewCache},
                endpoints::readable_endpoints,
                modules::Modules,
                window::WindowState,
            },
        },
        mix::{MixState, MixStrip},
        pools::AppTrackSource,
        signal::SignalPathView,
        sources::build_resource_config,
        state::{AbrVariant, UiState, covered},
    };

    struct Fixture {
        package: std::rc::Rc<crate::gui::ui::package::Package>,
        settings: Settings,
        eq_mode: EqMode,
        library: Library,
        facts: std::collections::BTreeMap<String, TrackFacts>,
        mix: MixState,
        modules: Modules,
        stage: StageView,
        decks: Vec<(UiState, Vec<GainDb>, DeckCache)>,
        window: WindowState,
        open_url: crate::gui::open_url::OpenUrlState,
        broadcast_available: bool,
    }

    impl Fixture {
        fn new(tempos: [&str; 2]) -> Self {
            let (package, library) = test_fixture::mount(
                None,
                vec![StartupSource::registered(vec!["dropped.mp3".to_string()])],
            )
            .expect("the shipped package mounts the startup source");
            Self {
                package,
                settings: test_fixture::bare_settings(),
                library,
                facts: std::collections::BTreeMap::new(),
                modules: Modules::default(),
                window: WindowState::default(),
                open_url: crate::gui::open_url::OpenUrlState::default(),
                broadcast_available: false,
                mix: MixState::default(),
                stage: StageView::default(),
                eq_mode: EqMode::default(),
                decks: tempos.into_iter().map(deck).collect(),
            }
        }

        fn root<'a>(&'a self, shown: &'a EngineSnapshot) -> ReadRoot<'a> {
            let decks: Vec<DeckNode<'_>> = shown
                .decks
                .iter()
                .zip(&self.decks)
                .map(|(deck, (_, _, cache))| {
                    DeckNode::new(deck, cache, self.eq_mode, deck.letter == "a")
                        .with_text(self.package.text())
                })
                .collect();
            let engine = EngineNode::new(&decks);

            let tempos: Vec<DeckTempo> = shown
                .decks
                .iter()
                .map(|deck| DeckTempo {
                    bpm: deck.analysis.bpm,
                    focused: deck.letter == "a",
                    position: deck.position.max(0.0),
                })
                .collect();

            ReadRoot {
                audio: AudioNode::new(shown),
                settings: SettingsNode::new(&self.settings, shown),
                decks,
                clock: ClockNode::new("124.00", 124.0),
                library: LibraryNode::new(&self.library, true),
                source: SourcesNode::new(&self.library, &self.facts),
                engine,
                broadcast: BroadcastNode::new(&shown.broadcast, self.broadcast_available),
                recording: RecordingNode::new(&shown.recording),
                mix: MixNode::new(&self.mix, "1"),
                mixer: StripsNode::new(shown),
                player: PlayerNode::new(&self.mix, &shown.decks),
                tempo: TempoNode::new(&tempos),
                vis: VisNode::new(&self.stage, &tempos),
                ui: UiNode::new(
                    DeckLayout::Dual,
                    &self.modules,
                    &self.window,
                    "",
                    [crate::gui::ui::modules::Visibility::Shown; 4],
                    None,
                    &self.open_url,
                ),
            }
        }

        fn shown(&self) -> EngineSnapshot {
            let count = self.decks.len();
            let mut snapshot = EngineSnapshot::unpublished();

            snapshot.decks = DeckSet::LETTERS
                .into_iter()
                .zip(&self.decks)
                .enumerate()
                .map(|(at, (letter, (ui, eq_bands, _)))| {
                    DeckSnapshot::builder()
                        .id(::kithara::warp::BeatGridId::allocate().expect("a fixture deck id"))
                        .letter(letter)
                        .strip(MixStrip::new(at, count))
                        .eq_bands(eq_bands.clone())
                        .tempo(TempoPercent::DEFAULT)
                        .synced(false)
                        .settings(TrackSettings::default())
                        .warp_controls_available(true)
                        .state(ui)
                        .build()
                })
                .collect();

            snapshot
        }
    }

    fn hls_ladder() -> Vec<AbrVariant> {
        vec![
            AbrVariant {
                index: 0,
                label: "128k".to_string(),
                detail: "128 kbps \u{b7} AAC".to_string(),
            },
            AbrVariant {
                index: 1,
                label: "320k".to_string(),
                detail: "320 kbps \u{b7} AAC".to_string(),
            },
        ]
    }

    fn deck(tempo: &str) -> (UiState, Vec<GainDb>, DeckCache) {
        let mut ui = UiState::empty();
        ui.track_name = "Loaded".to_string();
        ui.duration = 120.0;
        ui.abr_variants = hls_ladder();

        let mut cache = DeckCache::default();
        cache.tempo = tempo.to_string();
        cache.remain = "-02:00".to_string();
        cache.subtitle = "file".to_string();
        cache.view.zoom = Some(1.0);

        (ui, vec![GainDb::default(); 3], cache)
    }

    fn fixture_in(mode: EqMode) -> Fixture {
        let mut fixture = Fixture::new(["+2.0%", "-1.0%"]);
        fixture.eq_mode = mode;

        for (_, eq_bands, _) in &mut fixture.decks {
            *eq_bands = vec![GainDb::default(); mode.bands().len()];
        }

        fixture
    }

    #[kithara::test]
    fn a_source_builds_its_rows_only_when_they_are_read() {
        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        let (probe, calls) = Probe::registered("menu.module.library");
        fixture.library = test_fixture::mount(
            None,
            vec![
                StartupSource::registered(vec!["dropped.mp3".to_string()]),
                probe,
            ],
        )
        .map(|(_, library)| library)
        .expect("the shipped package mounts both sources");
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        assert!(walk.get("library.tree").is_some());
        assert!(
            walk.get(&format!("source.status@source={}", Probe::ID))
                .is_some()
        );
        assert!(walk.get("source.rows@source=startup").is_some());
        assert_eq!(calls.borrow().rows, 0, "nothing read the probe's rows");

        assert!(
            walk.get(&format!("source.rows@source={}", Probe::ID))
                .is_some()
        );
        assert_eq!(calls.borrow().rows, 1);
    }

    #[kithara::test]
    fn a_source_fault_is_worded_by_the_shell_catalog() {
        const REASON: kithara_app_library::SourceFault =
            kithara_app_library::SourceFault::AuthExpired;
        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        fixture.library = test_fixture::mount(
            None,
            vec![
                StartupSource::registered(Vec::new()),
                Probe::faulted("menu.module.library", REASON),
            ],
        )
        .map(|(_, library)| library)
        .expect("the shipped package mounts both sources");
        let shown = fixture.shown();
        let root = fixture.root(&shown);

        assert_eq!(
            Walk::new(&root).get(&format!("source.status@source={}", Probe::ID)),
            Some(ReadValue::Text("Your session expired. Sign in again"))
        );
    }

    #[kithara::test]
    fn source_capabilities_drive_controls_without_provider_names() {
        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        let (probe, _) = Probe::registered("menu.module.library");
        fixture.library =
            test_fixture::mount(None, vec![StartupSource::registered(Vec::new()), probe])
                .map(|(_, library)| library)
                .expect("sources mount");
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);
        for (endpoint, source, expected) in [
            ("can_search", "probe", true),
            ("search_hidden", "probe", false),
            ("can_search", "startup", false),
            ("search_hidden", "startup", true),
            ("offline_supported", "startup", true),
            ("quality_hidden", "probe", true),
            ("account_hidden", "probe", true),
            ("playlist.add_remove", "probe", false),
            ("playlist.reorder", "probe", false),
            ("radio.track", "probe", false),
            ("radio.playlist", "probe", false),
        ] {
            assert_eq!(
                walk.get(&format!("source.capabilities.{endpoint}@source={source}")),
                Some(ReadValue::Bool(expected)),
                "{endpoint}"
            );
        }
        assert_eq!(
            walk.get("source.fault.kind@source=startup"),
            Some(ReadValue::Text(""))
        );
        assert_eq!(
            walk.get("source.fault.retry_after@source=startup"),
            Some(ReadValue::Scalar(0.0))
        );
        assert_eq!(
            walk.get("source.fault.recoverable@source=startup"),
            Some(ReadValue::Bool(false))
        );
    }

    #[kithara::test(timeout(Long))]
    fn fault_reads_preserve_category_cooldown_and_recovery() {
        use kithara_app_library::{RefusalReason, SourceFault};

        for (fault, kind, recoverable, cooldown) in [
            (SourceFault::AuthRequired, "auth_required", false, None),
            (SourceFault::AuthExpired, "auth_expired", false, None),
            (SourceFault::Connectivity, "connectivity", true, None),
            (
                SourceFault::RateLimited {
                    retry_after_secs: Some(23),
                },
                "rate_limited",
                true,
                Some(23.0),
            ),
            (
                SourceFault::Refused(RefusalReason::Unavailable),
                "unavailable",
                false,
                None,
            ),
            (
                SourceFault::Refused(RefusalReason::Network),
                "network_refused",
                false,
                None,
            ),
            (
                SourceFault::Refused(RefusalReason::ServiceRefused),
                "service_refused",
                true,
                None,
            ),
            (SourceFault::DrmKeyRefused, "drm_key_refused", false, None),
            (
                SourceFault::UnsupportedRange,
                "unsupported_range",
                false,
                None,
            ),
            (
                SourceFault::UnsupportedMedia,
                "unsupported_media",
                false,
                None,
            ),
            (
                SourceFault::Unsupported("auth expired"),
                "unsupported",
                false,
                None,
            ),
            (SourceFault::Cancelled, "cancelled", false, None),
            (SourceFault::InvalidInput, "invalid_input", false, None),
        ] {
            let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
            fixture.library =
                test_fixture::mount(None, vec![Probe::faulted("menu.module.library", fault)])
                    .map(|(_, library)| library)
                    .expect("source mounts");
            let shown = fixture.shown();
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);
            assert_eq!(
                walk.get("source.fault.kind@source=probe"),
                Some(ReadValue::Text(kind))
            );
            assert_eq!(
                walk.get("source.fault.recoverable@source=probe"),
                Some(ReadValue::Bool(recoverable))
            );
            assert_eq!(
                walk.get("source.fault.retry_after@source=probe"),
                Some(ReadValue::Scalar(cooldown.unwrap_or(0.0)))
            );
            assert_eq!(
                walk.get("source.fault.retry_after_known@source=probe"),
                Some(ReadValue::Bool(cooldown.is_some()))
            );
            assert_eq!(
                walk.get("source.fault.offline@source=probe"),
                Some(ReadValue::Bool(fault == SourceFault::Connectivity))
            );
            let key = format!("library.fault.{kind}");
            let words = fixture
                .library
                .status_words(kithara_app_library::PageStatus::Fault(fault));
            assert!(!words.is_empty(), "{key}");
            assert_eq!(
                walk.get("source.fault@source=probe"),
                Some(ReadValue::Text(words))
            );
            assert_eq!(
                walk.get("source.status@source=probe"),
                Some(ReadValue::Text(words))
            );
        }
    }

    #[kithara::test]
    fn the_waveform_read_carries_what_the_snapshot_has_not_covered() {
        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        fixture.decks[0]
            .0
            .set_analysis(Some(covered(&[(0, 200), (400, 1_000)], Some(1_000)).into()));
        fixture.decks[1]
            .0
            .set_analysis(Some(covered(&[(0, 1_000)], Some(1_000)).into()));
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        let Some(ReadValue::Waveform(partial)) = walk.get("deck.playback.waveform@deck=a") else {
            panic!("the deck publishes a waveform");
        };
        assert_eq!(partial.unready, [[0.2, 0.4]]);

        let Some(ReadValue::Waveform(whole)) = walk.get("deck.playback.waveform@deck=b") else {
            panic!("the deck publishes a waveform");
        };
        assert!(whole.unready.is_empty(), "{:?}", whole.unready);
    }

    #[kithara::test]
    fn the_menu_marks_the_rung_in_force_and_hides_the_slots_the_ladder_lacks() {
        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        fixture.decks[0].0.abr_mode = Some(AbrMode::manual(1));
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        assert_eq!(
            walk.get("deck.stream.quality_hidden@deck=a"),
            Some(ReadValue::Bool(false)),
        );
        assert_eq!(
            walk.get("deck.stream.variant_active@deck=a,variant=1"),
            Some(ReadValue::Bool(true)),
        );
        for absent in [
            "deck.stream.variant_active@deck=a,variant=auto",
            "deck.stream.variant_active@deck=a,variant=0",
        ] {
            assert_eq!(walk.get(absent), Some(ReadValue::Bool(false)), "{absent}");
        }
        assert_eq!(
            walk.get("deck.stream.variant_sub@deck=a,variant=1"),
            Some(ReadValue::Text("320 kbps \u{b7} AAC")),
        );
        assert_eq!(
            walk.get("deck.stream.variant_hidden@deck=a,variant=2"),
            Some(ReadValue::Bool(true)),
            "the ladder has two rungs, so the third slot stays hidden",
        );
    }

    #[kithara::test(native, tokio)]
    async fn the_read_tree_answers_every_key_the_renderer_asks_for(short_wav: String) {
        const DERIVED: [&str; 1] = ["deck.playback.position_normalized"];

        let config = test_fixture::config(&Handle::current());
        let (host, queue) = fixtures::queue_off().await;

        let mut source = build_resource_config(&short_wav, &config).expect("fixture source");
        source.set_metadata(TrackMetadata {
            artwork: Some(test_fixture::cover([255, 0, 0], ImageFormat::Png)),
            ..TrackMetadata::default()
        });
        let source = AppTrackSource::from(source);

        host.call(move |(_, queue)| queue.append(source).expect("fixture track"))
            .await;

        let mut covered = fixture_in(EqMode::ThreeBand);
        covered.decks[0].0.tracks = queue.tracks();
        covered.decks[0].0.current_track_index = Some(0);

        let mut snapshot = EngineSnapshot::unpublished();
        snapshot.decks = covered.shown().decks;
        observe_decks(&mut snapshot.decks);

        let mut cache = ViewCache::default();
        let runtime = Handle::current();
        wait_until(Duration::from_secs(2), "fixture artwork is decoded", || {
            cache.refresh(&snapshot, &runtime);
            cache
                .deck("a")
                .is_some_and(|deck| deck.artwork.image().is_some())
        })
        .await
        .expect("fixture artwork completes");

        covered.decks[0].2.artwork =
            mem::take(&mut cache.deck_mut("a").expect("fixture cache").artwork);

        let documented = readable_endpoints().map(|(id, scopes)| {
            let scope: Vec<String> = scopes
                .iter()
                .map(|scope| match *scope {
                    "deck" => "deck=a".to_owned(),
                    "source" => "source=startup".to_owned(),
                    "column" => "column=artist".to_owned(),
                    "module" => "module=ov".to_owned(),
                    other => format!("{other}=0"),
                })
                .collect();
            if scope.is_empty() {
                id.to_string()
            } else {
                format!("{id}@{}", scope.join(","))
            }
        });
        let synthesized = DERIVED.into_iter().map(|id| format!("{id}@deck=b"));
        let mut unowned: Vec<String> = documented.chain(synthesized).collect();
        for mut fixture in [covered, fixture_in(EqMode::FourBand)] {
            fixture.library.set_column_width("startup", "artist", 200.0);
            let mut shown = fixture.shown();
            shown.decks[0].analysis.key = Some(MusicalKey {
                mode: Mode::Minor,
                tonic: PitchClass::A,
            });
            observe_decks(&mut shown.decks);
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);
            unowned.retain(|key| walk.get(key).is_none());
        }
        assert!(unowned.is_empty(), "no owner answers {unowned:?}");
        config.shutdown.cancel();

        let fixture = Fixture::new(["+2.0%", "-1.0%"]);
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);
        assert_eq!(
            walk.get("deck.playback.tempo@deck=a"),
            Some(ReadValue::Text("+2.0%")),
        );
        assert_eq!(
            walk.get("deck.playback.tempo@deck=b"),
            Some(ReadValue::Text("-1.0%")),
        );
        assert_eq!(
            walk.get("deck.playback.tempo@deck=c"),
            None,
            "the session has two decks",
        );
        host.close().await;
    }

    #[kithara::test]
    fn the_air_controls_hide_when_the_build_carries_no_packager() {
        let fixture = Fixture::new(["+0.0%", "+0.0%"]);
        let shown = fixture.shown();
        let root = fixture.root(&shown);

        assert_eq!(
            Walk::new(&root).get("broadcast.hidden"),
            Some(ReadValue::Bool(true)),
            "the stand-in packager is the one a build without the feature has",
        );

        let mut fixture = fixture;
        fixture.broadcast_available = true;
        let shown = fixture.shown();
        let root = fixture.root(&shown);

        assert_eq!(
            Walk::new(&root).get("broadcast.hidden"),
            Some(ReadValue::Bool(false))
        );
    }

    #[kithara::test]
    fn the_key_lock_hides_on_a_deck_that_cannot_hold_the_pitch() {
        let fixture = Fixture::new(["+0.0%", "+0.0%"]);
        let mut shown = fixture.shown();
        shown.decks[0].warp_controls_available = false;
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        assert_eq!(
            walk.get("deck.key.lock_hidden@deck=a"),
            Some(ReadValue::Bool(true))
        );
        assert_eq!(
            walk.get("deck.key.lock_hidden@deck=b"),
            Some(ReadValue::Bool(false))
        );
    }

    #[kithara::test]
    fn the_menu_states_what_the_only_window_draws() {
        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        {
            let shown = fixture.shown();
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);

            assert_eq!(
                walk.get("ui.window.title@window=1"),
                Some(ReadValue::Text("WINDOW 1 \u{b7} 2 DECKS"))
            );
            assert_eq!(
                walk.get("ui.window.caption@window=1"),
                Some(ReadValue::Text("1280 \u{d7} 760 \u{b7} 4 MOD."))
            );
            assert_eq!(
                walk.get("ui.window.active@window=1"),
                Some(ReadValue::Bool(true))
            );
            assert_eq!(
                walk.get("ui.window.close_hidden@window=1"),
                Some(ReadValue::Bool(true)),
                "the only window offers no way to close itself from the list",
            );
        }

        fixture.modules.toggle("ov");
        fixture.window.set_size(Size::new(1600.0, 900.0));
        fixture.window.refresh(DeckLayout::Single, &fixture.modules);
        let shown = fixture.shown();
        let root = fixture.root(&shown);

        assert_eq!(
            Walk::new(&root).get("ui.window.caption@window=1"),
            Some(ReadValue::Text("1600 \u{d7} 900 \u{b7} 3 MOD.")),
        );
    }

    #[kithara::test]
    fn a_module_the_menu_switches_off_leaves_the_layout() {
        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        {
            let shown = fixture.shown();
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);

            assert_eq!(
                walk.get("ui.module.on@module=ov"),
                Some(ReadValue::Bool(true)),
                "every module the app lays out starts on",
            );
            assert_eq!(
                walk.get("ui.module.hidden@module=ov"),
                Some(ReadValue::Bool(false))
            );
            assert_eq!(
                walk.get("ui.modules.count"),
                Some(ReadValue::Text("4 OF 4"))
            );
        }

        fixture.modules.toggle("ov");
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        assert_eq!(
            walk.get("ui.module.on@module=ov"),
            Some(ReadValue::Bool(false))
        );
        assert_eq!(
            walk.get("ui.module.hidden@module=ov"),
            Some(ReadValue::Bool(true))
        );
        assert_eq!(
            walk.get("ui.modules.count"),
            Some(ReadValue::Text("3 OF 4"))
        );
        assert_eq!(
            walk.get("ui.module.on@module=mix"),
            Some(ReadValue::Bool(true)),
            "one cell switches one pane",
        );
    }

    #[kithara::test]
    fn the_menu_reads_the_layout_in_force() {
        let fixture = Fixture::new(["+0.0%", "+0.0%"]);
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        assert_eq!(
            walk.get("ui.layout.selected@layout=2"),
            Some(ReadValue::Bool(true)),
            "the app lays out two decks",
        );
        assert_eq!(
            walk.get("ui.layout.selected@layout=1"),
            Some(ReadValue::Bool(false))
        );
        assert_eq!(
            walk.get("ui.layouts.active"),
            Some(ReadValue::Text("2 DECKS"))
        );
        assert_eq!(
            walk.get("ui.app.version"),
            Some(ReadValue::Text(env!("CARGO_PKG_VERSION")))
        );
    }

    #[kithara::test]
    fn every_deck_reads_the_shared_eq_mode() {
        for (mode, bands) in [(EqMode::ThreeBand, 3.0), (EqMode::FourBand, 4.0)] {
            let fixture = fixture_in(mode);
            let shown = fixture.shown();
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);

            for deck in ["a", "b"] {
                assert_eq!(
                    walk.get(&format!("deck.eq.bands@deck={deck}")),
                    Some(ReadValue::Scalar(bands)),
                    "the strip draws as many bands as the mode has",
                );
                for rung in [3.0, 4.0] {
                    assert_eq!(
                        walk.get(&format!("deck.eq.selected@bands={rung},deck={deck}")),
                        Some(ReadValue::Bool(rung == bands)),
                        "the menu marks the mode in force",
                    );
                }
            }
        }
    }

    #[kithara::test]
    fn switching_eq_changes_the_waveform_bands_without_rewriting_buckets() {
        let mut fixture = fixture_in(EqMode::ThreeBand);
        let bucket = WaveBucket {
            left: [255, 64, 192, 32],
            right: [128, 96, 48, 16],
        };
        for (_, _, cache) in &mut fixture.decks {
            cache.wave = vec![bucket];
            cache.wave_revision = 17;
        }
        for (mode, expected) in [
            (EqMode::ThreeBand, WaveBands::Three),
            (EqMode::FourBand, WaveBands::Four),
            (EqMode::ThreeBand, WaveBands::Three),
        ] {
            fixture.eq_mode = mode;
            let shown = fixture.shown();
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);
            for deck in ["a", "b"] {
                let Some(ReadValue::Waveform(view)) =
                    walk.get(&format!("deck.playback.waveform@deck={deck}"))
                else {
                    panic!("the deck exposes its waveform");
                };
                assert_eq!(view.bands, expected);
                assert_eq!(view.buckets, &[bucket]);
                assert_eq!(view.revision, 17);
            }
        }
    }

    #[kithara::test]
    fn a_three_band_app_has_no_mid_band_gains() {
        let fixture = fixture_in(EqMode::ThreeBand);
        let shown = fixture.shown();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        for deck in ["a", "b"] {
            for band in ["low_mid", "high_mid"] {
                let key = format!("deck.eq.{band}@deck={deck}");
                assert_eq!(walk.get(&key), None, "three-band decks have no `{key}`");
            }
        }
    }

    #[kithara::test]
    fn library_followup_known_bpm_is_a_source_row_cell() {
        let mut fixture = Fixture::new(["0", "0"]);
        let known = fixtures::grid().artifact().bpm();
        assert_eq!(known, 128.0);
        fixture.facts.insert(
            "dropped.mp3".to_owned(),
            TrackFacts {
                bpm: Some(known),
                key: None,
            },
        );

        let shown = EngineSnapshot::unpublished();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        let Some(ReadValue::Table(rows)) = walk.get("source.rows@source=startup") else {
            panic!("startup rows are readable");
        };

        assert_eq!(
            rows[0]
                .cells()
                .iter()
                .find(|cell| cell.id() == "bpm")
                .map(TableCell::value),
            Some(&::kithara::ui::render::TableValue::Text("128.00".into()))
        );
    }

    #[kithara::test]
    fn library_known_key_is_an_open_key_row_cell() {
        let mut fixture = Fixture::new(["0", "0"]);
        fixture.facts.insert(
            "dropped.mp3".to_owned(),
            TrackFacts {
                bpm: None,
                key: Some(MusicalKey {
                    tonic: PitchClass::A,
                    mode: Mode::Minor,
                }),
            },
        );

        let shown = EngineSnapshot::unpublished();
        let root = fixture.root(&shown);
        let walk = Walk::new(&root);

        let Some(ReadValue::Table(rows)) = walk.get("source.rows@source=startup") else {
            panic!("startup rows are readable");
        };

        assert_eq!(
            rows[0]
                .cells()
                .iter()
                .find(|cell| cell.id() == "key")
                .map(TableCell::value),
            Some(&::kithara::ui::render::TableValue::Text("1m".into()))
        );
    }

    #[kithara::test]
    fn sounding_key_follows_effective_pitch() {
        let fixture = Fixture::new(["+0.0%", "+0.0%"]);
        for (speed_shift, pitch, expected, color) in [
            (1.0_f32, Some(Pitch::default()), "8d", ColorRole::Key8d),
            (-1.0, Some(Pitch::default()), "6d", ColorRole::Key6d),
            (1.0, Some(Pitch::HELD), "1d", ColorRole::Key1d),
            (0.49, Some(Pitch::default()), "1d", ColorRole::Key1d),
            (0.51, Some(Pitch::default()), "8d", ColorRole::Key8d),
            (1.0, None, "8d", ColorRole::Key8d),
            (0.0, None, "1d", ColorRole::Key1d),
            (144.0, Some(Pitch::default()), "1d", ColorRole::Key1d),
            (
                1.0,
                Some(Pitch::Vinyl {
                    shift: Semitones::DEFAULT.step_up(),
                }),
                "3d",
                ColorRole::Key3d,
            ),
        ] {
            let mut shown = fixture.shown();
            shown.decks[0].analysis.key = Some(MusicalKey {
                tonic: PitchClass::C,
                mode: Mode::Major,
            });
            shown.decks[0].warp_controls_available = pitch.is_some();
            shown.decks[0].settings = TrackSettings::builder()
                .controls(
                    WarpControls::builder()
                        .pitch(pitch.unwrap_or(Pitch::HELD))
                        .build(),
                )
                .build();
            shown.decks[0].speed = (speed_shift / 12.0).exp2();
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);

            assert_eq!(
                walk.get("deck.key.sounding@deck=a"),
                Some(ReadValue::Text(expected))
            );
            assert_eq!(
                walk.get("deck.key.color@deck=a"),
                Some(ReadValue::Color(color))
            );
            assert_eq!(
                walk.get("deck.track.key@deck=a"),
                Some(ReadValue::Text("1d"))
            );
            assert_eq!(
                walk.get("deck.track.key_color@deck=a"),
                Some(ReadValue::Color(ColorRole::Key1d))
            );
        }
    }

    #[kithara::test(native, tokio)]
    async fn strip_keeps_track_key_chip_sounds_transposed_library_stays_source() {
        let a_minor = MusicalKey {
            tonic: PitchClass::A,
            mode: Mode::Minor,
        };
        let c_major = MusicalKey {
            tonic: PitchClass::C,
            mode: Mode::Major,
        };
        let artefacts = |key: MusicalKey| -> crate::analysis::TrackArtifacts {
            TrackAnalysis::builder()
                .media_origin(Duration::ZERO)
                .token("fixture".into())
                .revision(1)
                .source_sample_rate(NonZeroU32::new(44_100).expect("non-zero"))
                .key(KeyEstimate::new(key, 0.9).expect("valid strength"))
                .build()
                .into()
        };

        let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
        fixture.facts.insert(
            "dropped.mp3".to_owned(),
            TrackFacts {
                bpm: None,
                key: Some(a_minor),
            },
        );
        let shown = fixture.shown();
        {
            let root = fixture.root(&shown);
            let walk = Walk::new(&root);
            assert_eq!(
                walk.get("deck.track.key@deck=a"),
                Some(ReadValue::Text("")),
                "no key publishes empty text on the strip"
            );
            assert_eq!(
                walk.get("deck.key.sounding@deck=a"),
                Some(ReadValue::Text("")),
                "no key publishes empty text on the chip"
            );
        }

        fixture.decks[0].0.set_analysis(Some(artefacts(a_minor)));
        let shown = fixture.shown();
        assert_eq!(
            Walk::new(&fixture.root(&shown)).get("deck.track.key@deck=a"),
            Some(ReadValue::Text("1m")),
        );
        assert_eq!(
            Walk::new(&fixture.root(&shown)).get("deck.key.sounding@deck=a"),
            Some(ReadValue::Text("1m")),
        );

        fixture.decks[0].0.speed = 1.08;
        let mut unlocked = fixture.shown();
        unlocked.decks[0].settings = TrackSettings::builder()
            .controls(
                WarpControls::builder()
                    .pitch(Pitch::Vinyl {
                        shift: Semitones::DEFAULT,
                    })
                    .build(),
            )
            .build();
        assert_eq!(
            Walk::new(&fixture.root(&unlocked)).get("deck.track.key@deck=a"),
            Some(ReadValue::Text("1m")),
            "+8% tempo with KEY LOCK off leaves the track key alone"
        );
        assert_eq!(
            Walk::new(&fixture.root(&unlocked)).get("deck.key.sounding@deck=a"),
            Some(ReadValue::Text("8m")),
            "+8% tempo with KEY LOCK off rounds the sounding key up one semitone"
        );

        fixture.decks[0].0.set_analysis(Some(artefacts(c_major)));
        let mut transposed = fixture.shown();
        transposed.decks[0].settings = TrackSettings::builder()
            .controls(
                WarpControls::builder()
                    .pitch(Pitch::Held {
                        shift: Semitones::DEFAULT.step_up(),
                    })
                    .build(),
            )
            .build();
        let root = fixture.root(&transposed);
        let walk = Walk::new(&root);
        assert_eq!(
            walk.get("deck.track.key@deck=a"),
            Some(ReadValue::Text("1d")),
            "strip keeps C major as 1d"
        );
        assert_eq!(
            walk.get("deck.key.sounding@deck=a"),
            Some(ReadValue::Text("8d")),
            "chip sounds C major at +1 as 8d"
        );
        assert_eq!(
            walk.get("deck.track.key_color@deck=a"),
            Some(ReadValue::Color(ColorRole::Key1d))
        );
        assert_eq!(
            walk.get("deck.key.color@deck=a"),
            Some(ReadValue::Color(ColorRole::Key8d))
        );

        let Some(ReadValue::Table(rows)) = walk.get("source.rows@source=startup") else {
            panic!("startup rows are readable");
        };
        assert_eq!(
            rows[0]
                .cells()
                .iter()
                .find(|cell| cell.id() == "key")
                .map(TableCell::value),
            Some(&::kithara::ui::render::TableValue::Text("1m".into())),
            "library keeps the untransposed key"
        );
    }

    fn pcm_repr(domain: SampleDomain, bit_depth: u16) -> PcmRepresentation {
        PcmRepresentation { domain, bit_depth }
    }

    fn resamp(src: u32, dst: u32, bypassed: bool) -> Option<ResamplerStage> {
        Some(ResamplerStage {
            input_rate_hz: Some(src),
            output_rate_hz: Some(dst),
            bypassed: Some(bypassed),
        })
    }

    fn exclusive_pcm16() -> PathInputs {
        let g = StageEvidence {
            graph: Some(pcm_repr(SampleDomain::Float, 32)),
            significant_bits: Some(16),
            conversion: Some(ConversionPreservation::Exact),
            dither: Some(AppliedDither::None),
            ..StageEvidence::default()
        };
        let i16_repr = pcm_repr(SampleDomain::SignedInt, 16);
        let bypass = resamp(48_000, 48_000, true);
        let mut media = MediaInfo::from(AudioCodec::Pcm);
        media.container = Some(ContainerFormat::Wav);
        media.sample_rate = Some(48_000);
        media.channels = Some(2);
        PathInputs {
            transport: TransportOrigin::Local,
            media,
            source_bit_depth: Some(16),
            source_bitrate_kbps: None,
            source_format: Some(i16_repr),
            source_layout: Some(ChannelLayout::STEREO),
            loudness_trim_db: Some(0.0),
            speed: 1.0,
            keylock: false,
            stretch_active: false,
            stretch_backend: None,
            eq_active: false,
            fx_active: false,
            limiter_active: false,
            crossfade_active: false,
            decoder_resampler: bypass,
            playback_resampler: bypass,
            os_resampler_active: Some(false),
            device: DeviceStage {
                name: Some("exclusive".into()),
                sample_rate_hz: Some(48_000),
                block_frames: Some(256),
                channels: Some(2),
                layout: Some(ChannelLayout::STEREO),
                sample_format: Some(i16_repr),
                mode: OutputMode::ExclusiveDirect,
            },
            evidence: PathEvidence {
                transport: g,
                loudness: g,
                stretch: g,
                eq_fx: g,
                dynamics: g,
                resampling: g,
                output: g,
            },
        }
    }

    fn shared_flac() -> PathInputs {
        let mut inputs = exclusive_pcm16();
        inputs.device.mode = OutputMode::SharedMixer;
        inputs.device.sample_format = Some(pcm_repr(SampleDomain::SignedInt, 24));
        inputs.media.codec = Some(AudioCodec::Flac);
        inputs.media.container = Some(ContainerFormat::Flac);
        inputs
    }

    fn observe_decks(decks: &mut [DeckSnapshot]) {
        let inputs = shared_flac();
        for deck in decks {
            set_deck(deck, &inputs);
        }
    }

    fn set_deck(deck: &mut DeckSnapshot, inputs: &PathInputs) {
        let snap = SignalPathSnapshot::from(inputs);
        deck.signal_path_view = SignalPathView::from(Some(&snap));
        deck.signal_path = Some(snap);
    }

    fn set_path(shown: &mut EngineSnapshot, inputs: &PathInputs) {
        set_deck(&mut shown.decks[0], inputs);
    }

    fn chk<'a>(fx: &'a Fixture, s: &'a EngineSnapshot, key: &str, exp: ReadValue<'a>) {
        let root = fx.root(s);
        let full = format!("deck.signal_path.{key}");
        assert_eq!(Walk::new(&root).get(&full), Some(exp), "{full}");
    }

    fn txt(fx: &Fixture, s: &EngineSnapshot, key: &str) -> String {
        let root = fx.root(s);
        match Walk::new(&root).get(&format!("deck.signal_path.{key}")) {
            Some(ReadValue::Text(v)) => v.to_owned(),
            _ => String::new(),
        }
    }

    #[kithara::test]
    fn signal_path_reads_cover_idle_resampling_abr_dsp_and_exclusive_verdicts() {
        use ReadValue::{Bool, Scalar, Text};
        let fx = Fixture::new(["+0.0%", "+0.0%"]);
        let mut s = fx.shown();
        chk(&fx, &s, "hidden@deck=a", Bool(true));
        chk(&fx, &s, "stage_count@deck=a", Scalar(0.0));
        chk(&fx, &s, "verdict@deck=a", Text(""));
        chk(&fx, &s, "stage_hidden@deck=a,stage=0", Bool(true));
        let mut src = shared_flac();
        src.media.sample_rate = Some(44_100);
        src.decoder_resampler = resamp(44_100, 48_000, false);
        src.playback_resampler = src.decoder_resampler;
        set_path(&mut s, &src);
        chk(&fx, &s, "verdict@deck=a", Text("ALTERED"));
        chk(&fx, &s, "stage_label@deck=a,stage=5", Text("Resampling"));
        chk(&fx, &s, "stage_active@deck=a,stage=5", Bool(true));
        let mut aac = shared_flac();
        aac.transport = TransportOrigin::Hls { adaptive: true };
        aac.media.codec = Some(AudioCodec::AacLc);
        aac.media.container = Some(ContainerFormat::Fmp4);
        aac.media.variant_index = Some(0);
        aac.source_bitrate_kbps = Some(128);
        set_path(&mut s, &aac);
        chk(&fx, &s, "stage_count@deck=a", Scalar(7.0));
        chk(&fx, &s, "verdict@deck=a", Text("ALTERED"));
        let first = txt(&fx, &s, "stage_detail@deck=a,stage=0");
        let mut flac = shared_flac();
        flac.transport = TransportOrigin::Hls { adaptive: true };
        flac.media.variant_index = Some(1);
        set_path(&mut s, &flac);
        assert_ne!(txt(&fx, &s, "stage_detail@deck=a,stage=0"), first);
        chk(&fx, &s, "verdict@deck=a", Text("SHARED"));
        chk(&fx, &s, "stage_bypassed@deck=a,stage=5", Bool(true));
        chk(&fx, &s, "stage_status@deck=a,stage=2", Text("BYPASSED"));
        chk(&fx, &s, "stage_status@deck=a,stage=3", Text("BYPASSED"));
        let mut dsp = shared_flac();
        dsp.eq_active = true;
        dsp.keylock = true;
        set_path(&mut s, &dsp);
        chk(&fx, &s, "stage_status@deck=a,stage=2", Text("ACTIVE"));
        chk(&fx, &s, "stage_status@deck=a,stage=3", Text("ACTIVE"));
        chk(&fx, &s, "verdict@deck=a", Text("ALTERED"));
        set_path(&mut s, &exclusive_pcm16());
        chk(&fx, &s, "verdict@deck=a", Text("BIT-PERFECT"));
        chk(&fx, &s, "clean@deck=a", Bool(true));
        let mut absent = exclusive_pcm16();
        absent.evidence.eq_fx.conversion = None;
        set_path(&mut s, &absent);
        chk(&fx, &s, "verdict@deck=a", Text("UNVERIFIED"));
        chk(&fx, &s, "unverified@deck=a", Bool(true));
        chk(&fx, &s, "clean@deck=a", Bool(false));
        let mut dither = exclusive_pcm16();
        dither.source_bit_depth = Some(24);
        dither.source_format = Some(pcm_repr(SampleDomain::SignedInt, 24));
        dither.evidence.output.dither = Some(AppliedDither::Tpdf);
        dither.evidence.output.conversion = Some(ConversionPreservation::PrecisionLoss);
        dither.evidence.output.significant_bits = Some(16);
        dither.device.sample_format = Some(pcm_repr(SampleDomain::SignedInt, 16));
        set_path(&mut s, &dither);
        chk(&fx, &s, "verdict@deck=a", Text("ALTERED"));
        assert!(txt(&fx, &s, "summary@deck=a").contains("Applied dither"));
        assert!(txt(&fx, &s, "stage_detail@deck=a,stage=6").contains("TPDF"));
    }
}
